// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Headless RDP client that keeps a desktop session connected.
//!
//! The agent runs inside the session and works on the server side, so nobody needs to see the
//! pixels: the client decodes the updates (the protocol requires it) and drops them. One
//! connection is one thread; credentials never leave the process. `--client-rdp --show` uses the
//! same target with a window (`super::viewer`).

use std::time::Duration;

use anyhow::{Context, Result};
use ironrdp::client::config::{ClipboardType, Config, ConfigBuilder, Destination};
use ironrdp::client::output_channel::output_channel;
use ironrdp::client::rdp::{RdpClient, RdpInputSender, RdpOutputEvent};
use ironrdp::pdu::rdp::capability_sets::MajorPlatformType;
use tokio::sync::oneshot;

/// The service connects to the local machine. `127.0.0.2` instead of `127.0.0.1`, as the old
/// Worker did: some RDP stacks refuse a loopback client on `127.0.0.1`.
pub const LOCAL_HOST: &str = "127.0.0.2";
const OUTPUT_CAPACITY: usize = 64;
/// The port of xrdp and of the Remote Desktop Services.
const RDP_PORT: u16 = 3389;
/// How long a graceful disconnect may take before the connection is dropped.
const CLOSE_GRACE: Duration = Duration::from_secs(15);

/// Where and as whom to connect.
#[derive(Clone, PartialEq, Eq)]
pub struct RdpTarget {
    pub host: String,
    pub domain: String,
    pub username: String,
    pub password: String,
    pub width: u16,
    pub height: u16,
    /// Percent; 0 lets the server decide.
    pub scaling_factor: u32,
}

impl std::fmt::Debug for RdpTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RdpTarget")
            .field("host", &self.host)
            .field("domain", &self.domain)
            .field("username", &self.username)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("scaling_factor", &self.scaling_factor)
            .finish_non_exhaustive()
    }
}

impl RdpTarget {
    pub(crate) fn account(&self) -> String {
        if self.domain.is_empty() {
            self.username.clone()
        } else {
            format!("{}\\{}", self.domain, self.username)
        }
    }

    /// Settings shared by the headless client and the viewer.
    pub(crate) fn builder(&self) -> Result<ConfigBuilder> {
        let mut builder = ConfigBuilder::new()
            .with_destination(Destination::new(&self.host).context("invalid RDP host")?)
            .with_username(&self.username)
            .with_password(&self.password)
            .with_desktop_width(self.width)
            .with_desktop_height(self.height)
            .with_color_depth(32)
            .with_autologon(true)
            .with_client_name(crate::platform::hostname().unwrap_or_else(|_| "alyvix".to_owned()))
            // Informational fields of the RDP logon packet: IronRDP requires them, the server only
            // records them.
            .with_client_build(0)
            .with_client_dir(std::env::current_exe().map(|path| path.display().to_string()).unwrap_or_default())
            .with_platform(if cfg!(windows) { MajorPlatformType::WINDOWS } else { MajorPlatformType::UNIX })
            // xrdp compresses the reactivation PDUs that IronRDP only decompresses in the active
            // session; without bulk compression nothing arrives compressed.
            .with_compression(false);
        if !self.domain.is_empty() {
            builder = builder.with_domain(&self.domain);
        }
        if (100..=500).contains(&self.scaling_factor) {
            builder = builder.with_desktop_scale_factor(self.scaling_factor);
        }
        // Security keys of this machine are of no use in the session. WebAuthn redirection also
        // needs `webauthn.dll` exports that Windows Server 2019 does not have.
        Ok(builder.with_webauthn(false))
    }

    /// The service client: no sound, clipboard or device redirection. The viewer pulls in those
    /// IronRDP features, so they are switched off here explicitly.
    fn headless_config(&self) -> Result<Config> {
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut builder = self
            .builder()?
            .with_sound(false)
            .with_clipboard(ClipboardType::Disable)
            .with_rdpdr(false);
        #[cfg(windows)]
        if let Some(layout) = windows_keyboard_layout() {
            // The session gets the keyboard layout of the client, as with the Microsoft client.
            builder = builder.with_keyboard_layout(layout);
        }
        #[cfg(windows)]
        if self.host == LOCAL_HOST {
            // Only Network Level Authentication: the password goes to a server that has proved
            // that it knows it already, never to a program that only listens on the port.
            builder = builder.with_tls(false);
        }
        builder.build().context("invalid RDP configuration")
    }

    /// xrdp gets the password before it proves anything, and every user can listen on its port
    /// while xrdp is stopped. So the local connection starts only when the listener belongs to
    /// root or to the account of xrdp: as long as that one listens, nobody else can take the
    /// port. Another account of the system (the web server, a runner) must not get the password
    /// either.
    #[cfg(unix)]
    pub(crate) fn refuse_foreign_listener(&self) -> Result<()> {
        if self.host != LOCAL_HOST {
            return Ok(());
        }
        let address: std::net::Ipv4Addr = LOCAL_HOST.parse().context("invalid local RDP address")?;
        let listeners = crate::platform::peer::listener_uids(address, RDP_PORT);
        if listeners.is_empty() {
            anyhow::bail!("nothing listens on port {RDP_PORT} of this machine: start xrdp (systemctl start xrdp)");
        }
        // xrdp opens its port as root, or as its own account when it is set to start as that one.
        let xrdp = nix::unistd::User::from_name("xrdp").ok().flatten().map(|user| user.uid.as_raw());
        if let Some(uid) = listeners.iter().find(|uid| **uid != 0 && Some(**uid) != xrdp) {
            anyhow::bail!(
                "the program that listens on port {RDP_PORT} belongs to the user with id {uid}, not to root or to xrdp, \
                 so the password of the account is not sent to it: stop that program and start xrdp"
            );
        }
        Ok(())
    }

