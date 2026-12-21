// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! One run on this machine: a new folder, the process of the runtime, the session with it, the
//! report file, and the cleanup. Whatever happens, at the end no process of the run is alive and
//! its folder is gone. The orchestrator uses all of it for a local run; a runner uses the folder,
//! the process and the report, and relays the session.
//!
//! The identity of the tenant is not given here yet: until it is, the orchestrator executes no
//! local run outside tests, so no test case of a tenant runs with the account of the server.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::BufReader;
use uuid::Uuid;

pub use self::system::PYTHON;

use super::process::{Limits, Pipes, Process, Spec};
use super::run::{Executed, Failure, REPORT_FOLDER, Request, RunFile, TESTCASE_FILE, converse, file_path};
use crate::alpha::session::client::Session;

/// How long the runtime may take to end after `shutdown`, before it is killed.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
/// How many times the folder of a run is removed again when a file in it is still held.
const REMOVE_ATTEMPTS: u32 = 5;
/// The variable that names the folder of the Python packages to the runtime.
pub const PACKAGES_VARIABLE: &str = "ALYVIX_PACKAGES_DIR";

/// Where the runs of this machine find what they need. The same for every run.
#[derive(Debug, Clone)]
pub struct Place {
    /// Folder of the Python executable of the runtime (`alpha.runtime_home`).
    pub runtime_home: PathBuf,
    /// Folder of the browsers of the runtime, which a run only reads.
    pub browsers: PathBuf,
    /// Folder of the Python packages of the test cases (`ALYVIX_PACKAGES_DIR` of the runtime), an
    /// absolute path. `None`: the per-user data folder of each run, where no packages are.
    pub packages: Option<PathBuf>,
    /// Where the folder of each run is made.
    pub work_root: PathBuf,
    pub limits: Limits,
    /// A larger report file is refused.
    pub report_max_bytes: u64,
}

impl Place {
    /// The folder of a new run. Nothing is made yet.
    pub fn new_folder(&self) -> PathBuf {
        self.work_root.join(format!("run-{}", Uuid::new_v4().simple()))
    }
}

/// What Windows asks of a run: the name of Python, the variables that a program needs to start,
/// and how a link is recognised.
#[cfg(windows)]
mod system {
    use std::fs::{Metadata, OpenOptions};
    use std::io;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT};

    /// The Python executable in the folder of the runtime.
    pub const PYTHON: &str = "python.exe";

    /// The variables of the system, and the folders of the run in place of the profile of an
    /// account.
    pub fn environment(home: &str, temp: &str) -> io::Result<Vec<(String, String)>> {
        let system_root = std::env::var("SystemRoot").map_err(io::Error::other)?;
        Ok(vec![
            ("SystemRoot".to_owned(), system_root.clone()),
            ("windir".to_owned(), system_root.clone()),
            ("SystemDrive".to_owned(), system_root.chars().take(2).collect()),
            ("PATH".to_owned(), format!(r"{system_root}\System32;{system_root}")),
            ("TEMP".to_owned(), temp.to_owned()),
            ("TMP".to_owned(), temp.to_owned()),
            ("USERPROFILE".to_owned(), home.to_owned()),
            ("APPDATA".to_owned(), format!(r"{home}\AppData\Roaming")),
            ("LOCALAPPDATA".to_owned(), format!(r"{home}\AppData\Local")),
        ])
    }

    /// Opens a link itself and not what it points to.
    pub fn not_following(options: &mut OpenOptions) -> &mut OpenOptions {
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
    }

    /// A junction and a link say that they are a folder or a file as well.
    pub fn is_link(metadata: &Metadata) -> bool {
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }

    /// Makes the folder of a run. It takes the permissions of the work folder it is made in.
    pub async fn create_private(folder: &std::path::Path) -> io::Result<()> {
        tokio::fs::create_dir(folder).await
    }
}

/// What Linux asks of a run: the name of Python, the variables that a program needs to start,
/// and how a link is recognised.
#[cfg(target_os = "linux")]
mod system {
    use std::fs::{Metadata, OpenOptions};
    use std::io;
    use std::os::unix::fs::OpenOptionsExt;

