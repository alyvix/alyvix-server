// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `--client-rdp --show`: the RDP session in a window, to watch with your own eyes what happens
//! in the desktop of an Alyvix session.
//!
//! The connection settings are those of the service client (`super::rdp::RdpTarget`); the window
//! is `ironrdp-viewer`, with the keyboard handling of the rdp_viewer examples: real scancodes
//! (AltGr, right-hand keys) and, with the keyboard hook, the system combinations go to the server.
//!
//! winit wants the event loop on the main thread, so `run` is called outside the tokio runtime of
//! the service. The RDP client runs on a second thread with its own runtime.

#[cfg(windows)]
#[path = "keyboard_windows/mod.rs"]
mod keyboard;
#[cfg(target_os = "linux")]
#[path = "keyboard_linux.rs"]
mod keyboard;

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ironrdp::client::config::Config;
use ironrdp::client::output_channel::output_channel;
use ironrdp::client::rdp::{RdpClient, RdpInputSender, RdpOutputEvent};
use ironrdp_viewer::app::App;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::WindowId;

pub(crate) use keyboard::KeyboardHookMode;

use super::rdp::RdpTarget;

const OUTPUT_CAPACITY: usize = 64;
/// How long a graceful shutdown may take before the window closes anyway.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);

fn config(target: &RdpTarget) -> Result<Config> {
    let mut builder = target.builder()?;
    // As the service client does: on this machine the password goes only to a server that has
    // proved that it knows it already, never to a program that only listens on the port.
    #[cfg(windows)]
    if target.host == super::rdp::LOCAL_HOST {
        builder = builder.with_tls(false);
    }
    // The server picks the session layout from these fields, as with the Microsoft client.
    #[cfg(windows)]
    if let Some(info) = keyboard::keyboard_info() {
        builder = builder
            .with_keyboard_layout(info.layout)
            .with_keyboard_type(ironrdp::pdu::gcc::KeyboardType::from(info.kind))
            .with_keyboard_subtype(info.subtype)
            .with_keyboard_functional_keys_count(info.function_keys);
    }
    #[cfg(target_os = "linux")]
    if let Some(layout) = keyboard::local_layout() {
        builder = builder.with_keyboard_layout(layout);
    }
    builder.build().context("invalid RDP configuration")
}

/// Open the window and stay until it is closed, the session ends, Ctrl+C, or `duration`.
pub fn run(target: &RdpTarget, keyboard_hook: KeyboardHookMode, duration: Option<Duration>) -> Result<()> {
    // Linux: xrdp gets the password before it proves anything, so the listener is checked as the
    // service client checks it.
    #[cfg(unix)]
    target.refuse_foreign_listener()?;
    let config = config(target)?;
    let size = PhysicalSize::new(u32::from(target.width), u32::from(target.height));

    let event_loop = EventLoop::<RdpOutputEvent>::with_user_event()
        .build()
        .context("cannot create the window event loop")?;
    let proxy = event_loop.create_proxy();
    let (output, mut events) = output_channel(OUTPUT_CAPACITY);
    let client = RdpClient::new(config, output);
    let input = client.input_sender();

    #[cfg(windows)]
    let keyboard = keyboard::Keyboard::new(input.clone(), keyboard_hook);
    #[cfg(target_os = "linux")]
    let keyboard = {
        use winit::raw_window_handle::HasDisplayHandle as _;
        let display = event_loop.display_handle().ok().map(|handle| handle.as_raw());
        keyboard::Keyboard::new(input.clone(), keyboard_hook, display)
    };

    let mut app = SessionApp {
        inner: App::new(&event_loop, &input, size).context("cannot create the window")?,
        keyboard,
        requested_size: size,
        pending_resize: None,
        input: input.clone(),
        stop_at: duration.and_then(|duration| Instant::now().checked_add(duration)),
        force_exit_at: None,
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("cannot start the RDP runtime")?;
    let forwarder = runtime.spawn(async move {
        while let Some(event) = events.recv().await {
            if proxy.send_event(event).is_err() {
                break;
            }
        }
    });
    runtime.spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            input.request_graceful_close();
        }
    });
    let (done, finished) = std::sync::mpsc::channel::<()>();
    std::thread::Builder::new()
        .name(format!("rdp {}", target.account()))
        .spawn(move || {
            runtime.block_on(client.run());
            let _ = runtime.block_on(forwarder);
            drop(done);
        })
        .context("cannot start the RDP thread")?;

    let result = event_loop.run_app(&mut app);
    // The window takes no more events: the keyboard goes back to the local desktop now, not
    // when the client has finished.
    app.keyboard.focus_lost();
    // Let the client finish its cleanup before the process exits (and memory tools report). A
    // client that does not finish must not keep the process: the wait ends when the thread
    // drops its end of the channel, or after the grace time.
    app.input.request_close();
    let _ = finished.recv_timeout(SHUTDOWN_GRACE);
    result.context("the window event loop failed")
}

