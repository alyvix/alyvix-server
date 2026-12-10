// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Running a test case headless on this machine or on a runner.

// The compiler says when the server starts runs: this line goes away then.
#![cfg_attr(not(test), expect(dead_code, reason = "nothing starts a run before a run has the identity of its tenant"))]

pub mod endpoint;
// The start of the process of a run is written for Windows and for Linux; on other systems no
// test case runs on the machine of the server or of a runner.
#[cfg(any(windows, target_os = "linux"))]
pub mod local;
pub mod pool;
#[cfg(any(windows, target_os = "linux"))]
pub mod process;
pub mod remote;
pub mod run;
pub mod wire;
