// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The process of a run on Linux: a child with three pipes that leads a session and a process
//! group of its own.
//!
//! - its environment is the one given here, with nothing of the server's;
//! - it inherits the three ends of its pipes and no other file of the server: every file that
//!   the server opens is closed in a new program ("close on exec"), as the standard library and
//!   the async runtime open them;
//! - it has no terminal: a runner that somebody started in a terminal does not lend it to the
//!   code of a test case, which could otherwise read what is typed there or write into it;
//! - the end of the run kills the whole group, so what the program started ends with it.
//!
//! shortcut: a process that leaves the group on purpose (a new session) is not killed here, and
//! it ends with the container or with the service of the runner. Upgrade with a control group
//! for each run, when a run gets the account of its tenant: both need more rights than a runner
//! in a container has.

use std::io;
use std::process::Stdio;
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
use nix::unistd::Pid;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

use super::{Ended, Spec, keep, tail};

/// How often the end of the program is looked for.
const POLL: Duration = Duration::from_millis(20);
/// How long the standard error may stay open after the kill of the group.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// The two pipes that the host of the run speaks on.
pub struct Pipes {
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
}

/// A started process and its group. Dropping it kills every process of the group.
pub struct Process {
    child: Child,
    /// The process group of the run, which has the id of the program. `None` after the program
    /// was reaped: from then on the id may name something else.
    group: Option<Pid>,
    stderr: JoinHandle<Vec<u8>>,
}

/// Reads the standard error to its end, so the run never waits on a full pipe, and keeps its tail.
async fn drain(mut pipe: ChildStderr) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = [0_u8; 8192];
    // An error ends the reading as the end of the stream does: the log is only shorter.
    while let Ok(read @ 1..) = pipe.read(&mut chunk).await {
        keep(&mut kept, &chunk[..read]);
    }
    tail(kept)
}

fn kill(group: Pid) -> io::Result<()> {
    match killpg(group, Signal::SIGKILL) {
        // No process is left in the group.
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(error) => Err(io::Error::from(error)),
    }
}

/// Waits until the program has ended, and leaves it as it is: it is not reaped, so its id keeps
/// naming its group.
async fn ended(program: Pid) -> io::Result<()> {
    loop {
        match waitid(Id::Pid(program), WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT) {
            Ok(WaitStatus::StillAlive) => tokio::time::sleep(POLL).await,
            Ok(_) => return Ok(()),
            Err(error) => return Err(io::Error::from(error)),
        }
    }
}

impl Process {
    pub async fn spawn(spec: Spec) -> io::Result<(Self, Pipes)> {
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.arguments)
            .current_dir(&spec.folder)
            .env_clear()
            .envs(spec.environment.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // For a failure between here and the end of this function.
            .kill_on_drop(true);
        // The program leads a new session, and with it a new group that has its id: the kill of
        // the group reaches nothing of the server, and the program has no terminal.
        // SAFETY: the closure runs in the child between fork and exec and calls only `setsid`,
        // which is async-signal-safe and allocates nothing.
        unsafe {
            command.pre_exec(|| nix::unistd::setsid().map(drop).map_err(io::Error::from));
        }
        let mut child = command.spawn()?;
        let (Some(id), Some(stdin), Some(stdout), Some(stderr)) = (child.id(), child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err(io::Error::other("the program of the run started without its pipes"));
        };
        let group = Pid::from_raw(i32::try_from(id).map_err(io::Error::other)?);
        Ok((Self { child, group: Some(group), stderr: tokio::spawn(drain(stderr)) }, Pipes { stdin, stdout }))
    }

