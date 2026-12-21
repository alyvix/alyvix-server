// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Windows Task Scheduler through COM.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ILogonTrigger, ITaskFolder, ITaskService, TASK_ACTION_EXEC, TASK_CREATE_OR_UPDATE,
    TASK_ENUM_HIDDEN, TASK_LOGON_INTERACTIVE_TOKEN, TASK_RUNLEVEL_LUA, TASK_TRIGGER_LOGON, TaskScheduler,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, HRESULT, Interface};

use super::{Account, ClientLaunch};

const TASK_PREFIX: &str = "alyvix_client_";

/// The same name the old service used, so its tasks are recognised.
fn task_name(account: &Account) -> String {
    format!("{TASK_PREFIX}{}_{}", account.domain, account.username).to_lowercase()
}

/// Initialises COM on the calling thread for as long as it lives.
struct ComApartment {
    initialized: bool,
}

impl ComApartment {
    fn enter() -> Result<Self> {
        // SAFETY: balanced by CoUninitialize in Drop when it succeeds.
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if result == RPC_E_CHANGED_MODE {
            // The thread already has COM in another mode: use it as it is.
            return Ok(Self { initialized: false });
        }
        result.ok().context("COM initialisation failed")?;
        Ok(Self { initialized: true })
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: matches the successful CoInitializeEx of `enter`.
            unsafe { CoUninitialize() };
        }
    }
}

/// Keep exactly one logon task per account: create the missing ones (all of them when
/// `update_existing`), delete the Alyvix tasks of other accounts. Returns the accounts whose task
/// was deleted.
pub fn sync(accounts: &[Account], launch: &ClientLaunch, update_existing: bool) -> Result<Vec<Account>> {
    let _com = ComApartment::enter()?;
    // The COM objects below are released before `_com` drops (declaration order).
    let (service, root) = connect()?;

    let wanted: HashMap<String, &Account> = accounts.iter().map(|account| (task_name(account), account)).collect();
    let mut existing = HashSet::new();
    let mut removed = Vec::new();
    let mut stale = Vec::new();
    for (name, user) in agent_tasks(&root)? {
        match wanted.get(&name) {
            // Every user can make a task of its own with this name before the orchestrator
            // does: only the task of the account itself is left as it is.
            Some(account) if user.eq_ignore_ascii_case(&account.to_string()) => {
                existing.insert(name);
            }
            Some(_) => {}
            None => stale.push((name, user)),
        }
    }
    for (name, user) in stale {
        match unsafe { root.DeleteTask(&BSTR::from(name.as_str()), 0) } {
            Ok(()) => {
                let (domain, username) = user.split_once('\\').unwrap_or(("", user.as_str()));
                if !username.is_empty() {
                    removed.push(Account { domain: domain.to_owned(), username: username.to_owned() });
                }
            }
            Err(err) if err.code() == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0) => {}
            Err(err) => tracing::error!("Unable to delete the task {name}: {err}"),
        }
    }

    for account in accounts {
        let name = task_name(account);
        // One account that cannot be registered (unknown user, ...) must not block the others.
        if (update_existing || !existing.contains(&name))
            && let Err(err) = register(&service, &root, &name, account, launch)
        {
            tracing::error!(class_name = "LogonTask", "Unable to register the logon task of {account}: {err:#}");
        }
    }
    Ok(removed)
}

/// The logon tasks of the agents in the root folder, with the account each one runs as.
fn agent_tasks(root: &ITaskFolder) -> Result<Vec<(String, String)>> {
    let mut found = Vec::new();
    // SAFETY: plain COM calls on live interfaces.
    let tasks = unsafe { root.GetTasks(TASK_ENUM_HIDDEN.0) }?;
    let count = unsafe { tasks.Count() }?;
    for index in 1..=count {
        let task = unsafe { tasks.get_Item(&VARIANT::from(index)) }?;
        let name = unsafe { task.Name() }?.to_string();
        if name.starts_with(TASK_PREFIX) {
            let mut user = BSTR::new();
            let _ = unsafe { task.Definition().and_then(|d| d.Principal()).and_then(|p| p.UserId(&mut user)) };
            found.push((name, user.to_string()));
        }
    }
    Ok(found)
}