    /// The Python executable in the folder of the runtime.
    pub const PYTHON: &str = "python";

    /// The folders of the run in place of the home of an account, and UTF-8 for the texts of
    /// Python whatever the machine has.
    pub fn environment(home: &str, temp: &str) -> io::Result<Vec<(String, String)>> {
        Ok(vec![
            ("PATH".to_owned(), "/usr/local/bin:/usr/bin:/bin".to_owned()),
            ("HOME".to_owned(), home.to_owned()),
            ("TMPDIR".to_owned(), temp.to_owned()),
            ("LANG".to_owned(), "C.UTF-8".to_owned()),
        ])
    }

    /// The open fails on a link, and does not wait on a pipe that a run left in the place of a
    /// file.
    pub fn not_following(options: &mut OpenOptions) -> &mut OpenOptions {
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
    }

    pub fn is_link(metadata: &Metadata) -> bool {
        metadata.file_type().is_symlink()
    }

    /// Makes the folder of a run for the account of the runner only, whatever the work folder
    /// and the mask of the process allow: it holds the files of the tenant.
    pub async fn create_private(folder: &std::path::Path) -> io::Result<()> {
        tokio::fs::DirBuilder::new().mode(0o700).create(folder).await
    }
}

/// The environment of a run: what Python, the browser library and the browser need to start, and
/// folders of the run in place of the profile of an account. Nothing of the server is in it.
pub fn environment(place: &Place, folder: &Path) -> io::Result<Vec<(String, String)>> {
    let text = |path: &Path| path.to_str().map(str::to_owned).ok_or_else(|| io::Error::other("a path of the run is not text"));
    let mut variables = system::environment(&text(&folder.join("home"))?, &text(&folder.join("tmp"))?)?;
    variables.push(("PLAYWRIGHT_BROWSERS_PATH".to_owned(), text(&place.browsers)?));
    if let Some(packages) = &place.packages {
        variables.push((PACKAGES_VARIABLE.to_owned(), text(packages)?));
    }
    Ok(variables)
}

/// Makes the folder of a run with the test case file and the files of its file parameters in it,
/// and starts the runtime there. The caller removes the folder with [`remove_folder`], also when
/// this fails.
pub async fn start(place: &Place, folder: &Path, archive: &[u8], files: &[RunFile]) -> io::Result<(Process, Pipes)> {
    system::create_private(folder).await?;
    for made in [&folder.join(REPORT_FOLDER), &folder.join("tmp"), &folder.join("home")] {
        tokio::fs::create_dir(made).await?;
    }
    tokio::fs::write(folder.join(TESTCASE_FILE), archive).await?;
    for (index, file) in files.iter().enumerate() {
        // A file name is one name, never a path: the file stays in its folder.
        let path = folder.join(file_path(index, &file.file_name));
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(path, &file.content).await?;
    }
    let spec = Spec {
        program: place.runtime_home.join(PYTHON),
        // Isolated mode: the folder of the run, which the run can write, is not a place where
        // Python looks for modules.
        arguments: ["-I", "-m", "alyvix", "session", "--stdio"].map(str::to_owned).to_vec(),
        folder: folder.to_owned(),
        environment: environment(place, folder)?,
        limits: place.limits,
    };
    Process::spawn(spec).await
}