    /// Lets the program end by itself for at most `grace`, then kills every process of its group.
    /// A program that reads its input to the end ends by itself only after the caller dropped
    /// the pipes.
    pub async fn end(mut self, grace: Duration) -> io::Result<Ended> {
        let Some(group) = self.group else {
            return Err(io::Error::other("the run has ended already"));
        };
        if let Ok(Err(error)) = tokio::time::timeout(grace, ended(group)).await {
            return Err(error);
        }
        // Also after a normal end: a process that the program left behind does not outlive the
        // run. The program is not reaped yet, so the id is still the one of its group.
        kill(group)?;
        let status = self.child.wait().await?;
        self.group = None;
        // The pipe ends when no process holds it. One that left the group may hold it for as
        // long as it lives: its log is given up.
        let stderr = match tokio::time::timeout(KILL_WAIT, &mut self.stderr).await {
            Ok(Ok(kept)) => kept,
            _ => {
                self.stderr.abort();
                Vec::new()
            }
        };
        // A program that a signal ended, the kill above too, has no exit code.
        let exit_code = status.code().and_then(|code| u32::try_from(code).ok());
        Ok(Ended { exit_code, stderr: String::from_utf8_lossy(&stderr).into_owned() })
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(group) = self.group {
            // The program is still there, at least as a process that nobody reaped: the id names
            // its group. Nothing can be done about an error here.
            let _ = kill(group);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::alpha::runs::process::Limits;

    /// `sh -c <command>` in the temporary folder, with a small environment.
    fn sh(command: &str) -> Spec {
        Spec {
            program: PathBuf::from("/bin/sh"),
            arguments: vec!["-c".to_owned(), command.to_owned()],
            folder: std::env::temp_dir(),
            environment: vec![("PATH".to_owned(), "/usr/bin:/bin".to_owned()), ("ALYVIX_MARK".to_owned(), "a value with spaces".to_owned())],
            limits: Limits { processes: 16, memory_bytes: 512 * 1024 * 1024 },
        }
    }

    /// Everything the program writes on its standard output, to its end.
    async fn output(pipes: &mut Pipes) -> String {
        let mut text = String::new();
        tokio::time::timeout(Duration::from_secs(30), pipes.stdout.read_to_string(&mut text)).await.unwrap().unwrap();
        text
    }

    #[tokio::test]
    async fn the_program_gets_the_given_environment_and_folder_and_nothing_of_the_server() {
        // A variable of this process, to see that it does not reach the program.
        // SAFETY: the tests of this module do not read or write this variable anywhere else.
        unsafe { std::env::set_var("ALYVIX_OF_THE_SERVER", "secret") };
        let (process, mut pipes) = Process::spawn(sh("env; pwd")).await.unwrap();
        let text = output(&mut pipes).await;
        assert!(text.contains("ALYVIX_MARK=a value with spaces"), "{text}");
        assert!(!text.contains("ALYVIX_OF_THE_SERVER"), "{text}");
        assert!(!text.contains("HOME="), "{text}");
        let folder = std::env::temp_dir().canonicalize().unwrap();
        let last = text.lines().last().unwrap().trim();
        assert_eq!(PathBuf::from(last).canonicalize().unwrap(), folder);
        let ended = process.end(Duration::from_secs(10)).await.unwrap();
        assert_eq!(ended.exit_code, Some(0));
    }

    #[tokio::test]
    async fn the_program_leads_a_session_of_its_own() {
        // The sixth field of the stat file of a process is its session.
        let (process, mut pipes) = Process::spawn(sh("echo $$ $(cut -d ' ' -f 5,6 /proc/$$/stat)")).await.unwrap();
        let text = output(&mut pipes).await;
        let ids: Vec<&str> = text.split_whitespace().collect();
        assert_eq!((ids.len(), ids[0] == ids[1], ids[0] == ids[2]), (3, true, true), "program, group, session: {text}");
        process.end(Duration::from_secs(10)).await.unwrap();
    }

    #[tokio::test]
    async fn the_three_pipes_reach_the_program() {
        let (process, pipes) = Process::spawn(sh("grep x; echo problem 1>&2; exit 7")).await.unwrap();
        let Pipes { mut stdin, mut stdout } = pipes;
        stdin.write_all(b"no\nx marks\n").await.unwrap();
        stdin.flush().await.unwrap();
        // `grep` ends at the end of its input: dropping the pipe closes the write end.
        drop(stdin);
        let mut text = String::new();
        tokio::time::timeout(Duration::from_secs(30), stdout.read_to_string(&mut text)).await.unwrap().unwrap();
        assert_eq!(text.trim(), "x marks");
        let ended = process.end(Duration::from_secs(10)).await.unwrap();
        assert_eq!(ended.exit_code, Some(7));
        assert_eq!(ended.stderr.trim(), "problem");
    }

    #[tokio::test]
    async fn a_run_that_does_not_end_is_killed_with_everything_it_started() {
        // The program starts another one that lives on, and waits itself. Both hold the pipe.
        let started = Instant::now();
        let (process, mut pipes) = Process::spawn(sh("sleep 120 & echo started; sleep 120")).await.unwrap();
        let mut line = [0_u8; 8];
        tokio::time::timeout(Duration::from_secs(20), pipes.stdout.read_exact(&mut line)).await.unwrap().unwrap();
        assert_eq!(&line, b"started\n");
        let ended = process.end(Duration::from_millis(200)).await.unwrap();
        assert_eq!(ended.exit_code, None);
        // Nobody holds the other end of the pipe any more: the reader sees the end at once.
        assert_eq!(output(&mut pipes).await, "");
        assert!(started.elapsed() < Duration::from_secs(60));
    }

    #[tokio::test]
    async fn what_a_program_left_behind_is_killed_after_a_normal_end() {
        let (process, mut pipes) = Process::spawn(sh("sleep 120 & exit 3")).await.unwrap();
        let ended = process.end(Duration::from_secs(10)).await.unwrap();
        assert_eq!(ended.exit_code, Some(3));
        assert_eq!(output(&mut pipes).await, "");
    }

    #[tokio::test]
    async fn dropping_the_process_kills_the_run() {
        let (process, mut pipes) = Process::spawn(sh("sleep 120 & sleep 120")).await.unwrap();
        let started = Instant::now();
        // As when the task that owns the run is cancelled.
        drop(process);
        assert_eq!(output(&mut pipes).await, "");
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[tokio::test]
    async fn a_program_that_is_not_there_is_an_error_and_leaves_nothing() {
        let mut spec = sh("exit");
        spec.program = PathBuf::from("/no/such/program");
        assert!(Process::spawn(spec).await.is_err());
    }
}
