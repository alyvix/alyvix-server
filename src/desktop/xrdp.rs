// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Linux desktop sessions of xrdp.
//!
//! xrdp creates one Unix socket per session, `<sockdir>/<uid>/xrdp_display_<n>`. The kernel has
//! it once as listening and once more for every attached client, so the session is active when
//! one of its sockets is connected. The kernel is asked over netlink (`sock_diag`): an answer
//! carries the name of a socket with its length, and the file that the socket is bound to. The
//! text table `/proc/net/unix` prints a name as it is, line breaks included, so a socket with a
//! chosen name could add the row of another socket there. The session id is the pid of the
//! `xrdp-sesexec` process that owns the X server of that display. Sesman is not queried: it only
//! returns the sessions of the account that connects to it.

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, kill};
use nix::sys::socket::sockopt::ReceiveTimeout;
use nix::sys::socket::{AddressFamily, MsgFlags, SockFlag, SockProtocol, SockType, recv, send, setsockopt, socket};
use nix::sys::stat::{major, minor};
use nix::sys::time::TimeVal;
use nix::unistd::{Pid, Uid, User};

use super::{OsSession, SessionState};

const SESEXEC_NAME: &str = "xrdp-sesexec";
const LOGOFF_WAIT: Duration = Duration::from_secs(5);
const LOGOFF_POLL: Duration = Duration::from_millis(100);

/// `SOCK_DIAG_BY_FAMILY`: the request for the sockets of one family, and each of its answers.
const SOCK_DIAG_BY_FAMILY: u16 = 20;
/// `NLM_F_REQUEST | NLM_F_DUMP`: every socket, not one.
const REQUEST_ALL: u16 = 0x0301;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const AF_UNIX: u8 = 1;
/// `UDIAG_SHOW_NAME | UDIAG_SHOW_VFS`: the name of each socket and the file it is bound to.
const SHOW_NAME_AND_FILE: u32 = 0x3;
/// `UNIX_DIAG_NAME` and `UNIX_DIAG_VFS`, the attributes of an answer.
const ATTRIBUTE_NAME: u16 = 0;
const ATTRIBUTE_FILE: u16 = 1;
/// `TCP_ESTABLISHED`, the state of a connected socket in an answer.
const ESTABLISHED: u8 = 1;
/// The sizes of `struct nlmsghdr`, `struct unix_diag_req` and `struct unix_diag_msg`.
const HEADER: usize = 16;
const DIAG_REQUEST: usize = 24;
const DIAG_MESSAGE: usize = 16;
/// The kernel answers at once; the wait only keeps a fault from holding the caller.
const ANSWER_WAIT_SECONDS: i32 = 5;
const ANSWER_BUFFER: usize = 32 * 1024;

/// A Unix socket that is bound to a path, as the kernel reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BoundSocket {
    path: String,
    connected: bool,
    /// The file it is bound to: the device and the inode, numbered as `kernel_file` does.
    file: (u32, u32),
}

pub fn list_sessions() -> Result<Vec<OsSession>> {
    let mut displays: Vec<((u32, u32), bool)> =
        display_states(&bound_sockets()?, belongs_to_its_session).into_iter().collect();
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

/// Every Unix socket of the machine that is bound to a path, asked to the kernel over netlink.
fn bound_sockets() -> Result<Vec<BoundSocket>> {
    let netlink = socket(AddressFamily::Netlink, SockType::Raw, SockFlag::SOCK_CLOEXEC, SockProtocol::NetlinkSockDiag)
        .context("open a netlink socket to list the Unix sockets")?;
    setsockopt(&netlink, ReceiveTimeout, &TimeVal::new(ANSWER_WAIT_SECONDS.into(), 0))
        .context("set the wait for the list of the Unix sockets")?;
    // `struct nlmsghdr`, then `struct unix_diag_req`.
    let mut request = Vec::with_capacity(HEADER + DIAG_REQUEST);
    request.extend_from_slice(&((HEADER + DIAG_REQUEST) as u32).to_ne_bytes()); // nlmsg_len
    request.extend_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes()); // nlmsg_type
    request.extend_from_slice(&REQUEST_ALL.to_ne_bytes()); // nlmsg_flags
    request.extend_from_slice(&[0; 8]); // nlmsg_seq, nlmsg_pid
    request.extend_from_slice(&[AF_UNIX, 0, 0, 0]); // sdiag_family, sdiag_protocol, pad
    request.extend_from_slice(&u32::MAX.to_ne_bytes()); // udiag_states: every state
    request.extend_from_slice(&[0; 4]); // udiag_ino
    request.extend_from_slice(&SHOW_NAME_AND_FILE.to_ne_bytes()); // udiag_show
    request.extend_from_slice(&[0; 8]); // udiag_cookie
    send(netlink.as_raw_fd(), &request, MsgFlags::empty()).context("ask the kernel for its Unix sockets")?;

    let mut sockets = Vec::new();
    let mut buffer = vec![0u8; ANSWER_BUFFER];
    loop {
        let length = recv(netlink.as_raw_fd(), &mut buffer, MsgFlags::empty())
            .context("read the Unix sockets from the kernel")?;
        if length == 0 {
            bail!("the kernel ended its list of Unix sockets early");
        }
        // One read holds several messages: `struct nlmsghdr`, then what its type says.
        let mut rest = &buffer[..length];
        while let (Some(size), Some(kind)) = (u32_at(rest, 0), u16_at(rest, 4)) {
            let size = size as usize;
            let Some(message) = rest.get(HEADER..size) else {
                bail!("the kernel sent a list of Unix sockets that cannot be read");
            };
            match kind {
                NLMSG_DONE => return Ok(sockets),
                // The module `unix_diag` of the kernel answers this request; without it, error 2.
                NLMSG_ERROR => bail!(
                    "the kernel refused to list its Unix sockets (error {}); the desktops need its module unix_diag",
                    u32_at(message, 0).map_or(0, u32::wrapping_neg)
                ),
                SOCK_DIAG_BY_FAMILY => sockets.extend(bound_socket(message)),
                _ => {}
            }
            rest = rest.get(size.next_multiple_of(4)..).unwrap_or_default();
        }
    }
}

