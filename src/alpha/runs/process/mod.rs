// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The process of a run. It is treated as one that can be taken over: it executes the code of a
//! user and drives a browser on pages nobody controls. So it gets the environment that is given
//! here and nothing of the server's, the three ends of its pipes and no other file of the server,
//! and at the end of the run everything it started is killed with it.
//!
//! Each system has its own way: a job object on Windows (`windows.rs`), a process group on Linux
//! (`linux.rs`). What a run may use is in [`Limits`]; only Windows sets them.

use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::{Pipes, Process};
#[cfg(windows)]
pub use windows::{Pipes, Process};

/// How much of the standard error of a run is kept: it is a log for the people of the server.
const STDERR_KEPT_BYTES: usize = 64 * 1024;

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
    // shortcut: on Linux nothing sets the limits of one run: the processes and the memory of all
    // the runs together are the ones of the container or of the service of the runner. Upgrade
    // with a control group for each run, when a run gets the account of its tenant.
    #[cfg_attr(target_os = "linux", expect(dead_code, reason = "only the job object of Windows sets the limits of one run"))]
    pub limits: Limits,
}

/// How a run left the machine.
#[derive(Debug)]
pub struct Ended {
    /// `None` when the program did not end by itself: it was still running and was killed.
    pub exit_code: Option<u32>,
    /// The end of what the run wrote on its standard error.
    pub stderr: String,
}

/// Adds what was read from the standard error to the part that is kept, which stays small.
fn keep(kept: &mut Vec<u8>, chunk: &[u8]) {
    kept.extend_from_slice(chunk);
    if kept.len() > 2 * STDERR_KEPT_BYTES {
        kept.drain(..kept.len() - STDERR_KEPT_BYTES);
    }
}

/// The end of the standard error of a run, at most [`STDERR_KEPT_BYTES`].
fn tail(mut kept: Vec<u8>) -> Vec<u8> {
    let cut = kept.len().saturating_sub(STDERR_KEPT_BYTES);
    kept.split_off(cut)
}
