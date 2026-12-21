// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The logon task that starts the agent (`alyvix_client.py`) inside each Alyvix desktop session.
//!
//! Windows: a Task Scheduler task `alyvix_client_<domain>_<user>` triggered at the logon of the
//! user, with an interactive token (no password is stored). Linux: an XDG autostart entry in the
//! user's `~/.config/autostart`, which the desktop session starts at a graphical logon.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

use std::path::PathBuf;

#[cfg(target_os = "linux")]
pub use linux::sync;
#[cfg(windows)]
pub use windows::{delete_agent_tasks, delete_task, sync};

/// How the logon task starts the agent. No secret is on the command line.
#[derive(Debug, Clone)]
pub struct ClientLaunch {
    /// Folder holding the Python executable; empty means the one on `PATH`.
    pub python_home: String,
    /// `alyvix_client.py`; its folder is the working directory.
    pub script: PathBuf,
    /// Port of the orchestrator's internal endpoint on 127.0.0.1.
    pub orchestrator_port: u16,
    /// The internal CA certificate: the agent verifies the orchestrator and its callers with it.
    pub ca_certificate: PathBuf,
    /// `off`, `error` or `debug`.
    pub log_level: String,
}

impl ClientLaunch {
    /// The arguments after the script.
    pub fn arguments(&self) -> Vec<String> {
        vec![
            "--orchestrator-port".to_owned(),
            self.orchestrator_port.to_string(),
            "--ca-cert".to_owned(),
            self.ca_certificate.display().to_string(),
            "--log-level".to_owned(),
            self.log_level.clone(),
        ]
    }
}

/// `domain\username`, or `username` when the domain is empty.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Account {
    pub domain: String,
    pub username: String,
}

impl std::fmt::Display for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.domain.is_empty() {
            f.write_str(&self.username)
        } else {
            write!(f, "{}\\{}", self.domain, self.username)
        }
    }
}