    /// Network Level Authentication answers a program that listens on the port with a proof
    /// made from the password (an NTLM response), which can be attacked off line. Next to the
    /// Remote Desktop Services nobody else can listen on the port, but every user can while
    /// they are stopped. So the local connection starts only when every listener is a service
    /// of Windows (the system, the local service or the network service account).
    #[cfg(windows)]
    fn refuse_foreign_listener(&self) -> Result<()> {
        const SERVICE_ACCOUNTS: [&str; 3] = ["S-1-5-18", "S-1-5-19", "S-1-5-20"];

        if self.host != LOCAL_HOST {
            return Ok(());
        }
        let address: std::net::Ipv4Addr = LOCAL_HOST.parse().context("invalid local RDP address")?;
        let listeners = crate::platform::peer::listeners(address, RDP_PORT).with_context(|| {
            format!("the program that listens on port {RDP_PORT} cannot be checked (only an administrator can see it)")
        })?;
        if listeners.is_empty() {
            anyhow::bail!(
                "nothing listens on port {RDP_PORT} of this machine: start the Remote Desktop Services (Start-Service TermService)"
            );
        }
        if let Some(other) = listeners.iter().find(|peer| !SERVICE_ACCOUNTS.contains(&peer.account.0.as_str())) {
            anyhow::bail!(
                "the program that listens on port {RDP_PORT} ({}) runs as {}, not as a service of Windows, so the password \
                 of the account is not sent to it: stop that program and start the Remote Desktop Services",
                other.image.display(),
                crate::platform::identity::account_name(&other.account)
            );
        }
        Ok(())
    }
}

/// The active keyboard layout identifier (KLID) of this process.
#[cfg(windows)]
fn windows_keyboard_layout() -> Option<u32> {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayoutNameW;

    let mut name = [0u16; 9];
    // SAFETY: the buffer has the KL_NAMELENGTH (9) units the function writes.
    unsafe { GetKeyboardLayoutNameW(&mut name) }.ok()?;
    let len = name.iter().position(|unit| *unit == 0).unwrap_or(name.len());
    u32::from_str_radix(&String::from_utf16(&name[..len]).ok()?, 16).ok()
}

/// A running connection, on a thread of its own: the future of `RdpClient::run` cannot be
/// proven `Send`, so it runs on a current-thread runtime instead of the shared one.
/// Dropping it closes the connection at once; [`close`](Self::close) asks the server for a
/// graceful disconnect first.
pub struct RdpConnection {
    input: RdpInputSender,
    /// Completes (with an error) when the thread ends and drops the sender.
    done: Option<oneshot::Receiver<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RdpConnection {
    /// Start connecting in the background.
    pub fn start(target: &RdpTarget) -> Result<Self> {
        let config = target.headless_config()?;
        let account = target.account();
        let target = target.clone();
        let (output, mut events) = output_channel(OUTPUT_CAPACITY);
        let client = RdpClient::new(config, output).with_desktop_updates();
        let input = client.input_sender();
        let (done_sender, done) = oneshot::channel::<()>();
        let thread = std::thread::Builder::new()
            .name(format!("rdp {account}"))
            .spawn(move || {
                let _done = done_sender;
                // Checked here, off the async runtime: reading the listeners of the port blocks.
                if let Err(err) = target.refuse_foreign_listener() {
                    tracing::error!(class_name = "RdpConnection", "No connection for {account}: {err:#}");
                    return;
                }
                let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        tracing::error!(class_name = "RdpConnection", "Cannot start the RDP runtime: {err}");
                        return;
                    }
                };
                runtime.block_on(async {
                    let consume = async {
                        while let Some(event) = events.recv().await {
                            log_event(&account, event);
                        }
                    };
                    tokio::join!(client.run(), consume);
                });
            })
            .context("cannot start the RDP thread")?;
        Ok(Self {
            input,
            done: Some(done),
            thread: Some(thread),
        })
    }

    /// Wait until the connection ends on its own (server or network).
    pub async fn wait(&mut self) {
        if let Some(done) = self.done.as_mut() {
            let _ = done.await;
            self.done = None;
        }
    }

    /// Disconnect gracefully, then force it after a grace period, and wait for the thread.
    pub async fn close(mut self) {
        self.input.request_graceful_close();
        if let Some(mut done) = self.done.take()
            && tokio::time::timeout(CLOSE_GRACE, &mut done).await.is_err()
        {
            self.input.request_close();
            let _ = tokio::time::timeout(CLOSE_GRACE, done).await;
        }
        if let Some(thread) = self.thread.take()
            && thread.is_finished()
        {
            let _ = tokio::task::spawn_blocking(move || thread.join()).await;
        }
    }
}

impl Drop for RdpConnection {
    fn drop(&mut self) {
        // The thread ends by itself once the client sees the request; it is not joined here.
        if self.thread.is_some() {
            self.input.request_close();
        }
    }
}

fn log_event(account: &str, event: RdpOutputEvent) {
    match event {
        RdpOutputEvent::Connected => tracing::debug!("RDP session of {account} connected"),
        RdpOutputEvent::ConnectionFailure(err) => {
            tracing::error!(class_name = "RdpConnection", "RDP connection of {account} failed: {err}");
        }
        RdpOutputEvent::Terminated(Ok(reason)) => {
            tracing::debug!("RDP session of {account} ended: {reason:?}");
        }
        RdpOutputEvent::Terminated(Err(err)) => {
            tracing::error!(class_name = "RdpConnection", "RDP session of {account} ended with an error: {err}");
        }
        // Pixels, pointer and layout updates: nothing to show.
        _ => {}
    }
}
