# Desktop sessions

An Alyvix session is a user account whose desktop must stay logged on, because the agent
(`alyvix_client.py`) runs inside that desktop and drives it. The service keeps those desktops
alive with an RDP connection to the local machine, and starts the agent at logon with a logon
task. This chapter describes `src/jobs/desktop.rs` and the `src/desktop/` module it uses.

| Piece | File | One sentence |
| --- | --- | --- |
| Desktop watcher | `src/jobs/desktop.rs` (`spawn_watcher`) | Lists the OS desktop sessions every 2 s and publishes them on a watch channel (`DesktopView`) for the monitor, the supervisor and the keeper. |
| Session keeper | `src/jobs/desktop.rs` (`DesktopKeeper`) | Every 5 s reads the licensed sessions, keeps the logon tasks and one keeper task per session. |
| Keeper task | `src/jobs/desktop.rs` (`keep_desktop`) | Connects, reconnects or logs off the desktop of one session. |
| OS sessions | `src/desktop/wts.rs`, `src/desktop/xrdp.rs` | List and logoff: WTS on Windows, the xrdp sockets on Linux. |
| RDP client | `src/desktop/rdp.rs` | Headless IronRDP connection on its own thread. |
| Logon task | `src/desktop/logon_task/` | Task Scheduler (Windows) or XDG autostart (Linux). |

All of this runs in the Alyvix Orchestrator (its service, or `--orchestrator`), never in the web
server (`--webserver`). In a container with `alpha.enabled` on it does not run at all: nobody
could connect to those desktops. The license file is read again every 10 minutes
(`LICENSE_INTERVAL` in `src/orchestrator/mod.rs`), and at once after a license upload.

## Which sessions get a desktop

```mermaid
flowchart LR
    DB[(agents table)] -->|"first N ids"| L{"license valid?<br/>N = sessions_number"}
    L -->|"no: N = 0"| None["no keeper, no task<br/>(running ones are logged off)"]
    L -->|yes| K["keeper task per session"]
    K --> C{"control = stop?"}
    C -->|yes| Idle["no new connection<br/>(an open one is left alone)"]
    C -->|no| R["retry rule below"]
```

The licensed sessions are the first `sessions_number` ids, ordered by id, of a **valid** license
(`LicenseState::licensed_sessions`). An expired or missing license gives zero: no RDP connection,
no logon task, and no worker, so no test case starts. This is the same set the scheduler uses for
the workers.

When a session leaves the set (deleted, past the license limit, license expired), its keeper is
cancelled: it closes the RDP connection and logs the user off, and the logon task is deleted.
Logon tasks left by earlier runs for accounts that are no longer licensed are deleted too, and
those users are logged off. On service stop every kept session is
disconnected and logged off.

A session whose `control` is `stop` gets no new connection. A desktop that is already connected
when the control changes to `stop` is not touched.

## The retry rule: never take a desktop from a person

A person may connect to the same account at any time (for example to debug a test case), and
Windows moves the session to that person. A disconnect may also be only a moment long while a
person reconnects. The keeper therefore acts only after it has seen the desktop **not active**
several times in a row.

```mermaid
stateDiagram-v2
    [*] --> Waiting: delay_start x position
    Waiting --> Check: rdp_availability_check_period (8 s)
    Check --> Waiting: DesktopView says active (ours or a person's)<br/>attempts = max
    Check --> Waiting: control = stop
    Check --> Retry: not active, attempts > 0
    Retry --> Check: rdp_disconnection_check_period (2 s)<br/>attempts - 1
    Check --> Waiting: not active, attempts = 0,<br/>but a fresh OS list says active<br/>attempts = max
    Check --> Connect: not active, attempts = 0,<br/>fresh OS list agrees
    Connect --> Waiting: log off the disconnected session,<br/>drop the old connection, connect<br/>attempts = max
```

`max` is `rdp_disconnection_check_attempts` (3). With the defaults a desktop that stays
disconnected is taken over after about 8 + 3 × 2 = 14 seconds; any active check in between starts
the count again. The client never reconnects on its own (`with_auto_reconnect` is not used), so a
person who takes the session over keeps it.

When the password (in the secrets store), the width, the height or the scaling factor of the
session change, the keeper closes the connection and logs the desktop off; the next checks connect it
again with the new values.

## Status written to the database

The status of a session comes from the operating system, not from the agent: an agent that does
not answer does not mean that the desktop is gone. The agent poll (`is_busy_api`) still runs, to
tell `running` from `connected` and to make the worker wait while a test case is running.

| OS desktop of the account | Agent `is_busy_api` | `agents.status` |
| --- | --- | --- |
| none, or not active | any | `disconnected` |
| active | busy | `running` |
| active | not busy, no answer, no agent | `connected` |

