// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The process of a run on Windows, started with the system interfaces and not with the standard
//! library, which cannot do three things that a run needs:
//!
//! - the process is in a job object before it runs its first instruction, so nothing it starts
//!   can leave the job, and closing the job kills the whole tree;
//! - it inherits the three ends of its pipes and no other handle of the server;
//! - its environment is the one given here, with nothing of the server's.
//!
//! The process is treated as one that can be taken over: it executes the code of a user and
//! drives a browser on pages nobody controls.

use std::ffi::{OsStr, c_void};
use std::fs::File;
use std::io::{self, Read};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
    JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

/// How much of the standard error of a run is kept: it is a log for the people of the server.
const STDERR_KEPT_BYTES: usize = 64 * 1024;
/// How long the system may take to end the processes of a job that was terminated.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// What the processes of one run may use, all together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Processes alive at the same time.
    pub processes: u32,
    pub memory_bytes: u64,
}

pub struct Spec {
    pub program: PathBuf,
    pub arguments: Vec<String>,
    /// The working folder of the process.
    pub folder: PathBuf,
    /// The whole environment of the process.
    pub environment: Vec<(String, String)>,
    pub limits: Limits,
}

/// The two pipes that the host of the run speaks on.
pub struct Pipes {
    pub stdin: tokio::fs::File,
    pub stdout: tokio::fs::File,
}

/// A started process and its job. Dropping it kills every process of the run.
pub struct Process {
    stderr: tokio::task::JoinHandle<Vec<u8>>,
    process: OwnedHandle,
    /// Closed last: the job has "kill on close".
    job: OwnedHandle,
}

/// How a run left the machine.
#[derive(Debug)]
pub struct Ended {
    /// `None` when the program was still running and was killed.
    pub exit_code: Option<u32>,
    /// The end of what the run wrote on its standard error.
    pub stderr: String,
}

fn os_error(what: &'static str) -> impl Fn(windows::core::Error) -> io::Error {
    move |error| io::Error::other(format!("{what}: {error}"))
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

fn wide(text: impl AsRef<OsStr>) -> io::Result<Vec<u16>> {
    let text: Vec<u16> = text.as_ref().encode_wide().collect();
    if text.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a text for the system holds a zero character"));
    }
    Ok(text.into_iter().chain([0]).collect())
}

/// One argument in the form that the C runtime of the program splits again.
fn quoted(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '"']) {
        return argument.to_owned();
    }
    let mut result = String::from('"');
    let mut backslashes = 0;
    for character in argument.chars() {
        match character {
            '\\' => backslashes += 1,
            '"' => {
                result.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                backslashes = 0;
            }
            _ => {
                result.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
            }
        }
        if character != '\\' {
            result.push(character);
        }
    }
    result.extend(std::iter::repeat_n('\\', backslashes * 2));
    result.push('"');
    result
}

/// The environment as the system wants it: `NAME=value`, each ended by a zero, and a zero more.
fn environment_block(variables: &[(String, String)]) -> io::Result<Vec<u16>> {
    let mut block = Vec::new();
    for (name, value) in variables {
        if name.is_empty() || name.contains('=') {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the name of an environment variable is not valid"));
        }
        block.extend(wide(format!("{name}={value}"))?);
    }
    // An empty block needs two zeros as well.
    block.extend(if block.is_empty() { vec![0, 0] } else { vec![0] });
    Ok(block)
}

/// A pipe: (the end that reads, the end that writes). No end can be inherited.
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut read_end, mut write_end) = (HANDLE::default(), HANDLE::default());
    // SAFETY: both pointers are valid for a write; no attributes means handles that are not inherited.
    unsafe { CreatePipe(&raw mut read_end, &raw mut write_end, None, 0) }.map_err(os_error("create a pipe"))?;
    // SAFETY: the two handles were just returned by a successful call and have no other owner.
    Ok(unsafe { (OwnedHandle::from_raw_handle(read_end.0), OwnedHandle::from_raw_handle(write_end.0)) })
}

