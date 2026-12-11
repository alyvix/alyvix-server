// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Windows services: the Service Control Manager starts the process without arguments.
//!
//! `run` hands the main thread to the SCM dispatcher. The SCM then calls `service_main` on another
//! thread with the name of the service, which says the role: `AlyvixOrchestrator`,
//! `AlyvixWebServer` or `AlyvixRunner` (one executable). The role runs on a tokio runtime
//! until a stop request cancels the token.

use std::ffi::c_void;
use std::process::ExitCode;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::{
    ERROR_CALL_NOT_IMPLEMENTED, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT, ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR,
};
use windows::Win32::System::EventLog::{DeregisterEventSource, EVENTLOG_ERROR_TYPE, RegisterEventSourceW, ReportEventW};
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
    SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, SERVICE_STOPPED,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, w};

use crate::alpha::runner::{self, RunnerSettings};
use crate::config::{LogLevel, Overrides};
use crate::platform::Paths;
use crate::platform::identity::{ORCHESTRATOR_SERVICE_NAME, RUNNER_SERVICE_NAME, WEB_SERVICE_NAME};
use crate::{logging, orchestrator, webserver};

/// For an own-process service the SCM ignores this name: the real one arrives in `service_main`.
const DISPATCH_NAME: PCWSTR = w!("Alyvix");
/// Stopping the orchestrator disconnects and logs off every desktop, which can take a while.
const STOP_WAIT_HINT_MS: u32 = 60_000;
const START_WAIT_HINT_MS: u32 = 10_000;

static STATUS_HANDLE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static CHECK_POINT: AtomicU32 = AtomicU32::new(0);
static STOP: OnceLock<CancellationToken> = OnceLock::new();

pub fn run() -> ExitCode {
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(DISPATCH_NAME.0.cast_mut()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table is terminated by a null entry and outlives the dispatcher, which returns
    // only after the service has stopped. The SCM never writes through `lpServiceName`.
    match unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if err.code() == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT.to_hresult() => {
            eprintln!(
                "Not started by the Service Control Manager. Use --orchestrator, --webserver or --runner to run a \
                 role in this terminal, or --install-service to install the services."
            );
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("The service dispatcher failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn set_status(state: SERVICE_STATUS_CURRENT_STATE, wait_hint: u32, service_exit_code: u32) {
    let handle = STATUS_HANDLE.load(Ordering::SeqCst);
    if handle.is_null() {
        return;
    }
    let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
    let check_point = if pending { CHECK_POINT.fetch_add(1, Ordering::SeqCst) + 1 } else { 0 };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 },
        dwWin32ExitCode: if service_exit_code == 0 { NO_ERROR.0 } else { ERROR_SERVICE_SPECIFIC_ERROR.0 },
        dwServiceSpecificExitCode: service_exit_code,
        dwCheckPoint: check_point,
        dwWaitHint: wait_hint,
    };
    // SAFETY: the handle came from RegisterServiceCtrlHandlerExW and stays valid for the process.
    let _ = unsafe { SetServiceStatus(SERVICE_STATUS_HANDLE(handle), &raw const status) };
}

/// An error in the Event Log of Windows: the last resort when the service cannot run, because
/// the log pipeline may not exist yet, and the place of the messages that an administrator must
/// see whatever the level of the log is. Blocking.
pub fn report_error(source_name: &str, message: &str) {
    let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let source_name = HSTRING::from(source_name);
    // SAFETY: the source handle is deregistered below; the strings outlive the call.
    unsafe {
        let Ok(source) = RegisterEventSourceW(None, &source_name) else {
            return;
        };
        let strings = [PCWSTR(text.as_ptr())];
        let _ = ReportEventW(source, EVENTLOG_ERROR_TYPE, 0, 1, None, 0, Some(&strings), None);
        let _ = DeregisterEventSource(source);
    }
}

/// The name the SCM passes as the first argument.
///
/// # Safety
/// `argv` must hold `argc` valid wide strings, as the SCM guarantees.
unsafe fn service_name(argc: u32, argv: *mut PWSTR) -> String {
    if argc == 0 || argv.is_null() {
        return String::new();
    }
    // SAFETY: guaranteed by the caller.
    unsafe { (*argv).to_string().unwrap_or_default() }
}

unsafe extern "system" fn service_main(argc: u32, argv: *mut PWSTR) {
    // SAFETY: arguments of the SCM.
    let name = unsafe { service_name(argc, argv) };
    let wide_name = HSTRING::from(name.as_str());
    // SAFETY: registers the handler of this own-process service.
    let Ok(handle) = (unsafe { RegisterServiceCtrlHandlerExW(&wide_name, Some(control_handler), None) }) else {
        return;
    };
    STATUS_HANDLE.store(handle.0, Ordering::SeqCst);
    let stop = STOP.get_or_init(CancellationToken::new).clone();
    set_status(SERVICE_START_PENDING, START_WAIT_HINT_MS, 0);

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(err) => {
            report_error(&name, &format!("{name} cannot start the async runtime: {err}"));
            set_status(SERVICE_STOPPED, 0, 1);
            return;
        }
    };
    set_status(SERVICE_RUNNING, 0, 0);
    let result = if name.eq_ignore_ascii_case(ORCHESTRATOR_SERVICE_NAME) {
        runtime.block_on(orchestrator::run(Overrides::default(), None, stop))
    } else if name.eq_ignore_ascii_case(WEB_SERVICE_NAME) {
        runtime.block_on(webserver::run(Overrides::default(), None, stop))
    } else if name.eq_ignore_ascii_case(RUNNER_SERVICE_NAME) {
        runtime.block_on(run_runner(stop))
    } else {
        Err(anyhow::anyhow!(
            "unknown service name {name:?}: install the services again with --install-service"
        ))
    };
    drop(runtime);
    match result {
        Ok(()) => set_status(SERVICE_STOPPED, 0, 0),
        Err(err) => {
            report_error(&name, &format!("{name} stopped: {err:#}"));
            set_status(SERVICE_STOPPED, 0, 1);
        }
    }
}

/// The runner role. Its log goes to files of its own folder, as the logs of the other two
/// services do while they have no database, with the events that it shows in a terminal.
async fn run_runner(stop: CancellationToken) -> anyhow::Result<()> {
    let paths = Paths::resolve()?;
    logging::init(LogLevel::Debug, false, paths.runner_log_dir());
    runner::run(RunnerSettings::load(&paths.runner_settings_file())?, stop).await
}

unsafe extern "system" fn control_handler(control: u32, _event_type: u32, _event_data: *mut c_void, _context: *mut c_void) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            set_status(SERVICE_STOP_PENDING, STOP_WAIT_HINT_MS, 0);
            if let Some(stop) = STOP.get() {
                stop.cancel();
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}