/// The IronRDP window with the keyboard of the examples and fixed resize requests.
struct SessionApp {
    inner: App,
    keyboard: keyboard::Keyboard,
    input: RdpInputSender,
    /// Desktop size last asked of the server: at connection time, then by the viewer.
    requested_size: PhysicalSize<u32>,
    /// Last `Resized` of the current batch of window events, not yet given to the viewer.
    pending_resize: Option<(WindowId, PhysicalSize<u32>)>,
    stop_at: Option<Instant>,
    force_exit_at: Option<Instant>,
}

impl SessionApp {
    /// The viewer asks the server for a new desktop size on every `Resized`, even when the size
    /// did not change, and winit reports a temporary size when the window opens. The server then
    /// has nothing to do, the client waits in vain for the reactivation and reconnects a few
    /// seconds later. So only the last size of a batch reaches the viewer, and only when it
    /// differs from the size already asked.
    fn flush_resize(&mut self, event_loop: &ActiveEventLoop) {
        let Some((window_id, size)) = self.pending_resize.take() else {
            return;
        };
        // A minimized window reports a zero size; the remote desktop keeps its size.
        if size.width == 0 || size.height == 0 || size == self.requested_size {
            return;
        }
        self.requested_size = size;
        self.inner.window_event(event_loop, window_id, WindowEvent::Resized(size));
    }

    fn begin_shutdown(&mut self) {
        if self.force_exit_at.is_none() {
            println!("Duration reached, closing the session.");
            self.input.request_graceful_close();
            self.force_exit_at = Instant::now().checked_add(SHUTDOWN_GRACE).or(Some(Instant::now()));
        }
    }

    /// Wake the window loop at the next deadline: an idle session sends no events.
    fn schedule(&self, event_loop: &ActiveEventLoop) {
        if event_loop.exiting() {
            return;
        }
        let Some(wake) = self.force_exit_at.or(self.stop_at) else {
            return;
        };
        match event_loop.control_flow() {
            ControlFlow::Poll => {}
            ControlFlow::WaitUntil(instant) if instant <= wake => {}
            ControlFlow::Wait | ControlFlow::WaitUntil(_) => event_loop.set_control_flow(ControlFlow::WaitUntil(wake)),
        }
    }

    fn session_connected(&mut self) {
        #[cfg(windows)]
        self.keyboard.session_connected();
        #[cfg(target_os = "linux")]
        self.keyboard.synchronize();
    }

    /// Returns `false` for the events the keyboard has taken.
    fn keyboard_event(&mut self, window_id: WindowId, event: &WindowEvent) -> bool {
        #[cfg(windows)]
        {
            let _ = window_id;
            self.keyboard.window_event(event)
        }
        #[cfg(target_os = "linux")]
        {
            self.keyboard.window_event(window_id.into(), event)
        }
    }
}

impl ApplicationHandler<RdpOutputEvent> for SessionApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.inner.resumed(event_loop);
        self.schedule(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: RdpOutputEvent) {
        if matches!(event, RdpOutputEvent::Connected) {
            self.session_connected();
        }
        self.inner.user_event(event_loop, event);
        self.schedule(event_loop);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        if let WindowEvent::Resized(size) = event {
            self.pending_resize = Some((window_id, size));
        } else if self.keyboard_event(window_id, &event) {
            self.inner.window_event(event_loop, window_id, event);
        }
        self.schedule(event_loop);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.force_exit_at.is_some_and(|deadline| Instant::now() >= deadline) {
            println!("The session did not close in time, closing the window.");
            self.input.request_close();
            event_loop.exit();
            return;
        }
        if self.stop_at.is_some_and(|deadline| Instant::now() >= deadline) {
            self.begin_shutdown();
        }
        // Before the viewer, which starts its resize timer here.
        self.flush_resize(event_loop);
        self.inner.about_to_wait(event_loop);
        self.schedule(event_loop);
    }
}