fn inheritable(handle: &OwnedHandle) -> io::Result<()> {
    // SAFETY: the handle is open: it is owned by the caller.
    unsafe { SetHandleInformation(raw(handle), HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }
        .map_err(os_error("let the process inherit its end of a pipe"))
}

/// The list of the attributes of a new process, here only the handles it inherits.
struct Attributes {
    /// The memory of the list. `usize` gives it the alignment of a pointer.
    buffer: Vec<usize>,
}

impl Attributes {
    /// A list that lets the process inherit `handles` and nothing else. `handles` must live, and
    /// stay where it is, as long as the list.
    fn inheriting(handles: &[HANDLE]) -> io::Result<Self> {
        let mut size = 0_usize;
        // SAFETY: the call with no list only writes the size it needs; it fails by design.
        let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &raw mut size) };
        let mut list = Self { buffer: vec![0; size.div_ceil(size_of::<usize>())] };
        // SAFETY: the buffer has at least `size` bytes, as the first call asked.
        unsafe { InitializeProcThreadAttributeList(Some(list.pointer()), 1, None, &raw mut size) }
            .map_err(os_error("prepare the attributes of the process"))?;
        // SAFETY: the list is initialized; the value points to `handles`, which the caller keeps
        // alive and in place until the list is dropped.
        unsafe {
            UpdateProcThreadAttribute(
                list.pointer(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handles.as_ptr().cast::<c_void>()),
                size_of_val(handles),
                None,
                None,
            )
        }
        .map_err(os_error("name the handles that the process inherits"))?;
        Ok(list)
    }

    fn pointer(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.buffer.as_mut_ptr().cast::<c_void>())
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: the list was initialized in `inheriting`, or the buffer is all zeros after a
        // failed initialization, which the function accepts as an empty list.
        unsafe { DeleteProcThreadAttributeList(self.pointer()) };
    }
}

