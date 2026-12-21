// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One run, wherever it executes: what is asked, what comes back, and the commands of its
//! session, which are the same on the pipe of a local process and on the connection of a runner.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use serde::de::IgnoredAny;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncWrite};

use super::wire::Package;
use crate::alpha::entities::enums::Platform;
use crate::alpha::schemas::FileName;
use crate::alpha::session::client::{Session, SessionError};
use crate::alpha::session::messages::{Initialize, Initialized, Load, RUN_FINISHED, RunFinished, RunOptions, Started, Trigger};
use crate::secrets::SecretString;

/// The name of the test case file in the folder of a run, where the runtime starts.
pub const TESTCASE_FILE: &str = "testcase.alyvix";
/// The folder of the report in the folder of a run.
pub const REPORT_FOLDER: &str = "report";
/// The folder of the files of the file parameters in the folder of a run.
pub const FILES_FOLDER: &str = "files";
/// The largest report file that the server takes.
pub const REPORT_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// The event with which a runner says that the process of a run ended.
pub const RUNNER_ENDED: &str = "runner.ended";

/// One run to execute. It has no `Debug`: it holds the secrets of the run.
pub struct Request {
    /// The test case file.
    pub archive: Vec<u8>,
    pub trigger: Trigger,
    pub testcase_name: String,
    pub arguments: Map<String, Value>,
    pub secrets: BTreeMap<String, SecretString>,
    pub store_screenshots: bool,
    /// The whole run, from the start of the process to its end. After it everything is killed.
    pub time_limit: Duration,
    /// The Python packages of the test case, with their hashes. Only a runner installs them; a
    /// local run gets none.
    pub packages: Vec<Package>,
    /// The files of the file parameters, with the name of their parameter.
    pub files: Vec<(String, RunFile)>,
}

/// The file of a file parameter of a run.
pub struct RunFile {
    pub file_name: FileName,
    pub content: Vec<u8>,
}

/// Where the file at `index` of the files of a run is, from the folder of the run: a folder for
/// each file, so two files with the same name do not meet.
pub fn file_path(index: usize, file_name: &FileName) -> String {
    format!("{FILES_FOLDER}/{index}/{}", file_name.as_str())
}

impl Request {
    /// The test case file, the files of the run in their order, and the `run` command of the
    /// session, which names each file by its path in the folder of the run.
    pub fn split(self) -> (Vec<u8>, Vec<RunFile>, RunOptions) {
        let paths = self.files.iter().enumerate().map(|(index, (parameter, file))| (parameter.clone(), file_path(index, &file.file_name))).collect();
        let options = RunOptions {
            trigger: self.trigger,
            testcase_name: self.testcase_name,
            arguments: self.arguments,
            secrets: self.secrets,
            files: paths,
            report_dir: REPORT_FOLDER.to_owned(),
            store_screenshots: self.store_screenshots,
        };
        (self.archive, self.files.into_iter().map(|(_, file)| file).collect(), options)
    }
}

/// A run that reached its end, whatever its result.
#[derive(Debug)]
pub struct Executed {
    pub runtime_version: String,
    #[cfg_attr(all(test, not(any(windows, target_os = "linux"))), expect(dead_code, reason = "only the tests that start a run read it, and a run starts on Windows and on Linux"))]
    pub platform: Platform,
    pub finished: RunFinished,
    /// The report file in the spool; the code that stores the run deletes it.
    pub report: Option<PathBuf>,
}

/// Why a run has no result of its own. `code` is what is stored with the failed run.
#[derive(Debug, thiserror::Error)]
pub enum Failure {
    #[error("the process of the run could not be started")]
    Start(#[source] io::Error),
    #[error("the run did not end in {0:?} and was killed")]
    TimeLimit(Duration),
    /// The runtime answered a command with an error, for example a test case that is not valid,
    /// or the runner could not start the run.
    #[error("the run was refused: {message}")]
    Refused { code: Option<String>, message: String },
    #[error("the session with the runtime broke")]
    Session(#[source] SessionError),
    #[error("the report of the run cannot be taken: {0}")]
    Report(String),
    #[error("the connection with the runner was lost during the run")]
    RunnerLost,
}

impl Failure {
    /// The stable code of the failure.
    pub fn code(&self) -> &str {
        match self {
            Self::Start(_) => "run_start_failed",
            Self::TimeLimit(_) => "run_time_limit",
            Self::Refused { code, .. } => code.as_deref().unwrap_or("runtime_refused"),
            Self::Session(_) => "runtime_lost",
            Self::Report(_) => "report_invalid",
            Self::RunnerLost => "runner_lost",
        }
    }
}

impl From<SessionError> for Failure {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::Refused { code, message, .. } => Self::Refused { code, message },
            other => Self::Session(other),
        }
    }
}

/// The commands of one run, to the answer of `shutdown`. The paths are the ones of the folder of
/// the run, where the runtime was started.
pub async fn converse<R, W>(session: &mut Session<R, W>, options: RunOptions) -> Result<(Initialized, RunFinished), Failure>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let runtime: Initialized = session.call("initialize", Initialize::default()).await?;
    session.call::<IgnoredAny>("load", Load { path: TESTCASE_FILE }).await?;
    let started: Started = session.call("run", options).await?;
    let finished: RunFinished = loop {
        let event = session.next_event().await?;
        if event.method == RUN_FINISHED {
            break event.read()?;
        }
        if event.method == RUNNER_ENDED {
            // The process ended before the run did. The event stays for the code that knows runners.
            session.put_back(event);
            return Err(Failure::Session(SessionError::Closed));
        }
    };
    if finished.run_id != started.run_id {
        return Err(Failure::Report("the runtime ended a run that is not the one it started".to_owned()));
    }
    session.call::<IgnoredAny>("shutdown", json!({})).await?;
    Ok((runtime, finished))
}
