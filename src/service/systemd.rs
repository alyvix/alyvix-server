// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `sd_notify` for a `Type=notify` unit, without linking libsystemd: one datagram to the socket
//! named by `NOTIFY_SOCKET`. Started from a terminal the variable is missing and nothing is sent.

use std::os::unix::net::UnixDatagram;

pub fn notify(state: &str) {
    let Some(socket_path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    if let Err(err) = send(&socket_path, state) {
        tracing::error!("Unable to notify systemd ({state}): {err}");
    }
}

fn send(socket_path: &std::ffi::OsStr, state: &str) -> std::io::Result<()> {
    let socket = UnixDatagram::unbound()?;
    let bytes = socket_path.as_encoded_bytes();
    // A leading '@' names a socket in the abstract namespace.
    #[cfg(target_os = "linux")]
    if let Some(name) = bytes.strip_prefix(b"@") {
        use std::os::linux::net::SocketAddrExt;
        let address = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
        socket.send_to_addr(state.as_bytes(), &address)?;
        return Ok(());
    }
    let _ = bytes;
    socket.send_to(state.as_bytes(), socket_path)?;
    Ok(())
}
