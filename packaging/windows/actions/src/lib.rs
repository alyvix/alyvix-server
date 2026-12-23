// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The custom actions of the Windows installer of Alyvix Server (`packaging/windows`): what
//! Windows Installer cannot do with its own tables.
//!
//! - Before the pages: propose the answers (`DetectSettings`), check a page (`ValidatePage`),
//!   choose a folder or a file (`BrowseFolder`, `BrowseFile`).
//! - With the rights of the administrator: check the program folder (`CheckProgramFolder`),
//!   stop and start the services, and run the installed `alyvix-server.exe` with
//!   `--install-service`, `--configure -` and `--uninstall-service`. The answers reach
//!   `--configure` on its standard input, so a password is never part of a command line.
//!
//! The installer writes no configuration itself: `--configure` is the only writer, and an
//! installation that is undone removes a `config.json` that it made (`RemoveConfiguration`).
#![cfg(windows)]

mod browse;
// The same code proposes the answers of `alyvix-server --setup`.
#[path = "../../../../src/platform/detect.rs"]
mod detect;
// The same rule as the server's check of its data folder.
#[path = "../../../../src/platform/ownership.rs"]
mod ownership;
mod services;
mod session;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_INSTALL_FAILURE, ERROR_SUCCESS};
use windows::Win32::System::ApplicationInstallationAndServicing::MSIHANDLE;

use ownership::Foreign;
use session::{ACTION_DATA, Session};

/// Where the installer keeps the folder and the role it installed with.
const INSTALLED_KEY: &str = r"SOFTWARE\Alyvix\Server\Installer";
/// The service of the older product, which `--install-service` removes.
const OLD_SERVICE_KEY: &str = r"SYSTEM\CurrentControlSet\Services\Alyvix Service";
/// Where the server writes the values of its configuration that are not secret, named as the
/// properties below, at every start of the orchestrator and after every `--configure`.
const CURRENT_KEY: &str = r"SOFTWARE\Alyvix\Server\Setup";

/// A setting that the pages ask: the property of the installer, the key of `--configure`, and
/// what a new machine is proposed when nothing better is found (the default of the server).
struct Setting {
    property: &'static str,
    key: &'static str,
    new_machine: &'static str,
}

const fn setting(property: &'static str, key: &'static str, new_machine: &'static str) -> Setting {
    Setting { property, key, new_machine }
}

const SETTINGS: [Setting; 13] = [
    setting("PYTHON_HOME", "system.python_home", ""),
    setting("TEST_CASE_PATH", "system.test_case_path", ""),
    setting("SERVER_PORT", "server.port", "443"),
    setting("ORCHESTRATOR_PORT", "orchestrator.port", "7443"),
    setting("DB_HOST", "server.database.host", "localhost"),
    setting("DB_PORT", "server.database.port", "5432"),
    setting("DB_NAME", "server.database.name", "alyvix_server"),
    setting("DB_USERNAME", "server.database.username", ""),
    setting("DB_SSL_ROOT_CERT", "server.database.ssl_root_cert", ""),
    setting("LOG_LEVEL", "server.log_level", "error"),
    setting("ALPHA_ENABLED", "alpha.enabled", "0"),
    setting("RUNTIME_HOME", "alpha.runtime_home", ""),
    setting("RUNNER_LISTEN", "alpha.runner.listen", ""),
];
/// Never among the current values: an empty answer keeps the password there is.
const PASSWORD: Setting = setting("DB_PASSWORD", "server.database.password", "");

/// What a machine is installed as: the server, or only the files for a runner.
const SERVER_ROLE: &str = "server";
const RUNNER_ROLE: &str = "runner";