The monitor (`src/jobs/monitor.rs`) writes it for the sessions with a registered agent port, the
supervisor (`src/jobs/supervisor.rs`) for the others. Both read the same `DesktopView`, and so
do the checks of the keeper: the watcher is the only part that polls the OS sessions. The keeper
lists them once more only right before a takeover (logoff and connect), so that it never logs off
a person on a snapshot a few seconds old. When the watcher does not run (in a container with
`alpha.enabled` on) there is no `DesktopView` and the rule of the
[scheduler](scheduler.md#monitor) applies: an agent that does not answer means
`disconnected`.

Windows matches an OS session to a database session by `domain\username`, case-insensitively; an
empty or `.` domain in the database matches a local account. Linux matches the user name only.

## Operating system sessions

**Windows.** `WTSEnumerateSessionsW` and `WTSQuerySessionInformationW` (user and domain). Only
`WTSActive` counts as active. Logoff is `WTSLogoffSession` with `bWait`, so it returns when the
logoff is finished. Session 0 (the services) is never logged off. Every WTS buffer is released by
a guard (`WtsMemory`), also on the error paths.

**Linux (xrdp).** xrdp creates a Unix socket `<sockdir>/<uid>/xrdp_display_<n>` per session. The
kernel has it once as listening and once more for each attached client: one connected socket
means active, only a listening one means disconnected. The sockets are asked to the kernel over
netlink (`sock_diag`, answered by its module `unix_diag`), not read from the text table
`/proc/net/unix`: that table prints the name of a socket as it is, line breaks included, so any
account could add there a row that shows the desktop of another account as connected. A socket
counts for a display only when the file at its path is a socket that belongs to the account of
the session or to root, and is the very file that the kernel says the socket is bound to: so
neither a socket in a folder named after another account, nor a name that leads to the file of
another account through a link, shows a session. The session id is the pid of
`xrdp-sesexec`, found in `/proc` as the parent of the X server of that display. Logoff sends
SIGTERM to that process (after checking its name), which ends the desktop like a logout, and waits
up to 5 seconds. The service must run as root to signal it.

## RDP client

`src/desktop/rdp.rs` uses `ironrdp::client::RdpClient` from a pinned IronRDP revision, with only
the `client`, `connector`, `pdu` and `rustls` features: no window, no clipboard, no WebAuthn
(the WebAuthn redirection of IronRDP needs exports that `webauthn.dll` of Windows Server 2019
does not have).

- Target: `127.0.0.2:3389`. On Windows only CredSSP is offered to it (`with_tls(false)`); on
  Linux the connection starts only when every listener of the port belongs to a system account
  (`peer::listener_uids`, read on the thread of the connection). Colour depth 32, the
  width, height and scaling factor of the session, the keyboard layout of the service process on
  Windows. Bulk compression is off because xrdp sends reactivation PDUs compressed.
- The decoded screen updates are dropped: the agent works on the server side.
- `RdpClient::run` cannot be proven `Send` by the compiler, so each connection runs on its own
  thread with a current-thread tokio runtime. `close()` asks for a graceful disconnect, forces it
  after 15 s, then joins the thread. Dropping the connection asks the client to close and lets the
  thread end on its own.

## Viewer (`--client-rdp --show`)

`src/desktop/viewer/` shows the same connection in a window, to watch a session by eye. It is the
code of the `rdp_viewer` examples: the window is `ironrdp-viewer` (winit + softbuffer), the
keyboard modules are `keyboard_windows/` (low-level hook on its own thread, real scancodes, AltGr,
mstsc shortcuts) and `keyboard_linux.rs` (X11 keyboard grab through libX11). The README of the
examples describes the keyboard behaviour in detail.

- winit needs the main thread, so `main` runs the viewer before any tokio runtime starts. The RDP
  client runs on a second thread; Ctrl+C asks for a graceful disconnect.
- `--duration SEC` closes the session after that time (graceful, forced after 15 s), so memory
  tools such as Dr. Memory get a normal exit.
- Only the viewer uses sound and clipboard redirection. Adding `ironrdp-viewer` turns on
  `client-all` for the whole binary, so the service client switches sound, clipboard and device
  redirection off in its own config, and both switch WebAuthn off.
- `.cargo/config.toml` delay-loads `webauthn.dll`: its WebAuthn exports are missing on Windows
  Server 2019 and the process would not start otherwise.
- Do not connect as the account you are using: Windows moves the desktop to the new connection.

## Logon task

| | Windows | Linux |
| --- | --- | --- |
| What | Task Scheduler task `alyvix_client_<domain>_<user>` (lower case) | `~/.config/autostart/alyvix_client.desktop` with `X-Alyvix-Client=true` |
| Trigger | logon of the user, interactive token (no password stored) | graphical logon (XFCE over xrdp, GNOME, KDE) |
| Command | `cmd.exe /c start "" /min "<python_home>\python.exe" "<script>" <arguments>` | `"<python_home>/python3" "<script>" <arguments>` |
| Working directory | folder of the script | folder of the script |

The arguments are `--orchestrator-port <port>`, `--ca-cert <internal CA file>` and `--log-level
<server.log_level>` (`ClientLaunch::arguments`). Without `system.python_home` the command uses
`python.exe` from `PATH` (Windows) or `/usr/bin/python3` (Linux).

On Linux `~/.config` and `~/.config/autostart` have to be plain folders: when one of them is a
symbolic link the entry is not written, and the log of the orchestrator says which name to change
into a folder. The entry of an account that is no longer an agent is deleted only when it is a
plain file that carries `X-Alyvix-Client=true`.

The tasks are checked every 5 seconds: missing ones are created, others deleted. The first pass
after startup rewrites all of them, so a new `system.python_home` takes effect at the next restart.
On Linux only the accounts of `/etc/passwd` are scanned for stale entries.

## Server id

The license instance code is computed from the FQDN and the server id. When the id is missing the
service creates it at startup: the local time
`yyyyMMddHHmmssffff` as ASCII, filled to 32 bytes with random bytes, written as 64 upper-case hex
characters. It is stored in `HKLM\Software\Alyvix\server_id` (Windows) or
`/etc/alyvix/server_id` (Linux). An existing id is never replaced.
