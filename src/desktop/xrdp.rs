// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Linux desktop sessions of xrdp.
//!
//! xrdp creates one Unix socket per session, `<sockdir>/<uid>/xrdp_display_<n>`. The kernel socket
//! table (`/proc/net/unix`) lists it once as listening and once more for every attached client,
//! so the session is active when one of its rows is connected. The session id is the pid of the
//! `xrdp-sesexec` process that owns the X server of that display. Sesman is not queried: it only
//! returns the sessions of the account that connects to it.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, kill};
use nix::unistd::{Pid, Uid, User};

use super::{OsSession, SessionState};

const SOCKET_TABLE: &str = "/proc/net/unix";
const SESEXEC_NAME: &str = "xrdp-sesexec";
/// `SS_CONNECTED` in the `St` column of the socket table.
const SOCKET_CONNECTED: u32 = 3;
const LOGOFF_WAIT: Duration = Duration::from_secs(5);
const LOGOFF_POLL: Duration = Duration::from_millis(100);

pub fn list_sessions() -> Result<Vec<OsSession>> {
    let table = std::fs::read_to_string(SOCKET_TABLE).with_context(|| format!("read {SOCKET_TABLE}"))?;
    let mut displays: Vec<((u32, u32), bool)> = display_states(&table, belongs_to_its_session).into_iter().collect();
    displays.sort_unstable_by_key(|(key, _)| *key);
    let sesexec = sesexec_by_display();
    Ok(displays
        .into_iter()
        .map(|((uid, display), connected)| OsSession {
            id: sesexec.get(&(uid, display)).copied().unwrap_or(0),
            domain: String::new(),
            username: user_name(uid),
            state: if connected { SessionState::Active } else { SessionState::Disconnected },
        })
        .collect())
}

/// Ask `xrdp-sesexec` to end the session (SIGTERM, the same as a desktop logout) and wait for it
/// to exit, at most a few seconds.
pub fn logoff(session_id: u32) -> Result<()> {
    let pid = i32::try_from(session_id).ok().filter(|pid| *pid > 0).context("unknown xrdp session process")?;
    match process_name(pid) {
        Some(name) if name == SESEXEC_NAME => {}
        Some(_) => bail!("process {pid} is not {SESEXEC_NAME}"),
        None => return Ok(()),
    }
    match kill(Pid::from_raw(pid), Signal::SIGTERM) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
        Err(err) => bail!("cannot signal {SESEXEC_NAME} {pid}: {err}"),
    }
    let deadline = Instant::now() + LOGOFF_WAIT;
    while process_name(pid).as_deref() == Some(SESEXEC_NAME) && Instant::now() < deadline {
        std::thread::sleep(LOGOFF_POLL);
    }
    Ok(())
}

fn user_name(uid: u32) -> String {
    match User::from_uid(Uid::from_raw(uid)) {
        Ok(Some(user)) => user.name,
        _ => format!("uid:{uid}"),
    }
}

fn process_name(pid: i32) -> Option<String> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status_value(&status, "Name").map(str::to_owned)
}

fn status_value<'a>(status: &'a str, key: &str) -> Option<&'a str> {
    status
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(found, _)| *found == key)
        .map(|(_, value)| value.trim())
}

/// Every user can make a socket named like the one of a display, in a folder named after
/// another account, and so show a session of that account that does not exist. Such a socket
/// belongs to who made it: the real one belongs to the account of the session, or to root.
fn belongs_to_its_session(path: &str, uid: u32) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    std::fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.file_type().is_socket() && (metadata.uid() == uid || metadata.uid() == 0))
}

/// `(uid, display) -> connected` from the rows of the socket table whose socket `trusted` takes.
fn display_states(table: &str, trusted: impl Fn(&str, u32) -> bool) -> HashMap<(u32, u32), bool> {
    let mut states = HashMap::new();
    for line in table.lines().skip(1) {
        // Num RefCount Protocol Flags Type St Inode Path
        let columns: Vec<&str> = line.split_whitespace().collect();
        let (Some(state), Some(path)) = (columns.get(5), columns.get(7)) else {
            continue;
        };
        let (Ok(state), Some(identity)) = (u32::from_str_radix(state, 16), display_identity(path)) else {
            continue;
        };
        if !trusted(path, identity.0) {
            continue;
        }
        *states.entry(identity).or_insert(false) |= state == SOCKET_CONNECTED;
    }
    states
}