/// Opens the only file of the report folder of a run, and says its size. `None`: the run wrote
/// no report. The folder and the file were in the hands of the run, which is not trusted: a link
/// is never followed, and nothing but a plain file of a sane size is opened. It is called when
/// the processes of the run are dead, so what is checked here does not change before it is used.
/// On Linux a process that left the group of the run may still live and change the folder
/// between the checks: it runs as the account of the runner, which reads the file, so it gains
/// nothing that it could not read itself.
pub fn open_report(folder: &Path, max_bytes: u64) -> Result<Option<(File, u64)>, Failure> {
    let broken = |what: &str| Failure::Report(what.to_owned());
    let report_dir = folder.join(REPORT_FOLDER);
    // The run could put a link to another folder in the place of its report folder.
    let examined = std::fs::symlink_metadata(&report_dir).map_err(|_| broken("the report folder cannot be examined"))?;
    if !examined.is_dir() || system::is_link(&examined) {
        return Err(broken("the report folder is not a plain folder"));
    }
    let mut entries = std::fs::read_dir(&report_dir).map_err(|_| broken("the report folder cannot be read"))?;
    let Some(first) = entries.next() else {
        return Ok(None);
    };
    if entries.next().is_some() {
        return Err(broken("the report folder holds more than one file"));
    }
    let path = first.map_err(|_| broken("the report folder cannot be read"))?.path();
    // A link is not followed; the checks are made on the open file.
    let file: File = system::not_following(OpenOptions::new().read(true)).open(&path).map_err(|_| broken("the report file cannot be opened"))?;
    let metadata = file.metadata().map_err(|_| broken("the report file cannot be examined"))?;
    if !metadata.is_file() || system::is_link(&metadata) {
        return Err(broken("the report is not a plain file"));
    }
    if metadata.len() > max_bytes {
        return Err(broken("the report file is too large"));
    }
    Ok(Some((file, metadata.len())))
}

/// Copies the report of a run into the spool. `false`: the run wrote no report.
fn take_report(folder: &Path, target: &Path, max_bytes: u64) -> Result<bool, Failure> {
    let Some((file, size)) = open_report(folder, max_bytes)? else {
        return Ok(false);
    };
    let copied = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .and_then(|mut spooled| io::copy(&mut file.take(size), &mut spooled));
    if !matches!(copied, Ok(written) if written == size) {
        let _ = std::fs::remove_file(target);
        return Err(Failure::Report("the report file cannot be copied to the spool".to_owned()));
    }
    Ok(true)
}

pub async fn remove_folder(folder: &Path) {
    for attempt in 1..=REMOVE_ATTEMPTS {
        match tokio::fs::remove_dir_all(folder).await {
            Ok(()) => return,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            // A scanner may hold a file for a moment after the processes ended.
            Err(_) if attempt < REMOVE_ATTEMPTS => tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await,
            Err(error) => tracing::error!("The folder of a run could not be removed: {}: {error}", folder.display()),
        }
    }
}

/// Executes one run and cleans up after it. The report goes into `spool`.
pub async fn execute(place: &Place, spool: &Path, request: Request) -> Result<Executed, Failure> {
    let folder = place.new_folder();
    let outcome = execute_in(place, spool, request, &folder).await;
    remove_folder(&folder).await;
    outcome
}

async fn execute_in(place: &Place, spool: &Path, request: Request, folder: &Path) -> Result<Executed, Failure> {
    let time_limit = request.time_limit;
    let (archive, files, options) = request.split();
    let (process, pipes) = start(place, folder, &archive, &files).await.map_err(Failure::Start)?;

    let mut session = Session::new(BufReader::new(pipes.stdout), pipes.stdin);
    let conversed = tokio::time::timeout(time_limit, converse(&mut session, options)).await;
    // After a timeout or an error nothing is waited for: everything is killed at once.
    let grace = if matches!(conversed, Ok(Ok(_))) { SHUTDOWN_GRACE } else { Duration::ZERO };
    let ended = process.end(grace).await.map_err(Failure::Start)?;
    let (runtime, finished) = match conversed {
        Ok(Ok(done)) => done,
        Ok(Err(failure)) => {
            // The standard error of the runtime is its technical log: it says why.
            tracing::warn!("A run failed ({}): {}", failure.code(), ended.stderr.trim());
            return Err(failure);
        }
        Err(_) => return Err(Failure::TimeLimit(time_limit)),
    };

    // Every process of the run is dead: the file cannot change while it is copied.
    let target = spool.join(format!("{}.alyvix-report", finished.run_id.simple()));
    let (taken_from, copy_to, max_bytes) = (folder.to_owned(), target.clone(), place.report_max_bytes);
    let found = tokio::task::spawn_blocking(move || take_report(&taken_from, &copy_to, max_bytes))
        .await
        .map_err(|error| Failure::Report(error.to_string()))??;
    Ok(Executed {
        runtime_version: runtime.runtime_version,
        platform: runtime.platform,
        finished,
        report: found.then_some(target),
    })
}