/// Delete the logon task of every agent: the services that kept them are gone. Returns the
/// names of the tasks that were deleted.
pub fn delete_agent_tasks() -> Result<Vec<String>> {
    let _com = ComApartment::enter()?;
    let (_service, root) = connect()?;
    let mut deleted = Vec::new();
    for (name, _) in agent_tasks(&root)? {
        // SAFETY: plain COM call on a live interface; the BSTR outlives the call.
        match unsafe { root.DeleteTask(&BSTR::from(name.as_str()), 0) } {
            Ok(()) => deleted.push(name),
            Err(err) if err.code() == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0) => {}
            Err(err) => return Err(err).with_context(|| format!("delete the scheduled task {name}")),
        }
    }
    Ok(deleted)
}

/// Task Scheduler and its root folder. COM must be initialised on this thread.
fn connect() -> Result<(ITaskService, ITaskFolder)> {
    // SAFETY: COM is initialised on this thread (see the callers).
    let service: ITaskService = unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }
        .context("cannot create the Task Scheduler object")?;
    let empty = VARIANT::default();
    // SAFETY: plain COM calls on live interfaces.
    unsafe { service.Connect(&empty, &empty, &empty, &empty) }.context("cannot connect to Task Scheduler")?;
    let root: ITaskFolder = unsafe { service.GetFolder(&BSTR::from(r"\")) }?;
    Ok((service, root))
}

/// Delete the task `name` of the root folder of Task Scheduler. Returns whether it was there.
pub fn delete_task(name: &str) -> Result<bool> {
    let _com = ComApartment::enter()?;
    let (_service, root) = connect()?;
    // SAFETY: plain COM call on a live interface; the BSTR outlives the call.
    match unsafe { root.DeleteTask(&BSTR::from(name), 0) } {
        Ok(()) => Ok(true),
        Err(err) if err.code() == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0) => Ok(false),
        Err(err) => Err(err).with_context(|| format!("delete the scheduled task {name}")),
    }
}

fn register(service: &ITaskService, root: &ITaskFolder, name: &str, account: &Account, launch: &ClientLaunch) -> Result<()> {
    let user = BSTR::from(account.to_string());
    let python = if launch.python_home.is_empty() {
        "python.exe".to_owned()
    } else {
        format!(r"{}\python.exe", launch.python_home.trim_end_matches('\\'))
    };
    // `start /min` keeps the console of the agent minimised, as the old service did.
    let extra: Vec<String> = launch.arguments().iter().map(|argument| format!("\"{argument}\"")).collect();
    let arguments = format!(r#"/c start "" /min "{python}" "{}" {}"#, launch.script.display(), extra.join(" "));
    let working_directory = launch.script.parent().map(|dir| dir.display().to_string()).unwrap_or_default();

    // SAFETY: plain COM calls on live interfaces; every BSTR outlives its call.
    unsafe {
        let definition = service.NewTask(0)?;
        definition.RegistrationInfo()?.SetDescription(&BSTR::from("Alyvix Client"))?;

        let settings = definition.Settings()?;
        settings.SetEnabled(true.into())?;
        settings.SetDisallowStartIfOnBatteries(false.into())?;
        settings.SetStopIfGoingOnBatteries(false.into())?;
        settings.SetAllowHardTerminate(false.into())?;
        // No time limit.
        settings.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;

        let principal = definition.Principal()?;
        principal.SetUserId(&user)?;
        principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
        principal.SetRunLevel(TASK_RUNLEVEL_LUA)?;

        let trigger: ILogonTrigger = definition.Triggers()?.Create(TASK_TRIGGER_LOGON)?.cast()?;
        trigger.SetUserId(&user)?;
        trigger.SetEnabled(true.into())?;

        let action: IExecAction = definition.Actions()?.Create(TASK_ACTION_EXEC)?.cast()?;
        action.SetPath(&BSTR::from("cmd.exe"))?;
        action.SetArguments(&BSTR::from(arguments))?;
        action.SetWorkingDirectory(&BSTR::from(working_directory))?;

        root.RegisterTaskDefinition(
            &BSTR::from(name),
            &definition,
            TASK_CREATE_OR_UPDATE.0,
            &VARIANT::from(user),
            &VARIANT::default(),
            TASK_LOGON_INTERACTIVE_TOKEN,
            &VARIANT::default(),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_name_matches_the_old_service() {
        let account = Account { domain: "HOST".to_owned(), username: "Bot_1".to_owned() };
        assert_eq!(task_name(&account), "alyvix_client_host_bot_1");
    }
}
