// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Who is on the other side of a loopback TCP connection.
//!
//! The orchestrator never trusts what a caller says about itself: it asks the OS who owns the
//! client socket. Windows: `GetExtendedTcpTable` gives the PID, then the process token gives the
//! account. Linux: `/proc/net/tcp` gives the uid and the socket inode, `/proc/<pid>/fd` the PID.
//! Both need the rights of LocalSystem / root, which the orchestrator has.
//!
//! Every function is blocking.

use std::path::PathBuf;

use anyhow::Result;

use super::identity::AccountId;

/// The process that owns the client end of a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub pid: u32,
    pub account: AccountId,
    /// Executable of the process. On Linux the file the process really runs, even if its path
    /// was replaced afterwards (`/proc/<pid>/exe`).
    pub image: PathBuf,
    /// Process creation time (Windows FILETIME, Linux clock ticks since boot): with the PID it
    /// identifies the process, a recycled PID has another start time.
    pub started: u64,
    /// LocalSystem / Administrators enabled on Windows, uid 0 on Linux.
    pub is_admin: bool,
}

/// The process owning the connection `127.0.0.1:client_port -> 127.0.0.1:server_port`.
pub fn connection_owner(client_port: u16, server_port: u16) -> Result<Peer> {
    imp::connection_owner(client_port, server_port)
}

/// The account owning the socket that listens on `port` (127.0.0.1 or every address), if any.
/// None also when two accounts listen on it: nobody can tell which of them a connection reaches.
pub fn listener_account(port: u16) -> Result<Option<AccountId>> {
    imp::listener_account(port)
}

/// The uids of the sockets that get a connection to `port` of `address`.
#[cfg(unix)]
pub fn listener_uids(address: std::net::Ipv4Addr, port: u16) -> Vec<u32> {
    imp::listener_uids(&imp::rows(), address, port)
}

/// The processes of the sockets that listen on `port` of `address` or of every address.
#[cfg(windows)]
pub fn listeners(address: std::net::Ipv4Addr, port: u16) -> Result<Vec<Peer>> {
    imp::listeners(u32::from_ne_bytes(address.octets()), port)
}

/// The file to hash to check the executable of `peer`.
pub fn executable_to_hash(peer: &Peer) -> PathBuf {
    #[cfg(unix)]
    return PathBuf::from(format!("/proc/{}/exe", peer.pid));
    #[cfg(windows)]
    return peer.image.clone();
}

#[cfg(windows)]
mod imp {
    use std::path::PathBuf;

