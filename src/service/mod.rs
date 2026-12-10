// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Hosting under the operating system service manager: the Windows Service Control Manager or
//! systemd.

#[cfg(unix)]
pub mod systemd;
#[cfg(windows)]
pub mod windows;
