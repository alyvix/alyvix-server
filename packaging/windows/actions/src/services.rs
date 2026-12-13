// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Stop and start of the services of Alyvix Server around the replacement of its files.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DISABLED, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE,
};
use windows::Win32::System::Services::{
    CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE, SC_MANAGER_CONNECT,
    SERVICE_CONTROL_STOP, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_STATUS,
    SERVICE_STATUS_CURRENT_STATE, SERVICE_STOP, SERVICE_STOPPED, StartServiceW,
};
use windows::core::{HSTRING, PCWSTR};

/// The names that `--install-service` and `--install-runner-service` of the server give.
pub const WEB_SERVER: &str = "AlyvixWebServer";
pub const ORCHESTRATOR: &str = "AlyvixOrchestrator";
pub const RUNNER: &str = "AlyvixRunner";

/// How long a service may take to stop or to start.
const WAIT: Duration = Duration::from_secs(60);

struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle opened by this module, closed once.
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

/// The service with the right to stop and start it, or `None` when the machine has no service
/// of that name.
fn open(name: &str) -> Result<Option<Handle>, String> {
    open_with(name, SERVICE_STOP | SERVICE_START | SERVICE_QUERY_STATUS)
}

fn open_with(name: &str, rights: u32) -> Result<Option<Handle>, String> {
    // SAFETY: plain call; the handle is closed by `Handle`.
    let manager = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        .map(Handle)
        .map_err(|error| format!("the list of the services of Windows could not be opened: {error}"))?;
    // SAFETY: valid handle of the manager; the name lives for the call.
    match unsafe { OpenServiceW(manager.0, &HSTRING::from(name), rights) } {
        Ok(service) => Ok(Some(Handle(service))),
        Err(error) if error.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => Ok(None),
        Err(error) => Err(format!("the service {name} could not be opened: {error}")),
    }
}

fn state(service: &Handle, name: &str) -> Result<SERVICE_STATUS_CURRENT_STATE, String> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: valid handle; the structure lives for the call.
    unsafe { QueryServiceStatus(service.0, &raw mut status) }
        .map_err(|error| format!("the state of the service {name} could not be read: {error}"))?;
    Ok(status.dwCurrentState)
}

/// Whether the machine has the service, and whether it is not stopped. Asked without the
/// rights of an administrator; a service that cannot be asked counts as not there.
pub fn installed_and_running(name: &str) -> (bool, bool) {
    match open_with(name, SERVICE_QUERY_STATUS) {
        Ok(Some(service)) => (true, state(&service, name).is_ok_and(|state| state != SERVICE_STOPPED)),
        _ => (false, false),
    }
}

/// Stops the service and waits until its program has let go of its files. A machine without
/// the service is fine.
pub fn stop(name: &str) -> Result<(), String> {
    let Some(service) = open(name)? else {
        return Ok(());
    };
    let mut status = SERVICE_STATUS::default();
    // SAFETY: valid handle; the structure lives for the call.
    match unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &raw mut status) } {
        Ok(()) => {}
        Err(error) if error.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => return Ok(()),
        Err(error) => return Err(format!("the service {name} could not be stopped: {error}")),
    }
    let deadline = Instant::now() + WAIT;
    while state(&service, name)? != SERVICE_STOPPED {
        if Instant::now() >= deadline {
            return Err(format!(
                "the service {name} did not stop within {} seconds. Stop it in the Services window of Windows, then run \
                 the installer again.",
                WAIT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

/// Starts the service and waits until it runs. `Ok(false)`: the machine has no such service, or
/// an administrator disabled it, and it is left as it is.
pub fn start(name: &str) -> Result<bool, String> {
    let Some(service) = open(name)? else {
        return Ok(false);
    };
    // SAFETY: valid handle; the service gets no arguments.
    match unsafe { StartServiceW(service.0, None) } {
        Ok(()) => {}
        Err(error) if error.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => return Ok(true),
        Err(error) if error.code() == ERROR_SERVICE_DISABLED.to_hresult() => return Ok(false),
        Err(error) => return Err(format!("the service {name} could not be started: {error}")),
    }
    let deadline = Instant::now() + WAIT;
    loop {
        match state(&service, name)? {
            SERVICE_RUNNING => return Ok(true),
            SERVICE_STOPPED => return Err(format!("the service {name} stopped right after its start")),
            _ if Instant::now() >= deadline => {
                return Err(format!("the service {name} was not running after {} seconds", WAIT.as_secs()));
            }
            _ => std::thread::sleep(Duration::from_millis(250)),
        }
    }
}