/// How long a command of the server may take: `--install-service` sets the permissions of
/// every file of the data folder.
const COMMAND_TIME: Duration = Duration::from_secs(600);
/// How long the server may take to answer after its services started.
const READY_TIME: Duration = Duration::from_secs(90);
/// How long the services are watched when the port of the web server is not known.
const WATCH_TIME: Duration = Duration::from_secs(15);
/// The port of the web server when `config.json` gives none.
const DEFAULT_PORT: &str = "443";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Runs an action and gives Windows Installer its result. A fault of the action itself must
/// not cross into the program that called it.
fn action(handle: MSIHANDLE, run: fn(&Session) -> Result<(), String>) -> u32 {
    let session = Session(handle);
    match std::panic::catch_unwind(|| run(&Session(handle))) {
        Ok(Ok(())) => ERROR_SUCCESS.0,
        Ok(Err(message)) => {
            session.fail(&message);
            ERROR_INSTALL_FAILURE.0
        }
        Err(_) => {
            session.fail("The installer of Alyvix Server met an error of its own. The log of the installation says where.");
            ERROR_INSTALL_FAILURE.0
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Before the pages
// ---------------------------------------------------------------------------------------------

/// Proposes the answers that were not given on the command line.
///
/// - The folder and the role: the ones of the installed version. A change, a repair and a
///   removal always take the folder of the installed version, also when the command line names
///   another one: their elevated part runs the program of that folder as the system.
/// - A machine whose server has a configuration: its current values, so that an installation
///   that changes nothing writes nothing.
/// - A new machine (no `config.json`), with pages: the values that an earlier installation left,
///   else the Python and the PostgreSQL found in the registry, then the defaults of the server.
///   Without pages nothing found is taken: nobody would see it.
/// - A machine with a `config.json` but no current values (a server set up by hand that never
///   started this version): nothing is proposed, an empty field keeps its value, and the pages
///   say so (`EXISTING_DATA`).
///
/// It also says to the pages whether the machine is new (`NEW_MACHINE`: the role and the
/// password of the database are then needed) and whether it has the service of the older
/// product (`OLD_SERVICE`).
#[unsafe(no_mangle)]
pub extern "system" fn DetectSettings(handle: MSIHANDLE) -> u32 {
    action(handle, |session| {
        let installed = |name: &str| detect::registry_text(INSTALLED_KEY, name).unwrap_or_default();
        if session.property("INSTALL_ROLE").is_empty() {
            let role = installed("Role");
            session.set_property("INSTALL_ROLE", if role.is_empty() { SERVER_ROLE } else { &role });
        }
        // Windows Installer does not remember a folder that was chosen: without this, a new
        // version, a change and a removal would look for the program in the default folder.
        let folder = installed("InstallFolder");
        let maintenance = !session.property("Installed").is_empty();
        if !folder.is_empty() && (maintenance || session.property("INSTALLFOLDER").is_empty()) {
            session.set_property("INSTALLFOLDER", &folder);
        }
        let configured = has_configuration();
        let known = configured && saved("SERVER_PORT").is_some();
        let pages = session.property("UILevel").parse::<u32>().is_ok_and(|level| level >= 4);
        let new_machine = pages && !configured;
        let found = if new_machine { detect::found() } else { detect::Found::default() };
        for setting in &SETTINGS {
            if !session.property(setting.property).is_empty() {
                continue;
            }
            let proposed = if known {
                saved(setting.property).unwrap_or_default()
            } else if new_machine {
                let found = match setting.property {
                    "PYTHON_HOME" => found.python_homes.first().cloned(),
                    "TEST_CASE_PATH" => found.test_case_path.clone(),
                    "DB_SSL_ROOT_CERT" => found.ssl_root_cert.clone(),
                    "DB_PORT" => found.database_port.map(|port| port.to_string()),
                    _ => None,
                };
                // What an earlier installation on this machine used comes first.
                saved(setting.property).filter(|value| !value.is_empty()).or(found).unwrap_or_else(|| setting.new_machine.to_owned())
            } else {
                String::new()
            };
            session.set_property(setting.property, &proposed);
        }
        // A check box is ticked by any value of its property.
        session.set_property("ALPHA_CHECK", if session.property("ALPHA_ENABLED") == "1" { "1" } else { "" });
        session.set_property("EXISTING_DATA", if pages && !known && configured { "1" } else { "" });
        session.set_property("NEW_MACHINE", if new_machine { "1" } else { "" });
        let old_service = detect::registry_text(OLD_SERVICE_KEY, "ImagePath").is_some();
        session.set_property("OLD_SERVICE", if old_service { "1" } else { "" });
        Ok(())
    })
}

/// Where the configuration of a server is.
fn configuration_file() -> Option<PathBuf> {
    std::env::var_os("ProgramData").map(|folder| Path::new(&folder).join(r"Alyvix\config.json"))
}

/// True when the machine has the configuration of a server. Every user can see that the file
/// is there; only the administrators can read it.
fn has_configuration() -> bool {
    configuration_file().is_some_and(|file| file.is_file())
}

/// The value that the server left for a setting the last time it read or wrote its configuration.
fn saved(name: &str) -> Option<String> {
    detect::registry_text(CURRENT_KEY, name)
}

/// The value that `config.json` holds for a setting, as far as the installer can know it: the
/// one that was left, while that file is there.
fn current(name: &str) -> Option<String> {
    if has_configuration() { saved(name) } else { None }
}

/// Why the page named by `VALIDATE_PAGE` cannot be left, in `PAGE_ERROR`; empty when it can.
#[unsafe(no_mangle)]
pub extern "system" fn ValidatePage(handle: MSIHANDLE) -> u32 {
    action(handle, |session| {
        let error = page_error(&session.property("VALIDATE_PAGE"), &|name| session.property(name));
        session.set_property("PAGE_ERROR", &error.unwrap_or_default());
        Ok(())
    })
}

fn page_error(page: &str, property: &dyn Fn(&str) -> String) -> Option<String> {
    let port = |name: &str, label: &str| {
        let value = property(name);
        (!value.is_empty() && !value.parse::<u16>().is_ok_and(|port| port > 0))
            .then(|| format!("{label}: \"{value}\" is not a port. Write a number from 1 to 65535."))
    };
    let file = |name: &str, label: &str| {
        let value = property(name);
        (!value.is_empty() && !Path::new(&value).is_file())
            .then(|| format!("{label}: the file {value} does not exist. Choose the file with Browse, or empty the field."))
    };
    // The server cannot start without them. An empty field keeps what is stored only where the
    // page says so: the password of a server that has one, and every field of a machine whose
    // configuration the installer cannot read.
    let needed = |name: &str, label: &str, unless: &str| {
        (property(unless) != "1" && property(name).is_empty())
            .then(|| format!("{label}: the server needs it to reach its database. Write it."))
    };
    match page {
        "database" => port("DB_PORT", "Port")
            .or_else(|| needed("DB_USERNAME", "Role", "EXISTING_DATA"))
            .or_else(|| (property("NEW_MACHINE") == "1").then(|| needed("DB_PASSWORD", "Password", "")).flatten())
            .or_else(|| file("DB_SSL_ROOT_CERT", "Certificate of the authority")),
        "old" => {
            let home = property("PYTHON_HOME");
            (!home.is_empty() && !Path::new(&home).join("python.exe").is_file()).then(|| {
                format!(
                    "Python folder: {home} has no python.exe. Choose the folder where the Python with Alyvix 3 is installed, \
                     or empty the field if this server runs no Alyvix 3 test case."
                )
            })
        }
        "new" => {
            let home = property("RUNTIME_HOME");
            (!home.is_empty() && !Path::new(&home).is_dir()).then(|| {
                format!("Folder of the runtime: {home} does not exist. Choose the folder with Browse, or empty the field.")
            })
        }
        "ports" => port("SERVER_PORT", "Port of the web server").or_else(|| port("ORCHESTRATOR_PORT", "Internal port")),
        _ => None,
    }
}

/// Lets the administrator choose a folder for the property that `BROWSE_PROPERTY` names.
#[unsafe(no_mangle)]
pub extern "system" fn BrowseFolder(handle: MSIHANDLE) -> u32 {
    action(handle, |session| browse(session, true))
}

/// Lets the administrator choose a file for the property that `BROWSE_PROPERTY` names.
#[unsafe(no_mangle)]
pub extern "system" fn BrowseFile(handle: MSIHANDLE) -> u32 {
    action(handle, |session| browse(session, false))
}

fn browse(session: &Session, folder: bool) -> Result<(), String> {
    let property = session.property("BROWSE_PROPERTY");
    if let Some(chosen) = browse::choose(folder, &session.property(&property)) {
        session.set_property(&property, &chosen);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// From the pages to the elevated part
// ---------------------------------------------------------------------------------------------

/// Gives each action of the elevated part what it needs: such an action reads one property
/// only, the one that has its name. It runs before anything is stopped or replaced, so it sees
/// the services as they were.
#[unsafe(no_mangle)]
pub extern "system" fn PrepareActions(handle: MSIHANDLE) -> u32 {
    action(handle, |session| {
        // Windows Installer repairs a product installed for the machine with full rights for
        // every user, and would write the answers that such a user gives on the command line.
        let removal = session.property("REMOVE").eq_ignore_ascii_case("ALL");
        if !session.property("Installed").is_empty() && !removal && !session::started_by_an_administrator() {
            return Err("Only an administrator can change or repair Alyvix Server. Start the installer from an account of \
                        the Administrators group, or from a command prompt opened with \"Run as administrator\". \
                        Nothing was changed."
                .to_owned());
        }
        let role = session.property("INSTALL_ROLE");
        if ![SERVER_ROLE, RUNNER_ROLE].contains(&role.as_str()) {
            return Err(format!("INSTALL_ROLE is \"{role}\": it must be {SERVER_ROLE} or {RUNNER_ROLE}. Nothing was installed."));
        }
        let server_role = role == SERVER_ROLE;
        // The pages ask for them; without pages nothing has been changed on the machine yet.
        let first = !has_configuration();
        let missing = ["DB_USERNAME", "DB_PASSWORD"].iter().any(|name| session.property(name).is_empty());
        if server_role && first && missing && !session.property("REMOVE").eq_ignore_ascii_case("ALL") {
            return Err("A first installation of Alyvix Server needs the role and the password of its PostgreSQL database. \
                        Without the pages, give them to msiexec: DB_USERNAME=... DB_PASSWORD=... (and DB_HOST, DB_PORT, \
                        DB_SSL_ROOT_CERT when they are not the defaults). Nothing was installed."
                .to_owned());
        }
        let executable = session.property("SERVER_EXE");
        for name in ["AlyvixInstallService", "AlyvixUninstallService"] {
            session.set_property(name, &executable);
        }
        // Before anything is stopped or copied, and again once Windows Installer has closed the
        // folder: what came in meanwhile stays out too.
        let folder = session.property("INSTALLFOLDER");
        for name in ["AlyvixCheckProgramFolder", "AlyvixCheckClosedFolder"] {
            session.set_property(name, &folder);
        }
        // An installation that is undone removes the configuration only when it made it.
        let made = if first { configuration_file().map(|file| file.display().to_string()) } else { None };
        session.set_property("AlyvixRollbackConfigure", &made.unwrap_or_default());
        let server = [services::ORCHESTRATOR, services::WEB_SERVER];
        let were: Vec<(&str, (bool, bool))> =
            server.into_iter().chain([services::RUNNER]).map(|name| (name, services::installed_and_running(name))).collect();
        // An installation that is undone removes the services only when it made them.
        session.set_property("AlyvixRollbackInstall", if were[0].1.0 { "" } else { &executable });
        // It starts again what ran. The orchestrator first: the web server needs it.
        let ran: Vec<&str> = were.iter().filter(|(_, (_, running))| *running).map(|(name, _)| *name).collect();
        session.set_property("AlyvixRollbackStop", &ran.join(","));
        // At the end the server runs, and the runner of a machine that has one.
        let start: &[&str] = if server_role { &[server[0], server[1], services::RUNNER] } else { &[services::RUNNER] };
        // With the port where the web server answers when the server is ready.
        let mut port = session.property("SERVER_PORT");
        if port.is_empty() && first {
            port = DEFAULT_PORT.to_owned();
        }
        session.set_property("AlyvixStartServices", &format!("{}|{port}", start.join(",")));
        let answers = answers(&|name| session.property(name), &current)?;
        session.set_property("AlyvixConfigure", &format!("{executable}\n{answers}"));
        Ok(())
    })
}

/// The answers as `--configure -` reads them, a line `KEY=VALUE` each: only the ones that differ
/// from the value that the pages proposed (`current`), so that a value changed by hand in
/// `config.json` after the last start of the server is not put back. A field that was emptied
/// is a line `KEY=`, which takes the member away; the password is given or left as it is.
fn answers(property: &dyn Fn(&str) -> String, current: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut lines = String::new();
    for setting in SETTINGS.iter().chain([&PASSWORD]) {
        let value = property(setting.property);
        if value.contains(['\r', '\n']) {
            return Err(format!("The value of {} must be one line.", setting.property));
        }
        if value != current(setting.property).unwrap_or_default() {
            lines.push_str(&format!("{}={value}\n", setting.key));
        }
    }
    Ok(lines)
}

// ---------------------------------------------------------------------------------------------
// The elevated part
// ---------------------------------------------------------------------------------------------

/// Refuses a program folder that holds a link, or an item of an account other than the system,
/// the Windows installer and the Administrators. The services and the steps below run as the
/// system from this folder, and Windows loads a DLL from the folder of a program before the
/// program starts: a folder made beforehand by another user, or a file that such a user put in
/// it, would run as the system. Given nothing, it does nothing.
#[unsafe(no_mangle)]
pub extern "system" fn CheckProgramFolder(handle: MSIHANDLE) -> u32 {
    action(handle, |session| {
        let folder = session.property(ACTION_DATA);
        if folder.is_empty() {
            return Ok(());
        }
        match ownership::find_foreign(vec![PathBuf::from(&folder)], &[]) {
            Ok(None) => Ok(()),
            Ok(Some(foreign)) => Err(refusal(&folder, &foreign)),
            Err(error) => Err(format!(
                "The program folder {folder} could not be checked: {error}. Nothing was changed. Run the installer again \
                 from an account of the Administrators, or choose another folder."
            )),
        }
    })
}

/// What the administrator reads when the program folder is refused.
fn refusal(folder: &str, foreign: &Foreign) -> String {
    let (what, item) = match foreign {
        Foreign::Link(item) => ("is a link".to_owned(), item),
        Foreign::Owner(item, owner) => (
            format!("belongs to {}, not to the system or to the Administrators", ownership::account_name(owner)),
            item,
        ),
    };
    format!(
        "{} {what}. The services of Alyvix Server run as the system from {folder}, so everything in it must belong to the \
         Administrators: another account could have put a program or a DLL there. Nothing was changed. Delete {} if you \
         do not know it, or install into another folder (a new folder under Program Files is safe), then run the \
         installer again.",
        item.display(),
        item.display()
    )
}

/// Removes the `config.json` that an installation which is undone wrote: it holds the password
/// of the database in clear until the orchestrator first starts. Given nothing (the file was
/// there before), it does nothing.
#[unsafe(no_mangle)]
pub extern "system" fn RemoveConfiguration(handle: MSIHANDLE) -> u32 {
    action(handle, |session| {
        let file = session.property(ACTION_DATA);
        if file.is_empty() {
            return Ok(());
        }
        match std::fs::remove_file(&file) {
            Ok(()) => session.log(&format!("Removed {file}, which this installation wrote.")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => session.log(&format!("{file} could not be removed: {error}. It holds the password of the database: delete it.")),
        }
        Ok(())
    })
}

/// Stops the services before their program is replaced or removed.
#[unsafe(no_mangle)]
pub extern "system" fn StopServices(handle: MSIHANDLE) -> u32 {
    action(handle, |_| {
        // The web server first: it needs the orchestrator.
        for name in [services::WEB_SERVER, services::ORCHESTRATOR, services::RUNNER] {
            services::stop(name)?;
        }
        Ok(())
    })
}

/// Registers the services and protects the files: `--install-service` of the server.
#[unsafe(no_mangle)]
pub extern "system" fn InstallService(handle: MSIHANDLE) -> u32 {
    action(handle, |session| {
        run_server(session, &session.property(ACTION_DATA), &["--install-service"], "")
            .map_err(|output| format!("The services of Alyvix Server could not be installed.\n\n{output}"))
    })
}

/// Writes the answers of the administrator: `--configure -` of the server.
#[unsafe(no_mangle)]
pub extern "system" fn Configure(handle: MSIHANDLE) -> u32 {
    action(handle, |session| {
        let data = session.property(ACTION_DATA);
        let (executable, answers) = data.split_once('\n').unwrap_or((&data, ""));
        run_server(session, executable, &["--configure", "-"], answers)
            .map_err(|output| format!("The configuration of Alyvix Server could not be written.\n\n{output}"))
    })
}

/// Starts the services it is given (their names, then `|` and the port of the web server when
/// the server must be seen ready), and waits until the server answers. A server that does not
/// start does not undo the installation: the files and the configuration are in place, and the
/// administrator is told what to read. While an installation is undone it only writes to the
/// log.
#[unsafe(no_mangle)]
pub extern "system" fn StartServices(handle: MSIHANDLE) -> u32 {
    action(handle, |session| {
        let data = session.property(ACTION_DATA);
        let (names, port) = data.split_once('|').unwrap_or((&data, ""));
        let mut result = Ok(());
        let mut server = false;
        for name in names.split(',').filter(|name| !name.is_empty()) {
            match services::start(name) {
                Ok(true) => {
                    session.log(&format!("The service {name} runs."));
                    server |= name == services::WEB_SERVER;
                }
                Ok(false) => session.log(&format!("The service {name} is not installed, or it is disabled.")),
                Err(problem) => {
                    result = Err(problem);
                    break;
                }
            }
        }
        if result.is_ok() && server && !session.undoing() {
            result = wait_until_ready(port.parse().ok());
        }
        match result {
            Ok(()) => {}
            Err(problem) if session.undoing() => session.log(&format!("Not started again: {problem}.")),
            Err(problem) => session.warn(&format!(
                "Alyvix Server is installed, but {problem}.\n\nThe reason is in the log of the server, in the folder \
                 %ProgramData%\\Alyvix\\logs. Often it is the database: check its address and password, change \
                 them with this installer (Change) and the services start again."
            )),
        }
        Ok(())
    })
}

/// Waits until the web server takes connections, which it does when the orchestrator has
/// reached its database and finished its start: a service says that it runs before that.
/// Without a port the two services are watched for a while.
fn wait_until_ready(port: Option<u16>) -> Result<(), String> {
    let began = Instant::now();
    loop {
        for name in [services::ORCHESTRATOR, services::WEB_SERVER] {
            if !services::installed_and_running(name).1 {
                return Err(format!("the service {name} stopped right after its start"));
            }
        }
        match port {
            Some(port) if TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(1)).is_ok() => {
                return Ok(());
            }
            Some(port) if began.elapsed() >= READY_TIME => {
                return Err(format!("its web server did not answer on the port {port} within {} seconds", READY_TIME.as_secs()));
            }
            None if began.elapsed() >= WATCH_TIME => return Ok(()),
            _ => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

/// Removes the services: `--uninstall-service` and `--uninstall-runner-service` of the server.
/// Given nothing, it does nothing: an installation that is undone keeps the services that
/// were there before it.
#[unsafe(no_mangle)]
pub extern "system" fn UninstallService(handle: MSIHANDLE) -> u32 {
    action(handle, |session| {
        let executable = session.property(ACTION_DATA);
        if executable.is_empty() {
            return Ok(());
        }
        for command in ["--uninstall-service", "--uninstall-runner-service"] {
            run_server(session, &executable, &[command], "")
                .map_err(|output| format!("The services of Alyvix Server could not be removed.\n\n{output}"))?;
        }
        Ok(())
    })
}

/// Runs the installed server with `arguments` and `input` on its standard input, and copies
/// what it prints to the log of the installation. The error is what the server said: its
/// messages are written for the administrator.
fn run_server(session: &Session, executable: &str, arguments: &[&str], input: &str) -> Result<(), String> {
    let mut child = Command::new(executable)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| format!("{executable} could not be started: {error}"))?;
    // Short enough for the buffer of the pipe; closed at once, so the server sees its end.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let printed = reader(child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let complained = reader(child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let deadline = Instant::now() + COMMAND_TIME;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                return Err(format!("{executable} {} did not end within {} minutes.", arguments.join(" "), COMMAND_TIME.as_secs() / 60));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(error) => return Err(format!("{executable} could not be waited for: {error}")),
        }
    };
    let printed = printed.join().unwrap_or_default();
    let complained = complained.join().unwrap_or_default();
    for line in printed.lines().chain(complained.lines()) {
        session.log(&format!("alyvix-server {}: {line}", arguments[0]));
    }
    if status.success() {
        return Ok(());
    }
    let said = if complained.trim().is_empty() { printed.trim() } else { complained.trim() };
    Err(if said.is_empty() { format!("{executable} {} failed without a message.", arguments.join(" ")) } else { said.to_owned() })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{Foreign, answers, page_error, refusal};

    #[test]
    fn a_refused_program_folder_names_the_item_and_what_to_do() {
        let planted = PathBuf::from(r"C:\Alyvix\server\version.dll");
        let message = refusal(r"C:\Alyvix\", &Foreign::Owner(planted.clone(), "S-1-5-32-545".to_owned()));
        assert!(message.starts_with(r"C:\Alyvix\server\version.dll belongs to BUILTIN\Users"), "{message}");
        assert!(message.contains("Nothing was changed. Delete C:\\Alyvix\\server\\version.dll"), "{message}");
        assert!(refusal(r"C:\Alyvix\", &Foreign::Link(planted)).contains("version.dll is a link"));
    }

    fn given<'a>(values: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> String + 'a {
        move |name| values.iter().find(|(property, _)| *property == name).map_or(String::new(), |(_, value)| (*value).to_owned())
    }

    #[test]
    fn only_the_answers_that_differ_from_the_current_values_are_given() {
        let current = |name: &str| match name {
            "SERVER_PORT" => Some("443".to_owned()),
            "PYTHON_HOME" => Some(r"C:\Python".to_owned()),
            "DB_HOST" => Some("localhost".to_owned()),
            _ => None,
        };
        // The port is changed, the Python folder emptied, the host left, the password given.
        let given = given(&[("SERVER_PORT", "8443"), ("DB_HOST", "localhost"), ("DB_PASSWORD", "a=b c")]);
        assert_eq!(answers(&given, &current).unwrap(), "system.python_home=\nserver.port=8443\nserver.database.password=a=b c\n");
        // Nothing changed, no password: nothing to write.
        assert_eq!(answers(&|name| current(name).unwrap_or_default(), &current).unwrap(), "");
    }

    #[test]
    fn an_answer_of_two_lines_is_refused() {
        assert!(answers(&given(&[("DB_HOST", "a\nserver.port=1")]), &|_| None).unwrap_err().contains("DB_HOST"));
    }

    #[test]
    fn a_page_says_what_is_wrong_in_it() {
        assert!(page_error("database", &given(&[("DB_PORT", "70000")])).unwrap().contains("70000"));
        assert!(page_error("database", &given(&[("DB_PORT", "5432"), ("DB_USERNAME", "alyvix")])).is_none());
        let new = [("NEW_MACHINE", "1"), ("DB_USERNAME", "alyvix"), ("DB_PORT", "5432")];
        assert!(page_error("database", &given(&new)).unwrap().starts_with("Password"));
        assert!(page_error("database", &given(&[("NEW_MACHINE", "1")])).unwrap().starts_with("Role"));
        // A server that has a password keeps it; a role that was emptied is asked again.
        assert!(page_error("database", &given(&[("DB_USERNAME", "alyvix")])).is_none());
        assert!(page_error("database", &given(&[])).unwrap().starts_with("Role"));
        assert!(page_error("database", &given(&[("EXISTING_DATA", "1")])).is_none());
        let authority = [("DB_USERNAME", "alyvix"), ("DB_SSL_ROOT_CERT", r"C:\no\such\root.crt")];
        assert!(page_error("database", &given(&authority)).unwrap().contains("root.crt"));
        assert!(page_error("old", &given(&[("PYTHON_HOME", r"C:\no\such\python")])).unwrap().contains("python.exe"));
        assert!(page_error("old", &given(&[])).is_none());
        assert!(page_error("new", &given(&[("RUNTIME_HOME", r"C:\no\such\runtime")])).is_some());
        assert!(page_error("ports", &given(&[("SERVER_PORT", "0")])).is_some());
        assert!(page_error("ports", &given(&[("SERVER_PORT", "443"), ("ORCHESTRATOR_PORT", "7443")])).is_none());
    }
}