#[cfg(test)]
pub mod tests {
    use std::collections::BTreeMap;

    use serde_json::Map;

    use super::*;
    use crate::alpha::entities::enums::{Platform, RunExit};
    use crate::alpha::schemas::FileName;
    use crate::alpha::session::messages::Trigger;
    use crate::alpha::session::testing;

    /// A place for the runs of one test and their spool, under the temporary folder.
    /// The folder to remove at the end is the parent of the work folder and of the spool.
    pub fn place(limits: Limits) -> (Place, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("alyvix-local-test-{}", Uuid::new_v4().simple()));
        let place = Place {
            runtime_home: testing::runtime_home(),
            browsers: testing::browsers(),
            packages: None,
            work_root: root.join("work"),
            limits,
            report_max_bytes: 64 * 1024 * 1024,
        };
        let spool = root.join("spool");
        std::fs::create_dir_all(&place.work_root).unwrap();
        std::fs::create_dir_all(&spool).unwrap();
        (place, spool, root)
    }

    pub const LIMITS: Limits = Limits { processes: 200, memory_bytes: 2 * 1024 * 1024 * 1024 };

    pub fn request(archive: Vec<u8>, time_limit: Duration) -> Request {
        Request {
            archive,
            trigger: Trigger::Manual,
            testcase_name: "page".to_owned(),
            arguments: Map::new(),
            secrets: BTreeMap::new(),
            store_screenshots: false,
            time_limit,
            packages: Vec::new(),
            files: Vec::new(),
        }
    }

    pub fn left_in(folder: &Path) -> usize {
        std::fs::read_dir(folder).unwrap().count()
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_RUNTIME_HOME"]
    async fn a_run_opens_a_page_in_a_browser_inside_the_job_and_leaves_only_its_report() {
        let (place, spool, root) = place(LIMITS);
        let archive = testing::archive(testing::page("data:text/html,<title>ok</title><h1>ok</h1>")).await;
        let executed = execute(&place, &spool, request(archive, Duration::from_secs(120))).await.unwrap();
        assert_eq!((executed.finished.exit, executed.finished.error_code.as_deref()), (RunExit::Ok, None));
        assert_eq!(executed.platform, if cfg!(windows) { Platform::Windows } else { Platform::Linux });
        assert!(!executed.runtime_version.is_empty());
        let report = executed.report.expect("a run writes its report");
        assert!(report.starts_with(&spool) && std::fs::metadata(&report).unwrap().len() > 0);
        // The folder of the run is gone, with the profile and the temporary files of the browser.
        assert_eq!(left_in(&place.work_root), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A file of the tenant for the parameter `data`.
    pub fn data_file(file_name: &str, content: &[u8]) -> (String, RunFile) {
        ("data".to_owned(), RunFile { file_name: FileName::try_from(file_name.to_owned()).unwrap(), content: content.to_vec() })
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_RUNTIME_HOME"]
    async fn the_file_of_a_file_parameter_reaches_the_test_case_and_goes_with_the_folder() {
        let (place, spool, root) = place(LIMITS);
        let archive = testing::archive(testing::giving_file("input.csv: from the server")).await;
        let given = Request { files: vec![data_file("input.csv", b"from the server")], ..request(archive.clone(), Duration::from_secs(120)) };
        let executed = execute(&place, &spool, given).await.unwrap();
        assert_eq!((executed.finished.exit, executed.finished.error_code.as_deref()), (RunExit::Ok, None), "{:?}", executed.finished.error_message);
        // The report names the file, not its path.
        let report = std::fs::read(executed.report.unwrap()).unwrap();
        let run = crate::alpha::ingest::report::read(&report, &alyvix_format::Limits::default()).unwrap().run;
        assert_eq!(run.arguments.get("data"), Some(&serde_json::json!("input.csv")));
        assert_eq!(left_in(&place.work_root), 0);

        // Without the file the runtime refuses the run and names the parameter.
        let failure = execute(&place, &spool, request(archive, Duration::from_secs(120))).await.unwrap_err();
        assert!(matches!(&failure, Failure::Refused { message, .. } if message.contains("'data'")), "{failure:?}");
        assert_eq!(left_in(&place.work_root), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_RUNTIME_HOME"]
    async fn a_run_over_its_time_limit_is_killed_and_leaves_nothing() {
        let (place, spool, root) = place(LIMITS);
        let archive = testing::archive(testing::page("data:text/html,<h1>ok</h1>")).await;
        // The runtime needs more than this to start.
        let failure = execute(&place, &spool, request(archive, Duration::from_millis(50))).await.unwrap_err();
        assert!(matches!(failure, Failure::TimeLimit(_)), "{failure:?}");
        assert_eq!(failure.code(), "run_time_limit");
        assert_eq!((left_in(&place.work_root), left_in(&spool)), (0, 0));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_RUNTIME_HOME"]
    async fn a_file_that_is_not_a_test_case_is_refused_by_the_runtime() {
        let (place, spool, root) = place(LIMITS);
        let failure = execute(&place, &spool, request(b"not an archive".to_vec(), Duration::from_secs(60))).await.unwrap_err();
        assert!(matches!(failure, Failure::Refused { .. }), "{failure:?}");
        assert_eq!(failure.code(), "archive_invalid");
        assert_eq!((left_in(&place.work_root), left_in(&spool)), (0, 0));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_one_plain_file_of_a_sane_size_is_taken_as_the_report() {
        let root = std::env::temp_dir().join(format!("alyvix-report-test-{}", Uuid::new_v4().simple()));
        let (run, spool) = (root.join("run"), root.join("spool"));
        let reports = run.join(REPORT_FOLDER);
        std::fs::create_dir_all(&reports).unwrap();
        std::fs::create_dir_all(&spool).unwrap();
        let target = spool.join("r.alyvix-report");

        // No file: the run wrote no report, and that is not an error.
        assert!(!take_report(&run, &target, 10).unwrap());

        std::fs::write(reports.join("run.alyvix-report"), b"12345").unwrap();
        assert!(take_report(&run, &target, 5).unwrap());
        assert_eq!(std::fs::read(&target).unwrap(), b"12345");
        std::fs::remove_file(&target).unwrap();

        // One byte over the limit: refused, and nothing is left in the spool.
        assert!(matches!(take_report(&run, &target, 4), Err(Failure::Report(_))));
        assert!(!target.exists());

        // A folder in the place of the file, and two files, are refused.
        std::fs::remove_file(reports.join("run.alyvix-report")).unwrap();
        std::fs::create_dir(reports.join("run.alyvix-report")).unwrap();
        assert!(matches!(take_report(&run, &target, 10), Err(Failure::Report(_))));
        std::fs::remove_dir(reports.join("run.alyvix-report")).unwrap();
        std::fs::write(reports.join("a"), b"1").unwrap();
        std::fs::write(reports.join("b"), b"2").unwrap();
        assert!(matches!(take_report(&run, &target, 10), Err(Failure::Report(_))));
        assert!(!target.exists());

        // A link to a folder with one file, in the place of the report folder, is not followed.
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("secret"), b"1").unwrap();
        std::fs::remove_dir_all(&reports).unwrap();
        #[cfg(windows)]
        {
            // A junction needs no privilege, and the standard library cannot make one.
            let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).args([&reports, &elsewhere]).output().unwrap();
            assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&elsewhere, &reports).unwrap();
        assert_eq!(std::fs::read(reports.join("secret")).unwrap(), b"1");
        assert!(matches!(take_report(&run, &target, 10), Err(Failure::Report(_))));
        assert!(!target.exists());
        #[cfg(windows)]
        std::fs::remove_dir(&reports).unwrap();
        #[cfg(unix)]
        std::fs::remove_file(&reports).unwrap();

        // A link to a file, in the place of the report file, is not followed either.
        #[cfg(unix)]
        {
            std::fs::create_dir(&reports).unwrap();
            std::os::unix::fs::symlink(elsewhere.join("secret"), reports.join("run.alyvix-report")).unwrap();
            assert!(matches!(take_report(&run, &target, 10), Err(Failure::Report(_))));
            assert!(!target.exists());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