    use anyhow::{Context, Result, bail};
    use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_CLASS,
        TCP_TABLE_OWNER_PID_CONNECTIONS, TCP_TABLE_OWNER_PID_LISTENER,
    };
    use windows::Win32::Networking::WinSock::AF_INET;
    use windows::Win32::Security::{
        CheckTokenMembership, DuplicateToken, GetTokenInformation, SecurityIdentification, TOKEN_DUPLICATE,
        TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::core::PWSTR;

    use super::Peer;
    use crate::platform::identity::{ADMINISTRATORS_SID, AccountId, OwnedSid, sid_to_string};

    const LOOPBACK: u32 = u32::from_ne_bytes([127, 0, 0, 1]);

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by this module and is closed once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn port(raw: u32) -> u16 {
        u16::from_be((raw & 0xFFFF) as u16)
    }

    fn tcp_rows(class: TCP_TABLE_CLASS) -> Result<Vec<MIB_TCPROW_OWNER_PID>> {
        let mut size = 0u32;
        // The table can grow between the two calls: retry a few times with the new size.
        for _ in 0..4 {
            let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(1)];
            // SAFETY: the buffer has `size` bytes (8-byte aligned); the API writes at most that.
            let status = unsafe {
                GetExtendedTcpTable(Some(buffer.as_mut_ptr().cast()), &raw mut size, false, u32::from(AF_INET.0), class, 0)
            };
            if status == NO_ERROR.0 {
                // SAFETY: on success the buffer starts with a MIB_TCPTABLE_OWNER_PID header
                // followed by `dwNumEntries` rows.
                let rows = unsafe {
                    let table = &*buffer.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>();
                    std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize).to_vec()
                };
                return Ok(rows);
            }
        }
        bail!("GetExtendedTcpTable failed")
    }

    fn token_account(token: HANDLE) -> Result<AccountId> {
        let mut size = 0u32;
        // SAFETY: the first call only asks for the size.
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &raw mut size) };
        let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(1)];
        // SAFETY: the buffer has the size returned above.
        unsafe { GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast()), size, &raw mut size) }
            .context("GetTokenInformation failed")?;
        // SAFETY: the buffer holds a TOKEN_USER whose SID points inside the buffer.
        let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        // SAFETY: valid SID, see above.
        Ok(AccountId(unsafe { sid_to_string(sid)? }))
    }

    fn token_is_admin(token: HANDLE) -> bool {
        let Ok(admins) = OwnedSid::parse(ADMINISTRATORS_SID) else {
            return false;
        };
        let mut duplicate = HANDLE::default();
        // SAFETY: CheckTokenMembership needs an impersonation token: duplicate the primary one.
        if unsafe { DuplicateToken(token, SecurityIdentification, &raw mut duplicate) }.is_err() {
            return false;
        }
        let duplicate = Handle(duplicate);
        let mut member = windows::core::BOOL::default();
        // SAFETY: valid impersonation token and SID.
        unsafe { CheckTokenMembership(Some(duplicate.0), admins.as_psid(), &raw mut member) }.is_ok()
            && member.as_bool()
    }

    fn describe(pid: u32) -> Result<Peer> {
        // SAFETY: plain query; the handle is closed by `Handle`.
        let process = Handle(
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
                .with_context(|| format!("cannot open process {pid}"))?,
        );
        let mut name = vec![0u16; 32_768];
        let mut length = name.len() as u32;
        // SAFETY: the buffer and its length are passed together.
        unsafe { QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, PWSTR(name.as_mut_ptr()), &raw mut length) }
            .with_context(|| format!("cannot read the executable of process {pid}"))?;
        let image = PathBuf::from(String::from_utf16_lossy(&name[..length as usize]));
        let (mut creation, mut exit, mut kernel, mut user) =
            (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        // SAFETY: four writable FILETIME values.
        unsafe { GetProcessTimes(process.0, &raw mut creation, &raw mut exit, &raw mut kernel, &raw mut user) }
            .with_context(|| format!("cannot read the start time of process {pid}"))?;
        let mut token = HANDLE::default();
        // SAFETY: the token is closed by `Handle`.
        unsafe { OpenProcessToken(process.0, TOKEN_QUERY | TOKEN_DUPLICATE, &raw mut token) }
            .with_context(|| format!("cannot open the token of process {pid}"))?;
        let token = Handle(token);
        Ok(Peer {
            pid,
            account: token_account(token.0)?,
            image,
            started: (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime),
            is_admin: token_is_admin(token.0),
        })
    }

    pub fn connection_owner(client_port: u16, server_port: u16) -> Result<Peer> {
        let row = tcp_rows(TCP_TABLE_OWNER_PID_CONNECTIONS)?
            .into_iter()
            .find(|row| {
                row.dwLocalAddr == LOOPBACK
                    && row.dwRemoteAddr == LOOPBACK
                    && port(row.dwLocalPort) == client_port
                    && port(row.dwRemotePort) == server_port
            })
            .with_context(|| format!("no connection from port {client_port} to port {server_port}"))?;
        describe(row.dwOwningPid)
    }

    pub fn listener_account(listen_port: u16) -> Result<Option<AccountId>> {
        let mut owner = None;
        for row in tcp_rows(TCP_TABLE_OWNER_PID_LISTENER)? {
            if port(row.dwLocalPort) != listen_port || (row.dwLocalAddr != LOOPBACK && row.dwLocalAddr != 0) {
                continue;
            }
            let account = describe(row.dwOwningPid)?.account;
            if owner.as_ref().is_some_and(|first| *first != account) {
                return Ok(None);
            }
            owner = Some(account);
        }
        Ok(owner)
    }

    /// `address` as `GetExtendedTcpTable` writes it.
    pub fn listeners(address: u32, listen_port: u16) -> Result<Vec<Peer>> {
        tcp_rows(TCP_TABLE_OWNER_PID_LISTENER)?
            .into_iter()
            .filter(|row| port(row.dwLocalPort) == listen_port && (row.dwLocalAddr == address || row.dwLocalAddr == 0))
            .map(|row| describe(row.dwOwningPid))
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use std::net::{Ipv4Addr, TcpListener};

        #[test]
        fn the_process_that_listens_on_an_address_is_found() {
            let address = Ipv4Addr::new(127, 0, 0, 2);
            let listener = TcpListener::bind((address, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let found = super::super::listeners(address, port).unwrap();
            assert_eq!(found.iter().map(|peer| peer.pid).collect::<Vec<_>>(), [std::process::id()]);
            // Another address of the loopback does not reach it.
            assert!(super::super::listeners(Ipv4Addr::new(127, 0, 0, 3), port).unwrap().is_empty());
        }
    }
}

#[cfg(unix)]
mod imp {

    use anyhow::{Context, Result, bail};

    use super::Peer;
    use crate::platform::identity::AccountId;

    /// `ESTABLISHED` and `LISTEN` in the `st` column.
    const ESTABLISHED: &str = "01";
    const LISTEN: &str = "0A";

    /// One row of `/proc/net/tcp` or `/proc/net/tcp6`.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct Row {
        pub local: (String, u16),
        pub remote: (String, u16),
        pub state: String,
        pub uid: u32,
        pub inode: u64,
    }

    fn address(text: &str) -> Option<(String, u16)> {
        let (host, port) = text.split_once(':')?;
        Some((host.to_ascii_uppercase(), u16::from_str_radix(port, 16).ok()?))
    }

    /// 127.0.0.1 as written by the kernel in the IPv4 and IPv6 (mapped) tables.
    fn is_loopback(host: &str) -> bool {
        host == "0100007F" || host == "0000000000000000FFFF00000100007F"
    }

    /// 0.0.0.0 as written by the kernel in the IPv4 table.
    const ANY_IPV4: &str = "00000000";

    fn is_any(host: &str) -> bool {
        host.bytes().all(|byte| byte == b'0')
    }

    pub(super) fn parse_table(text: &str) -> Vec<Row> {
        text.lines()
            .skip(1)
            .filter_map(|line| {
                // sl local_address rem_address st tx:rx tr:when retrnsmt uid timeout inode ...
                let columns: Vec<&str> = line.split_whitespace().collect();
                Some(Row {
                    local: address(columns.get(1)?)?,
                    remote: address(columns.get(2)?)?,
                    state: (*columns.get(3)?).to_owned(),
                    uid: columns.get(7)?.parse().ok()?,
                    inode: columns.get(9)?.parse().ok()?,
                })
            })
            .collect()
    }

    pub(super) fn rows() -> Vec<Row> {
        ["/proc/net/tcp", "/proc/net/tcp6"]
            .iter()
            .filter_map(|file| std::fs::read_to_string(file).ok())
            .flat_map(|text| parse_table(&text))
            .collect()
    }

    /// The PID holding the socket inode, looking at every `/proc/<pid>/fd`.
    fn pid_of_inode(inode: u64) -> Option<u32> {
        let target = format!("socket:[{inode}]");
        for entry in std::fs::read_dir("/proc").ok()?.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else {
                continue;
            };
            let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
                continue;
            };
            for fd in fds.flatten() {
                if std::fs::read_link(fd.path()).is_ok_and(|link| link.as_os_str() == target.as_str()) {
                    return Some(pid);
                }
            }
        }
        None
    }

    /// Field 22 of `/proc/<pid>/stat`: start time in clock ticks after boot.
    fn start_time(pid: u32) -> Result<u64> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).with_context(|| format!("read /proc/{pid}/stat"))?;
        // The command name (field 2) is in parentheses and may contain spaces.
        let rest = stat.rsplit_once(')').map(|(_, rest)| rest).context("invalid stat file")?;
        rest.split_whitespace()
            .nth(19)
            .and_then(|value| value.parse().ok())
            .context("invalid start time")
    }

    pub fn connection_owner(client_port: u16, server_port: u16) -> Result<Peer> {
        let row = rows()
            .into_iter()
            .find(|row| {
                row.state == ESTABLISHED
                    && row.local.1 == client_port
                    && row.remote.1 == server_port
                    && is_loopback(&row.local.0)
                    && is_loopback(&row.remote.0)
            })
            .with_context(|| format!("no connection from port {client_port} to port {server_port}"))?;
        let Some(pid) = pid_of_inode(row.inode) else {
            // Reading the files of a process of another user needs CAP_SYS_PTRACE. Root has it on
            // a host; a container gets it only when it is started with that capability.
            bail!(
                "no process holds the socket of port {client_port}: the process ended, or the orchestrator \
                 lacks the capability SYS_PTRACE (a container must be started with it)"
            );
        };
        let image = std::fs::read_link(format!("/proc/{pid}/exe")).with_context(|| format!("read /proc/{pid}/exe"))?;
        Ok(Peer {
            pid,
            account: AccountId(row.uid),
            image,
            started: start_time(pid)?,
            is_admin: row.uid == 0,
        })
    }

    pub fn listener_account(listen_port: u16) -> Result<Option<AccountId>> {
        let uids = listener_uids(&rows(), std::net::Ipv4Addr::LOCALHOST, listen_port);
        let first = uids.first().copied();
        Ok(first.filter(|first| uids.iter().all(|uid| uid == first)).map(AccountId))
    }

    /// The uids of the sockets that get a connection to `port` of the IPv4 `address`.
    ///
    /// The kernel gives a connection to a socket of the address itself before one of every
    /// address, and a socket of `::` that stands next to an IPv4 socket of another account
    /// takes IPv6 only. So only the first kind that has a row counts: with all of them, every
    /// user could make a port look shared by opening it on `::`.
    pub(super) fn listener_uids(rows: &[Row], address: std::net::Ipv4Addr, port: u16) -> Vec<u32> {
        // The kernel prints the four bytes of an address as one number of the machine.
        let plain = format!("{:08X}", u32::from_ne_bytes(address.octets()));
        let mapped = format!("0000000000000000FFFF0000{plain}");
        let kinds: [&dyn Fn(&str) -> bool; 3] =
            [&|host| host == plain || host == mapped, &|host| host == ANY_IPV4, &|host| is_any(host)];
        kinds
            .iter()
            .map(|kind| {
                rows.iter()
                    .filter(|row| row.state == LISTEN && row.local.1 == port && kind(&row.local.0))
                    .map(|row| row.uid)
                    .collect::<Vec<u32>>()
            })
            .find(|uids| !uids.is_empty())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod own_process_tests {
    use std::net::{Ipv4Addr, TcpListener, TcpStream};

    use super::*;
    use crate::platform::identity;

    /// A connection of this very process to itself: the owner must be this process, and the
    /// listening socket must belong to this account.
    #[test]
    fn finds_the_owner_of_a_loopback_connection() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let server_port = listener.local_addr().unwrap().port();
        let client = TcpStream::connect((Ipv4Addr::LOCALHOST, server_port)).unwrap();
        let _accepted = listener.accept().unwrap();
        let client_port = client.local_addr().unwrap().port();

        let peer = connection_owner(client_port, server_port).unwrap();
        assert_eq!(peer.pid, std::process::id());
        let own = std::env::current_exe().unwrap();
        assert_eq!(
            peer.image.file_name().map(|name| name.to_ascii_lowercase()),
            own.file_name().map(|name| name.to_ascii_lowercase())
        );
        assert!(peer.started > 0);
        assert_eq!(listener_account(server_port).unwrap(), Some(peer.account.clone()));
        assert!(connection_owner(client_port, server_port.wrapping_add(1)).is_err());

        // The same account under its name, as the row of an agent gives it: this is how the
        // worker knows that an agent listens on the port that was registered for it.
        #[cfg(windows)]
        let named = identity::agent_account(&std::env::var("USERDOMAIN").unwrap(), &std::env::var("USERNAME").unwrap(), true);
        #[cfg(unix)]
        let named = identity::agent_account("", &identity::account_name(&peer.account), true);
        // Root is the account of no agent.
        if cfg!(windows) || !peer.is_admin {
            assert_eq!(named.unwrap(), peer.account);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::net::Ipv4Addr;

    use super::imp::{listener_uids, parse_table};

    #[test]
    fn finds_who_listens_on_a_port_of_an_address() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            0: 00000000:0D3D 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1 1 0\n\
            1: 0200007F:0D3D 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 2 1 0\n\
            2: 0100007F:0D3D 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1002        0 3 1 0\n\
            3: 0200007F:0D3E 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1003        0 4 1 0\n\
            4: 0200007F:C350 0200007F:0D3D 01 00000000:00000000 00:00000000 00000000  1004        0 5 1 0\n\
            5: 0000000000000000FFFF00000200007F:0D3D 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1005        0 6 1 0\n\
            6: 00000000000000000000000000000000:0D3D 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1006        0 7 1 0\n\
            7: 00000000000000000000000000000000:0D40 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1007        0 8 1 0\n";
        let rows = parse_table(table);
        assert_eq!(rows.len(), 8);
        // Another address, another port and a connection are not listeners of 127.0.0.2:3389,
        // and the sockets of every address do not count next to the ones of the address itself.
        assert_eq!(listener_uids(&rows, Ipv4Addr::new(127, 0, 0, 2), 3389), vec![1001, 1005]);
        // Without a socket of the address, the one of every IPv4 address gets the connection;
        // the one of `::` only when it is alone.
        assert_eq!(listener_uids(&rows, Ipv4Addr::new(127, 0, 0, 3), 3389), vec![0]);
        assert_eq!(listener_uids(&rows, Ipv4Addr::new(127, 0, 0, 2), 3392), vec![1007]);
        assert_eq!(listener_uids(&rows, Ipv4Addr::new(127, 0, 0, 2), 3391), Vec::<u32>::new());
    }

    #[test]
    fn reads_the_kernel_table() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            0: 0100007F:1D13 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 31337 1 0\n\
            1: 0100007F:C350 0100007F:1D13 01 00000000:00000000 00:00000000 00000000  1001        0 42424 1 0\n";
        let rows = parse_table(table);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].local, ("0100007F".to_owned(), 7443));
        assert_eq!(rows[0].state, "0A");
        assert_eq!(rows[1].local.1, 50000);
        assert_eq!(rows[1].remote.1, 7443);
        assert_eq!(rows[1].uid, 1001);
        assert_eq!(rows[1].inode, 42424);
    }
}