fn display_identity(path: &str) -> Option<(u32, u32)> {
    let path = Path::new(path);
    let display = path.file_name()?.to_str()?.strip_prefix("xrdp_display_")?.parse().ok()?;
    let uid = path.parent()?.file_name()?.to_str()?.parse().ok()?;
    Some((uid, display))
}

/// `(uid, display) -> pid of xrdp-sesexec`: the parent of the X server started for the display.
fn sesexec_by_display() -> HashMap<(u32, u32), u32> {
    struct Process {
        pid: u32,
        ppid: u32,
        uid: u32,
        name: String,
    }

    let Ok(entries) = std::fs::read_dir("/proc") else {
        return HashMap::new();
    };
    let processes: Vec<Process> = entries
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            Some(Process {
                pid,
                ppid: status_value(&status, "PPid")?.parse().ok()?,
                uid: status_value(&status, "Uid")?.split_whitespace().next()?.parse().ok()?,
                name: status_value(&status, "Name")?.to_owned(),
            })
        })
        .collect();
    let sesexec: Vec<u32> = processes.iter().filter(|p| p.name == SESEXEC_NAME).map(|p| p.pid).collect();

    let mut found = HashMap::new();
    for process in &processes {
        if !sesexec.contains(&process.ppid) || !matches!(process.name.as_str(), "Xorg" | "Xvnc" | "Xtigervnc") {
            continue;
        }
        let Ok(cmdline) = std::fs::read(format!("/proc/{}/cmdline", process.pid)) else {
            continue;
        };
        if let Some(display) = display_from_cmdline(&cmdline) {
            found.entry((process.uid, display)).or_insert(process.ppid);
        }
    }
    found
}

/// The first `:<n>` or `:<n>.<screen>` argument.
fn display_from_cmdline(cmdline: &[u8]) -> Option<u32> {
    cmdline.split(|byte| *byte == 0).find_map(|arg| {
        let rest = std::str::from_utf8(arg).ok()?.strip_prefix(':')?;
        let number = rest.split_once('.').map_or(rest, |(number, screen)| {
            if !screen.is_empty() && screen.bytes().all(|b| b.is_ascii_digit()) { number } else { "" }
        });
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        number.parse().ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connected_row_makes_the_display_active() {
        let table = "Num RefCount Protocol Flags Type St Inode Path\n\
            0000: 00000002 00000000 00010000 0001 01 1 /run/xrdp/sockdir/1002/xrdp_display_11\n\
            0000: 00000003 00000000 00000000 0001 03 2 /run/xrdp/sockdir/1002/xrdp_display_11\n\
            0000: 00000002 00000000 00010000 0001 01 3 /run/xrdp/sockdir/1003/xrdp_display_12\n\
            0000: 00000002 00000000 00010000 0001 01 4 /run/xrdp/sockdir/1003/xrdp_disconnect_display_12\n";
        let states = display_states(table, |_, _| true);
        assert_eq!(states.get(&(1002, 11)), Some(&true));
        assert_eq!(states.get(&(1003, 12)), Some(&false));
        assert_eq!(states.len(), 2);
        // A socket that does not belong to its account shows no session.
        let states = display_states(table, |_, uid| uid != 1002);
        assert_eq!(states.keys().collect::<Vec<_>>(), [&(1003, 12)]);
    }

    #[test]
    fn a_socket_counts_only_for_its_owner_or_root() {
        use std::os::unix::fs::MetadataExt;

        let folder = std::env::temp_dir().join(format!("alyvix-display-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&folder).unwrap();
        let socket = folder.join("xrdp_display_10");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let (path, owner) = (socket.to_str().unwrap(), std::fs::metadata(&socket).unwrap().uid());
        assert!(belongs_to_its_session(path, owner));
        // Root owns nothing here unless the test runs as root.
        assert_eq!(belongs_to_its_session(path, owner + 1), owner == 0);
        // A file with the name of a socket is not one.
        let file = folder.join("xrdp_display_11");
        std::fs::write(&file, "").unwrap();
        assert!(!belongs_to_its_session(file.to_str().unwrap(), owner));
        assert!(!belongs_to_its_session(folder.join("missing").to_str().unwrap(), owner));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn display_argument() {
        assert_eq!(display_from_cmdline(b"/usr/lib/Xorg\0:10\0-auth\0x\0"), Some(10));
        assert_eq!(display_from_cmdline(b"Xvnc\0:11.0\0"), Some(11));
        assert_eq!(display_from_cmdline(b"Xvnc\0:x\0"), None);
    }
}
