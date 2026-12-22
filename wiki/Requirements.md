<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Requirements

This page lists what you must have before you install. Where the server does not set a version,
the page says so: choose a version that its vendor still supports.

## The program

There is no published release and no published container image yet. The workflows of the
repository build the Windows installer (`.msi`) and the Linux packages (`.deb`, `.rpm`) and keep
them for 7 days as artifacts of each run (see [Install on Windows](Install-on-Windows#with-the-installer)
and [Install on Linux](Install-on-Linux#with-the-package)). Without them you need the executable
`alyvix-server` (`alyvix-server.exe` on Windows) built for your system, and the files of this
repository that the install pages name (`packaging/`, `alyvix_client/`). For containers you need
no build: the images are made from the `.deb` package, see
[Install with containers](Install-with-containers#the-short-way-one-file-two-commands). How to build it is in
the section "Building" of the [README of the repository](https://github.com/alyvix/alyvix-server#building).

A build needs, next to the folder of this repository:

| Folder | What it is | Where it comes from |
| --- | --- | --- |
| `alyvix-alpha` | The Alyvix runtime; the server uses its report crates | Branch `alpha` of the public repository [alyvix/alyvix](https://github.com/alyvix/alyvix) |
| `siwuerthphoenix-timeperiod` | The `timeperiod` crate | A private repository: ask the maintainers of Alyvix for access, or for a build |

It also needs Rust (the stable version), a C compiler and, on Linux, these libraries (names of
Debian and Ubuntu):

```bash
sudo apt-get install --yes --no-install-recommends \
  pkg-config libasound2-dev libopus-dev libwayland-dev libxkbcommon-dev libsqlite3-dev libacl1-dev
```

Shape 3 also needs the runtime itself on each runner, as a wheel built from the same folder:

```bash
python -m pip wheel ./alyvix-alpha --no-deps --wheel-dir wheels
```

That build compiles its own native libraries, which takes a long time the first time. Build the
wheel on the same kind of system as the runner (Windows or Linux). How to install it is in
[Add a runner](Add-a-runner#step-3-install-the-runtime).

## Systems

| Shape | System | What the server uses from it |
| --- | --- | --- |
| 1, Windows | Windows Server with Remote Desktop Services | Windows services, the virtual accounts `NT SERVICE\...`, the Task Scheduler, the WTS sessions, DPAPI (machine scope) for the master key |
| 1, Linux | A Linux distribution with systemd and xrdp | systemd units (`Type=notify`, `sysusers.d`, `tmpfiles.d`), xrdp sessions, a desktop that starts the XDG autostart entries |
| 2 | Docker with Compose, or Kubernetes with Helm | Two images built from `packaging/container/Dockerfile` on Ubuntu 24.04 |
| 3 | Windows or Linux with systemd, or a container platform | A service or unit that starts with the machine, the Alyvix runtime and its browsers |

## PostgreSQL

- Any PostgreSQL that the server can reach: on the same machine, on another machine, or in a
  container. The containers of this repository use PostgreSQL 18. The schema of the new test cases
  uses partitioned tables with foreign keys, so PostgreSQL 12 is the oldest that can work.
- **TLS is required.** The server always connects with full verification (`verify-full`): it
  checks the certificate against the authority in `server.database.ssl_root_cert` and checks the
  host name. A server without TLS, or with a certificate for another name, is refused.
  `alyvix-server --db-tls-init` makes the certificates for you (see [Database](Database)).
- A login role for the server that is **not a superuser**. It needs `CREATEDB` only if the
  database does not exist yet, so that the orchestrator can create it.
- The password of that role, which the server keeps encrypted (see [Configuration](Configuration)).

## Python (shape 1 only)

- The Python of **Alyvix 4**, installed for every user of the machine, in a folder that only
  administrators (Windows) or root (Linux) can change. The agents start it, and every agent
  account runs its code.
- In that Python: Alyvix 4 and the packages that the agent imports: `gevent`, `flask`,
  `requests`, `cryptography`, `opencv-python` (`cv2`) and `numpy`.
- For the web steps of Alyvix 4 test cases: the Python package `playwright`. Alyvix 4 starts the
  Chromium of Playwright and, when it is missing, the Google Chrome installed on the machine.
- How to install Alyvix 4 itself is in its own guide:
  [Get started with Alyvix](https://alyvix.com/learn/getting_started.html). The server does not
  install Python or Alyvix 4.

The runners do not use this Python: a runner uses the Python of the Alyvix runtime (see
[Add a runner](Add-a-runner)).

## Remote Desktop or xrdp (shape 1 only)

The orchestrator keeps one desktop session open for each agent. It connects with its own RDP
client to **`127.0.0.2`, port 3389**, as the account of the agent with its password. It uses
`127.0.0.2` and not `127.0.0.1` because some RDP servers refuse a client on `127.0.0.1`.

What you must provide:

- **Windows:** Remote Desktop enabled, listening on the loopback addresses (the default). Each
  agent account must be allowed to log on through
  Remote Desktop (for example as a member of "Remote Desktop Users"), and must be a standard
  user: an account of the Administrators or of the Backup Operators is refused (see
  `allow_administrators` in [Configuration](Configuration#agents)). The machine must accept one
  session at the same time for each agent: on Windows Server more than two sessions need the
  Remote Desktop Session Host role and its client access licenses from Microsoft. The server does
  not set any of this up.
- **Linux:** xrdp **0.10 or later** (the server reads the sessions through the `xrdp-sesexec`
  processes and their `xrdp_display_<n>` sockets, which it asks to the kernel: the kernel module
  `unix_diag` must be available, as it is on the supported distributions, and the socket folder
  of xrdp must be on `tmpfs` (as `/run`, its usual place, is), ext4 or XFS), with the `xrdp`
  program in `/usr/sbin` or
  `/usr/local/sbin`, listening on port 3389 of the loopback address. A desktop environment that
  starts the XDG autostart entries of the user (`~/.config/autostart`). Each agent account needs a
  home folder.

## Ports and firewall

| Port | Direction | From and to | Open in the firewall? |
| --- | --- | --- | --- |
| 443/tcp (`server.port`) | In | API clients to the web server | Yes, from the clients |
| 7444/tcp (`alpha.runner.listen`, your choice) | In | Runners to the orchestrator | Yes, from the runners only. Not needed without runners, or when the only runner is on the server machine |
| 5432/tcp (`server.database.port`) | Out | Server to PostgreSQL | Only when PostgreSQL is on another machine |
| 7443/tcp (`orchestrator.port`) | Loopback | Web server and agents to the orchestrator | No: it accepts loopback connections only |
| 3389/tcp | Loopback | Orchestrator to Remote Desktop or xrdp at `127.0.0.2` | No, unless people log on from outside |
| 5000/tcp and up | Loopback | Orchestrator and web server to the agents | No |
| The NATS port of each channel | Out | Orchestrator to NATS (`tls://<address>`) | Yes, to your NATS servers |
| The OTLP port of each channel | Out | Orchestrator to the OpenTelemetry collector (HTTPS) | Yes, to your collectors |
| 443/tcp | Out | Web server to the identity provider (its public keys) | Only with an identity provider |

The server does not contact any service of the vendor: the license is requested and imported with
files.

## License

The server needs a license to run test cases. It is made for one machine and one installation
(see [License](License)). Without a valid license the API works, but no test case runs.

## Accounts that you create

| Account | For | Shape |
| --- | --- | --- |
| A database role | The server | All |
| One operating system account with a password for each agent | The desktop sessions | 1 |
| An administrator token, or an identity provider | Calling the API | All |

The service accounts are made for you: `NT SERVICE\AlyvixWebServer` and `NT SERVICE\AlyvixRunner`
by the install commands on Windows, `alyvix-web` and `alyvix-runner` by `systemd-sysusers` on
Linux, and the users of the images.