/// The socket of one answer (`struct unix_diag_msg`, then its attributes), when it is bound to
/// a path. A socket with an abstract name, or with none, is no socket of a display.
fn bound_socket(message: &[u8]) -> Option<BoundSocket> {
    let connected = *message.get(2)? == ESTABLISHED; // udiag_state
    let (mut path, mut file) = (None, None);
    let mut rest = message.get(DIAG_MESSAGE..)?;
    // `struct rtattr`: the length with these four bytes, the type, then the value.
    while let (Some(size), Some(kind)) = (u16_at(rest, 0), u16_at(rest, 2)) {
        let size = usize::from(size);
        let value = rest.get(4..size)?;
        match kind {
            // The name of a path ends with a zero byte; an abstract name starts with one.
            ATTRIBUTE_NAME => path = std::str::from_utf8(value.strip_suffix(&[0]).unwrap_or(value)).ok(),
            // `struct unix_diag_vfs`: the inode, then the device.
            ATTRIBUTE_FILE => file = Some((u32_at(value, 4)?, u32_at(value, 0)?)),
            _ => {}
        }
        rest = rest.get(size.next_multiple_of(4)..).unwrap_or_default();
    }
    let path = path.filter(|path| path.starts_with('/'))?.to_owned();
    Some(BoundSocket { path, connected, file: file? })
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// The device and the inode of a file, numbered as the kernel does in its answers about
/// sockets: the device as `major << 20 | minor`, and both cut to 32 bits.
fn kernel_file(metadata: &std::fs::Metadata) -> (u32, u32) {
    use std::os::unix::fs::MetadataExt;

    let device = metadata.dev();
    (((major(device) << 20) | minor(device)) as u32, metadata.ino() as u32)
}

/// Every user can make a socket named like the one of a display, in a folder named after
/// another account, and so show a session of that account that does not exist. Such a socket
/// belongs to who made it: the real one belongs to the account of the session, or to root.
/// The file must also be the one that the socket is bound to: with a link in its path, the name
/// of a socket of one account could lead to the file of the display of another.
fn belongs_to_its_session(socket: &BoundSocket, uid: u32) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    std::fs::symlink_metadata(&socket.path).is_ok_and(|metadata| {
        metadata.file_type().is_socket()
            && (metadata.uid() == uid || metadata.uid() == 0)
            && kernel_file(&metadata) == socket.file
    })
}