fn job(limits: Limits) -> io::Result<OwnedHandle> {
    // SAFETY: no attributes and no name: a new job that nobody else can open by name.
    let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(os_error("create the job of the run"))?;
    // SAFETY: the handle was just returned by a successful call and has no other owner.
    let job = unsafe { OwnedHandle::from_raw_handle(job.0) };
    let mut information = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    information.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_JOB_MEMORY
        // A program that crashes ends: no dialog waits for a click that never comes.
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
    information.BasicLimitInformation.ActiveProcessLimit = limits.processes;
    information.JobMemoryLimit = usize::try_from(limits.memory_bytes).unwrap_or(usize::MAX);
    // SAFETY: the buffer is a structure of the class asked for, with its exact size.
    unsafe {
        SetInformationJobObject(
            raw(&job),
            JobObjectExtendedLimitInformation,
            (&raw const information).cast::<c_void>(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .map_err(os_error("set the limits of the run"))?;
    Ok(job)
}

fn alive(job: &OwnedHandle) -> io::Result<u32> {
    let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    // SAFETY: the buffer is a structure of the class asked for, with its exact size.
    unsafe {
        QueryInformationJobObject(
            Some(raw(job)),
            JobObjectBasicAccountingInformation,
            (&raw mut accounting).cast::<c_void>(),
            size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            None,
        )
    }
    .map_err(os_error("count the processes of the run"))?;
    Ok(accounting.ActiveProcesses)
}

/// Reads the standard error to its end, so the run never waits on a full pipe, and keeps its tail.
fn drain(mut pipe: File) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = [0_u8; 8192];
    // An error ends the reading as the end of the stream does: the log is only shorter.
    while let Ok(read @ 1..) = pipe.read(&mut chunk) {
        kept.extend_from_slice(&chunk[..read]);
        if kept.len() > 2 * STDERR_KEPT_BYTES {
            kept.drain(..kept.len() - STDERR_KEPT_BYTES);
        }
    }
    let cut = kept.len().saturating_sub(STDERR_KEPT_BYTES);
    kept.split_off(cut)
}

/// Starts the program. The calls to the system block for a short time: call it on the blocking pool.
fn start(spec: &Spec) -> io::Result<(Process, Pipes)> {
    let job = job(spec.limits)?;
    let (child_stdin, stdin) = pipe()?;
    let (stdout, child_stdout) = pipe()?;
    let (stderr, child_stderr) = pipe()?;
    let inherited = [raw(&child_stdin), raw(&child_stdout), raw(&child_stderr)];
    for end in [&child_stdin, &child_stdout, &child_stderr] {
        inheritable(end)?;
    }
    let mut attributes = Attributes::inheriting(&inherited)?;

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = inherited[0];
    startup.StartupInfo.hStdOutput = inherited[1];
    startup.StartupInfo.hStdError = inherited[2];
    startup.lpAttributeList = attributes.pointer();

    let program = wide(&spec.program)?;
    let line = std::iter::once(spec.program.to_string_lossy().into_owned())
        .chain(spec.arguments.iter().cloned())
        .map(|argument| quoted(&argument))
        .collect::<Vec<_>>()
        .join(" ");
    let mut line = wide(line)?;
    let environment = environment_block(&spec.environment)?;
    let folder = wide(&spec.folder)?;

    let mut created = PROCESS_INFORMATION::default();
    // SAFETY: every pointer is valid until the call returns. The command line is a buffer that
    // can be written, as the function asks. The environment is a UTF-16 block that ends with two
    // zeros. The startup structure is the extended one, as the flag says, and its list lives
    // until the end of this function.
    unsafe {
        CreateProcessW(
            PCWSTR(program.as_ptr()),
            Some(PWSTR(line.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            Some(environment.as_ptr().cast::<c_void>()),
            PCWSTR(folder.as_ptr()),
            &raw const startup.StartupInfo,
            &raw mut created,
        )
    }
    .map_err(os_error("start the program of the run"))?;
    // SAFETY: the two handles were just returned by a successful call and have no other owner.
    let (process, thread) = unsafe { (OwnedHandle::from_raw_handle(created.hProcess.0), OwnedHandle::from_raw_handle(created.hThread.0)) };
    // The ends of the process are closed here, or the readers would never see the end.
    drop((child_stdin, child_stdout, child_stderr));

    // The program is still suspended: it is in the job before it runs its first instruction.
    // SAFETY: both handles are open.
    if let Err(error) = unsafe { AssignProcessToJobObject(raw(&job), raw(&process)) } {
        // SAFETY: the process handle is open. A program that is not in the job is not left there.
        let _ = unsafe { windows::Win32::System::Threading::TerminateProcess(raw(&process), 1) };
        return Err(os_error("put the program into the job of the run")(error));
    }
    // SAFETY: the thread handle is open.
    unsafe { ResumeThread(raw(&thread)) };

    let pipes =
        Pipes { stdin: tokio::fs::File::from_std(File::from(stdin)), stdout: tokio::fs::File::from_std(File::from(stdout)) };
    Ok((Process { stderr: tokio::task::spawn_blocking(move || drain(File::from(stderr))), process, job }, pipes))
}

/// Waits for the end of the program, at most `limit`, then kills what is left of the run.
fn finish(process: &OwnedHandle, job: &OwnedHandle, limit: Duration) -> io::Result<Option<u32>> {
    let milliseconds = u32::try_from(limit.as_millis()).unwrap_or(u32::MAX - 1);
    // SAFETY: the process handle is open.
    let waited = unsafe { WaitForSingleObject(raw(process), milliseconds) };
    if waited != WAIT_OBJECT_0 && waited != WAIT_TIMEOUT {
        return Err(io::Error::other("wait for the end of the program of the run"));
    }
    let mut exit_code = None;
    if waited == WAIT_OBJECT_0 {
        let mut code = 0_u32;
        // SAFETY: the process handle is open and `code` is valid for a write.
        unsafe { GetExitCodeProcess(raw(process), &raw mut code) }.map_err(os_error("read the exit code of the run"))?;
        exit_code = Some(code);
    }
    // Also after a normal end: a process that the program left behind does not outlive the run.
    // SAFETY: the job handle is open, and its owner may terminate it.
    unsafe { TerminateJobObject(raw(job), 1) }.map_err(os_error("kill the processes of the run"))?;
    let deadline = Instant::now() + KILL_WAIT;
    while alive(job)? > 0 {
        if Instant::now() >= deadline {
            return Err(io::Error::other("processes of the run are still alive after the kill"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(exit_code)
}

impl Process {
    pub async fn spawn(spec: Spec) -> io::Result<(Self, Pipes)> {
        tokio::task::spawn_blocking(move || start(&spec)).await.map_err(io::Error::other)?
    }

    /// Lets the program end by itself for at most `grace`, then kills every process of the run
    /// and waits until none is left. A program that reads its input to the end ends by itself
    /// only after the caller dropped the pipes.
    pub async fn end(self, grace: Duration) -> io::Result<Ended> {
        let Self { stderr, process, job } = self;
        let exit_code = tokio::task::spawn_blocking(move || finish(&process, &job, grace)).await.map_err(io::Error::other)??;
        // Every process is dead, so the pipe has no writer and the reader ends.
        let stderr = stderr.await.map_err(io::Error::other)?;
        Ok(Ended { exit_code, stderr: String::from_utf8_lossy(&stderr).into_owned() })
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    const ROOMY: Limits = Limits { processes: 16, memory_bytes: 512 * 1024 * 1024 };

    fn system_root() -> String {
        std::env::var("SystemRoot").unwrap()
    }

    /// `cmd /d /c <command>` in the temporary folder, with a small environment.
    fn cmd(command: &str, limits: Limits) -> Spec {
        Spec {
            program: PathBuf::from(system_root()).join("System32").join("cmd.exe"),
            arguments: vec!["/d".to_owned(), "/c".to_owned(), command.to_owned()],
            folder: std::env::temp_dir(),
            environment: vec![
                ("SystemRoot".to_owned(), system_root()),
                ("PATH".to_owned(), format!(r"{}\System32", system_root())),
                ("ALYVIX_MARK".to_owned(), "a value with spaces".to_owned()),
            ],
            limits,
        }
    }

    /// Everything the program writes on its standard output, to its end.
    async fn output(pipes: &mut Pipes) -> String {
        let mut text = String::new();
        tokio::time::timeout(Duration::from_secs(30), pipes.stdout.read_to_string(&mut text)).await.unwrap().unwrap();
        text
    }

    #[test]
    fn an_argument_is_quoted_as_the_program_will_split_it() {
        assert_eq!(quoted("plain"), "plain");
        assert_eq!(quoted(""), "\"\"");
        assert_eq!(quoted("two words"), "\"two words\"");
        assert_eq!(quoted(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quoted(r"C:\a folder\"), r#""C:\a folder\\""#);
        assert_eq!(quoted(r"C:\plain\"), r"C:\plain\");
    }

    #[test]
    fn the_environment_block_ends_with_two_zeros_and_refuses_bad_names() {
        let block = environment_block(&[("A".to_owned(), "1".to_owned()), ("B".to_owned(), String::new())]).unwrap();
        assert_eq!(String::from_utf16(&block).unwrap(), "A=1\0B=\0\0");
        assert_eq!(environment_block(&[]).unwrap(), [0, 0]);
        assert!(environment_block(&[("A=B".to_owned(), "1".to_owned())]).is_err());
        assert!(environment_block(&[(String::new(), "1".to_owned())]).is_err());
        assert!(environment_block(&[("A".to_owned(), "1\0B=2".to_owned())]).is_err());
    }

    #[tokio::test]
    async fn the_program_gets_the_given_environment_and_folder_and_nothing_of_the_server() {
        // A variable of this process, to see that it does not reach the program.
        // SAFETY: the tests of this module do not read or write this variable anywhere else.
        unsafe { std::env::set_var("ALYVIX_OF_THE_SERVER", "secret") };
        let (process, mut pipes) = Process::spawn(cmd("set & cd", ROOMY)).await.unwrap();
        let text = output(&mut pipes).await;
        assert!(text.contains("ALYVIX_MARK=a value with spaces"), "{text}");
        assert!(!text.contains("ALYVIX_OF_THE_SERVER"), "{text}");
        assert!(!text.to_uppercase().contains("USERNAME="), "{text}");
        let folder = std::env::temp_dir().canonicalize().unwrap();
        let last = text.lines().last().unwrap().trim();
        assert_eq!(PathBuf::from(last).canonicalize().unwrap(), folder);
        let ended = process.end(Duration::from_secs(10)).await.unwrap();
        assert_eq!(ended.exit_code, Some(0));
    }

    #[tokio::test]
    async fn the_three_pipes_reach_the_program() {
        let (process, pipes) = Process::spawn(cmd("findstr x & echo problem 1>&2 & exit /b 7", ROOMY)).await.unwrap();
        let Pipes { mut stdin, stdout } = pipes;
        stdin.write_all(b"no\r\nx marks\r\n").await.unwrap();
        stdin.flush().await.unwrap();
        // `findstr` ends at the end of its input: dropping the file closes the write end.
        drop(stdin);
        let mut text = String::new();
        let mut stdout = stdout;
        tokio::time::timeout(Duration::from_secs(30), stdout.read_to_string(&mut text)).await.unwrap().unwrap();
        assert_eq!(text.trim(), "x marks");
        let ended = process.end(Duration::from_secs(10)).await.unwrap();
        assert_eq!(ended.exit_code, Some(7));
        assert_eq!(ended.stderr.trim(), "problem");
    }

    #[tokio::test]
    async fn a_run_that_does_not_end_is_killed_with_everything_it_started() {
        // The program starts another one that lives on, and waits itself: the shell and two pings,
        // and the console host that Windows gives them.
        let started = Instant::now();
        let command = "start /b ping -n 120 127.0.0.1 >nul & ping -n 120 127.0.0.1 >nul";
        let (process, mut pipes) = Process::spawn(cmd(command, ROOMY)).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while alive(&process.job).unwrap() < 3 {
            assert!(Instant::now() < deadline, "the processes never started");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let ended = process.end(Duration::from_millis(200)).await.unwrap();
        // `end` gives an error when a process is left: none is.
        assert_eq!(ended.exit_code, None);
        // Nobody holds the other end of the pipe any more: the reader sees the end at once.
        assert_eq!(output(&mut pipes).await, "");
        assert!(started.elapsed() < Duration::from_secs(60));
    }

    #[tokio::test]
    async fn dropping_the_process_kills_the_run() {
        let (process, mut pipes) = Process::spawn(cmd("ping -n 120 127.0.0.1 >nul", ROOMY)).await.unwrap();
        let started = Instant::now();
        // As when the task that owns the run is cancelled.
        drop(process);
        assert_eq!(output(&mut pipes).await, "");
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[tokio::test]
    async fn the_limit_of_processes_holds() {
        // The shell is the only process allowed: it cannot start the ping.
        let limits = Limits { processes: 1, ..ROOMY };
        let (process, mut pipes) = Process::spawn(cmd("ping -n 1 127.0.0.1 >nul & echo after", limits)).await.unwrap();
        let text = output(&mut pipes).await;
        assert!(text.contains("after"), "{text}");
        let ended = process.end(Duration::from_secs(10)).await.unwrap();
        assert!(!ended.stderr.is_empty(), "the shell says that it could not start the program");

        // With room for two, the same command starts it.
        let limits = Limits { processes: 2, ..ROOMY };
        let (process, mut pipes) = Process::spawn(cmd("ping -n 1 127.0.0.1 >nul & echo after", limits)).await.unwrap();
        assert!(output(&mut pipes).await.contains("after"));
        let ended = process.end(Duration::from_secs(20)).await.unwrap();
        assert!(ended.stderr.is_empty(), "{}", ended.stderr);
    }

    #[tokio::test]
    async fn a_program_that_is_not_there_is_an_error_and_leaves_nothing() {
        let mut spec = cmd("exit", ROOMY);
        spec.program = PathBuf::from(r"C:\no\such\program.exe");
        assert!(Process::spawn(spec).await.is_err());
    }
}
