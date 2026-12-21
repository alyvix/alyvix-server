// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One run on a runner, from the side of the orchestrator: the test case file and the files of the
//! run go to the runner, the session is spoken on the connection as on a pipe, and the report
//! comes back into the spool. Everything that the runner sends is untrusted input.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::fs::OpenOptions;
use tokio::io::{AsyncBufRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::run::{Executed, Failure, RUNNER_ENDED, Request, converse};
use super::wire::{self, Ended, FileHeader, FromOrchestrator, FromRunner};
use crate::alpha::session::client::{Session, SessionError};
use crate::alpha::session::framing::FramingError;

/// How much later than the runner the orchestrator ends a run. The runner has the first timer;
/// this is the second one, for a runner that does not answer any more: no bytes travel while
/// a run waits, so a runner whose machine is gone is noticed only here.
const SECOND_TIMER_MARGIN: Duration = Duration::from_secs(30);
/// How long what a runner sent before its connection broke is read for.
const LAST_WORDS_WAIT: Duration = Duration::from_secs(2);

/// The extension of a report file while it arrives.
const PARTIAL_EXTENSION: &str = "part";

/// The file of a report while it arrives. It is deleted when this is dropped, so a runner that
/// stops in the middle, or a wait that is given up, leaves nothing in the spool.
struct Partial(PathBuf);

impl Drop for Partial {
    fn drop(&mut self) {
        // A report that arrived whole was renamed: there is nothing to delete then.
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Deletes the partial report files that a server left when it was stopped. Blocking.
pub fn remove_partial_reports(spool: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(spool)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == PARTIAL_EXTENSION) {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// Executes one run on the connection of a runner. The connection is used up by it.
pub async fn execute<R, W>(reader: R, writer: W, request: Request, spool: &Path, report_max_bytes: u64) -> Result<Executed, Failure>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (time_limit, begun) = (request.time_limit, Instant::now());
    let outcome = tokio::time::timeout(time_limit + SECOND_TIMER_MARGIN, run(reader, writer, request, spool, report_max_bytes)).await;
    match outcome {
        // The runner did not even say that it killed the run: it is gone, or it does not answer.
        Err(_) => Err(Failure::RunnerLost),
        // A run that the runner killed for its time may end in the middle of a message.
        Ok(Err(Failure::RunnerLost | Failure::Session(_))) if begun.elapsed() >= time_limit => Err(Failure::TimeLimit(time_limit)),
        Ok(other) => other,
    }
}

async fn run<R, W>(mut reader: R, mut writer: W, mut request: Request, spool: &Path, report_max_bytes: u64) -> Result<Executed, Failure>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let time_limit = request.time_limit;
    let packages = std::mem::take(&mut request.packages);
    let (archive, files, options) = request.split();
    let start = FromOrchestrator::Start {
        time_limit_ms: u64::try_from(time_limit.as_millis()).unwrap_or(u64::MAX),
        archive_bytes: archive.len() as u64,
        packages,
        files: files.iter().map(|file| FileHeader { file_name: file.file_name.clone(), size_bytes: file.content.len() as u64 }).collect(),
    };
    let sent = async {
        wire::send(&mut writer, &start).await?;
        writer.write_all(&archive).await?;
        for file in &files {
            writer.write_all(&file.content).await?;
        }
        writer.flush().await
    };
    sent.await.map_err(|_| Failure::RunnerLost)?;
    match wire::receive::<FromRunner>(&mut reader).await {
        Ok(FromRunner::Started) => {}
        Ok(FromRunner::Failed { code, message }) => return Err(Failure::Refused { code: Some(code), message }),
        Ok(_) | Err(_) => return Err(Failure::RunnerLost),
    }

    let mut session = Session::new(reader, writer);
    let (runtime, finished) = match converse(&mut session, options).await {
        Ok(done) => done,
        Err(failure) => return Err(settled(failure, &mut session, time_limit).await),
    };
    // The runner says that every process of the run is dead, and whether it holds a report.
    let ended: Ended = loop {
        let event = session.next_event().await.map_err(|_| Failure::RunnerLost)?;
        if event.method == RUNNER_ENDED {
            break event.read().map_err(|_| Failure::RunnerLost)?;
        }
    };
    let (mut reader, mut writer) = session.into_parts();
    let report = match ended.report_bytes {
        None => None,
        Some(size) if size > report_max_bytes => return Err(Failure::Report("the report file is too large".to_owned())),
        Some(size) => {
            wire::send(&mut writer, &FromOrchestrator::SendReport).await.map_err(|_| Failure::RunnerLost)?;
            let target = spool.join(format!("{}.alyvix-report", finished.run_id.simple()));
            let partial = Partial(target.with_extension(PARTIAL_EXTENSION));
            let received = async {
                let mut spooled = OpenOptions::new().write(true).create_new(true).open(&partial.0).await?;
                let copied = tokio::io::copy(&mut (&mut reader).take(size), &mut spooled).await?;
                spooled.flush().await?;
                Ok::<u64, std::io::Error>(copied)
            };
            if !matches!(received.await, Ok(copied) if copied == size) {
                return Err(Failure::RunnerLost);
            }
            tokio::fs::rename(&partial.0, &target).await.map_err(|_| Failure::Report("the report file could not be kept".to_owned()))?;
            Some(target)
        }
    };
    Ok(Executed { runtime_version: runtime.runtime_version, platform: runtime.platform, finished, report })
}

/// What a broken session means on a runner: the process of the run ended there (the runner said
/// so), or the runner itself is gone.
async fn settled<R, W>(failure: Failure, session: &mut Session<R, W>, time_limit: Duration) -> Failure
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let Failure::Session(error) = &failure else {
        return failure;
    };
    let connection_broke = matches!(
        error,
        SessionError::Closed | SessionError::Send(_) | SessionError::Framing(FramingError::Truncated | FramingError::Io(_))
    );
    if connection_broke {
        // A command that could not be sent says nothing of what the runner sent before it
        // closed: its last words may still wait to be read.
        let last_words = async {
            while let Ok(event) = session.next_event().await {
                if event.method == RUNNER_ENDED {
                    session.put_back(event);
                    break;
                }
            }
        };
        let _ = tokio::time::timeout(LAST_WORDS_WAIT, last_words).await;
    }
    let ended = session.take_event(RUNNER_ENDED).map(|event| event.read::<Ended>());
    match ended {
        Some(Ok(Ended { timed_out: true, .. })) => Failure::TimeLimit(time_limit),
        Some(_) => failure,
        None if connection_broke => Failure::RunnerLost,
        None => failure,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use serde_json::{Map, Value, json};
    use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf};

    use super::*;
    use crate::alpha::entities::enums::RunExit;
    use crate::alpha::runs::run::RunFile;
    use crate::alpha::runs::wire::Package;
    use crate::alpha::schemas::FileName;
    use crate::alpha::session::framing;
    use crate::alpha::session::messages::Trigger;

    const RUN: &str = "0198c0de-0000-7000-8000-000000000001";

    type Reader = BufReader<ReadHalf<DuplexStream>>;
    type Writer = WriteHalf<DuplexStream>;

    fn request() -> Request {
        Request {
            archive: b"archive".to_vec(),
            trigger: Trigger::Schedule,
            testcase_name: "page".to_owned(),
            arguments: Map::new(),
            secrets: BTreeMap::new(),
            store_screenshots: false,
            time_limit: Duration::from_secs(30),
            packages: Vec::new(),
            files: Vec::new(),
        }
    }

    fn spool() -> PathBuf {
        let spool = std::env::temp_dir().join(format!("alyvix-remote-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&spool).unwrap();
        spool
    }

    async fn say(writer: &mut Writer, message: Value) {
        framing::write_message(writer, message.to_string().as_bytes()).await.unwrap();
    }

    /// Answers the next command of the session, which must be `method`.
    async fn answer(reader: &mut Reader, writer: &mut Writer, method: &str, result: Value) {
        let command: Value = serde_json::from_slice(&framing::read_message(reader).await.unwrap().unwrap()).unwrap();
        assert_eq!(command["method"], method);
        say(writer, json!({"jsonrpc": "2.0", "id": command["id"], "result": result})).await;
    }

    /// The runner takes the test case file and says that the run started.
    async fn started(reader: &mut Reader, writer: &mut Writer) {
        assert!(matches!(wire::receive(reader).await.unwrap(), FromOrchestrator::Start { time_limit_ms: 30_000, archive_bytes: 7, .. }));
        let mut archive = [0_u8; 7];
        reader.read_exact(&mut archive).await.unwrap();
        assert_eq!(&archive, b"archive");
        wire::send(writer, &FromRunner::Started).await.unwrap();
    }

    /// The whole session of a run that ends well.
    async fn session(reader: &mut Reader, writer: &mut Writer) {
        answer(reader, writer, "initialize", json!({"protocol_version": 1, "runtime_version": "0.4.0", "platform": "linux", "capabilities": ["browser"]})).await;
        answer(reader, writer, "load", json!({})).await;
        answer(reader, writer, "run", json!({"run_id": RUN})).await;
        say(writer, json!({"jsonrpc": "2.0", "method": "run.finished", "params": {"run_id": RUN, "exit": "ok", "state": 0, "duration_us": 5}})).await;
        answer(reader, writer, "shutdown", Value::Null).await;
    }

    async fn ended(writer: &mut Writer, timed_out: bool, report_bytes: Option<u64>) {
        say(writer, json!({"jsonrpc": "2.0", "method": RUNNER_ENDED, "params": {"timed_out": timed_out, "report_bytes": report_bytes}})).await;
    }

    /// Executes a run on one end of a stream, while `runner` plays the runner on the other end.
    async fn with_runner<F>(spool: &Path, max_bytes: u64, runner: impl FnOnce(Reader, Writer) -> F) -> Result<Executed, Failure>
    where
        F: Future<Output = ()>,
    {
        execute_with(request(), spool, max_bytes, runner).await
    }

    async fn execute_with<F>(request: Request, spool: &Path, max_bytes: u64, runner: impl FnOnce(Reader, Writer) -> F) -> Result<Executed, Failure>
    where
        F: Future<Output = ()>,
    {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(ours);
        let (their_reader, their_writer) = tokio::io::split(theirs);
        let run = execute(BufReader::new(reader), writer, request, spool, max_bytes);
        tokio::join!(run, runner(BufReader::new(their_reader), their_writer)).0
    }

    #[tokio::test]
    async fn the_report_of_a_run_on_a_runner_comes_into_the_spool() {
        let spool = spool();
        let executed = with_runner(&spool, 100, |mut reader, mut writer| async move {
            started(&mut reader, &mut writer).await;
            session(&mut reader, &mut writer).await;
            ended(&mut writer, false, Some(6)).await;
            assert!(matches!(wire::receive(&mut reader).await.unwrap(), FromOrchestrator::SendReport));
            writer.write_all(b"report").await.unwrap();
        })
        .await
        .unwrap();
        assert_eq!((executed.finished.exit, executed.runtime_version.as_str()), (RunExit::Ok, "0.4.0"));
        assert_eq!(std::fs::read(executed.report.unwrap()).unwrap(), b"report");

        // A run without a report, and a report that is larger than the limit: it is not asked for.
        let none = with_runner(&spool, 100, |mut reader, mut writer| async move {
            started(&mut reader, &mut writer).await;
            session(&mut reader, &mut writer).await;
            ended(&mut writer, false, None).await;
        });
        assert!(none.await.unwrap().report.is_none());
        std::fs::remove_dir_all(&spool).unwrap();
        std::fs::create_dir(&spool).unwrap();
        let large = with_runner(&spool, 5, |mut reader, mut writer| async move {
            started(&mut reader, &mut writer).await;
            session(&mut reader, &mut writer).await;
            ended(&mut writer, false, Some(6)).await;
            assert!(wire::receive::<FromOrchestrator>(&mut reader).await.is_err());
        });
        assert_eq!(large.await.unwrap_err().code(), "report_invalid");
        assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 0);
        std::fs::remove_dir_all(spool).unwrap();
    }

    #[tokio::test]
    async fn a_run_that_breaks_on_a_runner_says_what_broke() {
        let spool = spool();
        // The runner cannot start the run.
        let failed = with_runner(&spool, 100, |mut reader, mut writer| async move {
            let _: FromOrchestrator = wire::receive(&mut reader).await.unwrap();
            wire::send(&mut writer, &FromRunner::Failed { code: "run_start_failed".to_owned(), message: "No.".to_owned() }).await.unwrap();
        });
        assert_eq!(failed.await.unwrap_err().code(), "run_start_failed");

        // The packages of the run go with its start, and the runner could not install them.
        let package: Package = serde_json::from_value(json!({"name": "requests", "version": "2.32.0", "hashes": ["0f".repeat(32)]})).unwrap();
        let with_packages = Request { packages: vec![package.clone()], ..request() };
        let refused = execute_with(with_packages, &spool, 100, |mut reader, mut writer| async move {
            let FromOrchestrator::Start { packages, .. } = wire::receive(&mut reader).await.unwrap() else { panic!("not a start") };
            assert_eq!(packages, [package]);
            wire::send(&mut writer, &FromRunner::Failed { code: "packages_hash_mismatch".to_owned(), message: "No.".to_owned() }).await.unwrap();
        });
        assert_eq!(refused.await.unwrap_err().code(), "packages_hash_mismatch");

        // The files of the run follow the test case file in their order, and the `run` command
        // names each one by its place in the folder of the run.
        let file = |parameter: &str, content: &[u8]| (parameter.to_owned(), RunFile { file_name: FileName::try_from("data.csv".to_owned()).unwrap(), content: content.to_vec() });
        let with_files = Request { files: vec![file("first", b"one"), file("second", b"second")], ..request() };
        let lost = execute_with(with_files, &spool, 100, |mut reader, mut writer| async move {
            let FromOrchestrator::Start { archive_bytes, files, .. } = wire::receive(&mut reader).await.unwrap() else { panic!("not a start") };
            let sizes: Vec<(&str, u64)> = files.iter().map(|file| (file.file_name.as_str(), file.size_bytes)).collect();
            assert_eq!(sizes, [("data.csv", 3), ("data.csv", 6)]);
            let mut bytes = vec![0_u8; usize::try_from(archive_bytes).unwrap() + 9];
            reader.read_exact(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"archiveonesecond");
            wire::send(&mut writer, &FromRunner::Started).await.unwrap();
            answer(&mut reader, &mut writer, "initialize", json!({"protocol_version": 1, "runtime_version": "1", "platform": "linux", "capabilities": []})).await;
            answer(&mut reader, &mut writer, "load", json!({})).await;
            let run: Value = serde_json::from_slice(&framing::read_message(&mut reader).await.unwrap().unwrap()).unwrap();
            assert_eq!(run["params"]["files"], json!({"first": "files/0/data.csv", "second": "files/1/data.csv"}));
        });
        assert_eq!(lost.await.unwrap_err().code(), "runner_lost");

        // The runner goes away in the middle of the session.
        let gone = with_runner(&spool, 100, |mut reader, mut writer| async move {
            started(&mut reader, &mut writer).await;
            answer(&mut reader, &mut writer, "initialize", json!({"protocol_version": 1, "runtime_version": "1", "platform": "linux", "capabilities": []})).await;
        });
        assert_eq!(gone.await.unwrap_err().code(), "runner_lost");

        // The runner killed the run at its time limit, or the runtime ended by itself.
        for (timed_out, code) in [(true, "run_time_limit"), (false, "runtime_lost")] {
            let killed = with_runner(&spool, 100, move |mut reader, mut writer| async move {
                started(&mut reader, &mut writer).await;
                answer(&mut reader, &mut writer, "initialize", json!({"protocol_version": 1, "runtime_version": "1", "platform": "linux", "capabilities": []})).await;
                ended(&mut writer, timed_out, None).await;
            });
            assert_eq!(killed.await.unwrap_err().code(), code);
        }

        // The report ends before its size: nothing is left in the spool.
        let short = with_runner(&spool, 100, |mut reader, mut writer| async move {
            started(&mut reader, &mut writer).await;
            session(&mut reader, &mut writer).await;
            ended(&mut writer, false, Some(6)).await;
            let _: FromOrchestrator = wire::receive(&mut reader).await.unwrap();
            writer.write_all(b"rep").await.unwrap();
        });
        assert_eq!(short.await.unwrap_err().code(), "runner_lost");
        assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 0);

        // The runner stops in the middle of its report and the wait is given up: nothing either.
        let stalled = with_runner(&spool, 100, |mut reader, mut writer| async move {
            started(&mut reader, &mut writer).await;
            session(&mut reader, &mut writer).await;
            ended(&mut writer, false, Some(6)).await;
            let _: FromOrchestrator = wire::receive(&mut reader).await.unwrap();
            writer.write_all(b"rep").await.unwrap();
            std::future::pending::<()>().await;
        });
        assert!(tokio::time::timeout(Duration::from_secs(1), stalled).await.is_err());
        assert_eq!(std::fs::read_dir(&spool).unwrap().count(), 0);

        // What a server that was stopped left is deleted at the next start, a whole report is not.
        for name in ["a.part", "b.alyvix-report"] {
            std::fs::write(spool.join(name), b"report").unwrap();
        }
        remove_partial_reports(&spool).unwrap();
        let left: Vec<_> = std::fs::read_dir(&spool).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(left, ["b.alyvix-report"]);
        std::fs::remove_dir_all(spool).unwrap();
    }
}