/// `(uid, display) -> connected` from the sockets that `trusted` takes.
fn display_states(
    sockets: &[BoundSocket],
    trusted: impl Fn(&BoundSocket, u32) -> bool,
) -> HashMap<(u32, u32), bool> {
    let mut states = HashMap::new();
    for socket in sockets {
        let Some(identity) = display_identity(&socket.path) else {
            continue;
        };
        if !trusted(socket, identity.0) {
            continue;
        }
        *states.entry(identity).or_insert(false) |= socket.connected;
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

    fn bound(path: &str, connected: bool) -> BoundSocket {
        BoundSocket { path: path.to_owned(), connected, file: (0, 0) }
    }

    #[test]
    fn a_connected_socket_makes_the_display_active() {
        let sockets = [
            bound("/run/xrdp/sockdir/1002/xrdp_display_11", false),
            bound("/run/xrdp/sockdir/1002/xrdp_display_11", true),
            bound("/run/xrdp/sockdir/1003/xrdp_display_12", false),
            bound("/run/xrdp/sockdir/1003/xrdp_disconnect_display_12", false),
        ];
        let states = display_states(&sockets, |_, _| true);
        assert_eq!(states.get(&(1002, 11)), Some(&true));
        assert_eq!(states.get(&(1003, 12)), Some(&false));
        assert_eq!(states.len(), 2);
        // A socket that does not belong to its account shows no session.
        let states = display_states(&sockets, |_, uid| uid != 1002);
        assert_eq!(states.keys().collect::<Vec<_>>(), [&(1003, 12)]);
    }

    #[test]
    fn an_answer_of_the_kernel_gives_the_path_the_state_and_the_file() {
        // `struct unix_diag_msg`, the name with its zero byte (padded), then the inode and the device.
        let mut message = vec![1, 1, ESTABLISHED, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        message.extend_from_slice(&[4 + 5, 0, 0, 0]);
        message.extend_from_slice(b"/a/b\0\0\0\0");
        message.extend_from_slice(&[4 + 8, 0, 1, 0]);
        message.extend_from_slice(&7u32.to_ne_bytes());
        message.extend_from_slice(&0x0080_0001u32.to_ne_bytes());
        let socket = BoundSocket { path: "/a/b".to_owned(), connected: true, file: (0x0080_0001, 7) };
        assert_eq!(bound_socket(&message), Some(socket));
        // An abstract name, which starts with a zero byte, is no path.
        message[20] = 0;
        assert_eq!(bound_socket(&message), None);
        // A socket without a name, and an answer that is cut.
        assert_eq!(bound_socket(&message[..DIAG_MESSAGE]), None);
        assert_eq!(bound_socket(&message[..22]), None);
    }

    #[test]
    fn the_kernel_tells_a_connected_display_and_a_forged_name_changes_nothing() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};

        let uid = nix::unistd::getuid().as_raw();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let folder = std::env::temp_dir().join(format!("alyvix-{}", &id[..8]));
        let home = folder.join(uid.to_string());
        std::fs::create_dir_all(&home).unwrap();
        let path = home.join("xrdp_display_10");
        let listener = UnixListener::bind(&path).unwrap();
        let state = || display_states(&bound_sockets().unwrap(), belongs_to_its_session).get(&(uid, 10)).copied();
        assert_eq!(state(), Some(false));

        // The socket counts only for its owner or for root, and a file with its name is not one.
        let found = bound_sockets().unwrap().into_iter().find(|socket| Path::new(&socket.path) == path).unwrap();
        assert!(belongs_to_its_session(&found, uid));
        assert_eq!(belongs_to_its_session(&found, uid + 1), uid == 0);
        let file = home.join("xrdp_display_11");
        std::fs::write(&file, "").unwrap();
        let named = |path: &Path| BoundSocket { path: path.to_str().unwrap().to_owned(), ..found.clone() };
        assert!(!belongs_to_its_session(&named(&file), uid));
        assert!(!belongs_to_its_session(&named(&home.join("missing")), uid));

        // A name that is a connected row of the display in the text table of the kernel.
        let forged = format!("x\n0: 3 0 0 1 03 2 {}", path.display());
        let _forged = UnixListener::bind_addr(&SocketAddr::from_abstract_name(forged).unwrap()).unwrap();
        assert_eq!(state(), Some(false));

        // A connected socket of another folder, whose name then leads to the file of the display
        // through a link: it is bound to another file.
        let other = folder.join("other").join(uid.to_string());
        std::fs::create_dir_all(&other).unwrap();
        let decoy = UnixListener::bind(other.join("xrdp_display_10")).unwrap();
        let _decoy_client = UnixStream::connect(other.join("xrdp_display_10")).unwrap();
        let _decoy_served = decoy.accept().unwrap();
        std::fs::rename(&other, folder.join("moved")).unwrap();
        std::os::unix::fs::symlink(&home, &other).unwrap();
        assert_eq!(state(), Some(false));

        let _client = UnixStream::connect(&path).unwrap();
        let _served = listener.accept().unwrap();
        assert_eq!(state(), Some(true));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn display_argument() {
        assert_eq!(display_from_cmdline(b"/usr/lib/Xorg\0:10\0-auth\0x\0"), Some(10));
        assert_eq!(display_from_cmdline(b"Xvnc\0:11.0\0"), Some(11));
        assert_eq!(display_from_cmdline(b"Xvnc\0:x\0"), None);
    }
}
