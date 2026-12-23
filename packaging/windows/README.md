<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# The Windows installer

One `.msi` package that installs, upgrades, changes and removes Alyvix Server on Windows. How an
administrator uses it is in the wiki, page **Install on Windows**; this page is for who changes
it.

| File | What it is |
| --- | --- |
| [Package.wxs](Package.wxs) | The files, the answers (properties) and the order of the steps |
| [Pages.wxs](Pages.wxs) | The pages that ask the answers, and the way from one to the next |
| [actions/](actions) | A small library (`alyvix_setup_actions.dll`) with the steps that Windows Installer cannot do with its own tables |
| [check/installer.ps1](check/installer.ps1) | The check of the package on a real machine: install, upgrade, change, remove, and the files for a runner only |
| [../../.github/workflows/installer.yml](../../.github/workflows/installer.yml) | Builds the package and runs the check at every push |

## The rule: one writer

The installer writes **no configuration and registers no service itself**. It copies the files and
then runs the installed `alyvix-server.exe`:

- `alyvix-server --configure -` writes `config.json` (the answers arrive on its standard input,
  so the password is never part of a command line);
- `alyvix-server --install-service` registers the services and sets the permissions;
- `alyvix-server --uninstall-service` and `--uninstall-runner-service` remove the services.

So an installation made by hand with these commands and one made by the installer end in the same
state, and the rules of `config.json` live in one place, [src/setup.rs](../../src/setup.rs).

## What a run does

```mermaid
sequenceDiagram
    participant Admin as Administrator
    participant Pages as Pages (msiexec, not elevated)
    participant Actions as alyvix_setup_actions.dll
    participant Registry as HKLM\SOFTWARE\Alyvix\Server
    participant Elevated as Elevated part (msiexec, SYSTEM)
    participant Server as alyvix-server.exe (installed)
    participant Services as Services of Windows

    Admin->>Pages: opens the .msi
    Pages->>Actions: DetectSettings
    Actions->>Registry: read Installer (folder, role) and Setup (current values)
    Actions-->>Pages: proposed answers
    Admin->>Pages: answers, Next
    Pages->>Actions: ValidatePage (each page)
    Admin->>Pages: Install
    Pages->>Elevated: the answers (secure properties)
    Elevated->>Actions: PrepareActions, as the account that started the installer: an administrator (asked for a change or a repair)? which services run, which answers changed
    Elevated->>Actions: CheckProgramFolder
    Actions->>Actions: refuse a link, or an item of another account, in the program folder
    Elevated->>Actions: StopServices
    Actions->>Services: stop web server, orchestrator, runner
    Elevated->>Elevated: give the program folders the owner Administrators and their permissions
    Elevated->>Actions: CheckProgramFolder, again
    Elevated->>Elevated: remove the old files, copy the new ones
    Elevated->>Actions: Configure
    Actions->>Server: --configure - (changed answers on standard input)
    Server->>Registry: write Setup (values that are not secret)
    Elevated->>Actions: InstallService
    Actions->>Server: --install-service
    Server->>Services: register orchestrator and web server
    Elevated->>Actions: StartServices
    Actions->>Services: start orchestrator, web server, runner
```

_One installation with pages, from the first window to the running services. Without pages
(`msiexec /qn`) the same steps run, and the answers come from the command line._

The same sequence serves the four cases; what differs is which answers are proposed.

| Case | How it is recognised | Proposed answers |
| --- | --- | --- |
| First installation on a new machine | no `%ProgramData%\Alyvix\config.json` | The values of an earlier installation when the `Setup` key is still there, else the Python folders and the PostgreSQL found in the registry, then the defaults of the server. The role and the password of the database are required |
| New version, change, repair, installation after a removal | `config.json` and the `Setup` key exist | The current values. Only an answer that differs from them is written, so a value changed by hand in `config.json` after the last start of the server stays. An emptied field takes its member out of `config.json` |
| A server set up by hand that never started this version | `config.json` exists, no `Setup` key | Nothing: the installer cannot read `config.json`. A field left empty keeps its value, and the page says so |
| Removal | `REMOVE=ALL` | The services and the logon tasks of the agents are removed; `%ProgramData%\Alyvix` (configuration, secrets, logs) and the `Setup` key stay |

The server writes the `Setup` key at every start of the orchestrator and after every
`--configure` or `--setup` (see `SECURITY.md`, "The values left for the installer"). The installer
writes the `Installer` key with the folder and the role it installed with: Windows Installer does
not remember a folder that was chosen. A new version, a change, a repair and a removal take the
folder from there, never from the command line.

## The answers

Each answer is a property. The pages show it, `msiexec` takes it by name, and (but the folder, the
role and the password) the `Setup` key holds its current value under the same name.

| Property | Key of `config.json` | Notes |
| --- | --- | --- |
| `INSTALLFOLDER` | – | Default `C:\Program Files\Alyvix`. The executable goes to `server\`, the agent to `alyvix_client\`. The installer refuses a folder that holds a link or an item of an account other than the system, the Windows installer and the Administrators; it gives the folder, `server\` and `alyvix_client\` the owner Administrators and their permissions (system and Administrators: all; Users: read and run), wherever it is |
| `INSTALL_ROLE` | – | `server` (default) or `runner`. A runner machine gets the files only; its service is set up with `--install-runner-service` |
| `DB_HOST`, `DB_PORT`, `DB_NAME` | `server.database.host`, `.port`, `.name` | |
| `DB_USERNAME` | `server.database.username` | Required at a first installation |
| `DB_PASSWORD` | `server.database.password` | Required at a first installation. Hidden in the log; empty keeps the stored one |
| `DB_SSL_ROOT_CERT` | `server.database.ssl_root_cert` | A file that exists |
| `PYTHON_HOME` | `system.python_home` | A folder with `python.exe` |
| `TEST_CASE_PATH` | `system.test_case_path` | |
| `ALPHA_ENABLED` | `alpha.enabled` | `1` or `0` |
| `RUNNER_LISTEN` | `alpha.runner.listen` | |
| `RUNTIME_HOME` | `alpha.runtime_home` | A folder that exists |
| `SERVER_PORT`, `ORCHESTRATOR_PORT` | `server.port`, `orchestrator.port` | |
| `LOG_LEVEL` | `server.log_level` | `error`, `debug` or `off` |

Without pages:

```powershell
msiexec /i alyvix-server-2.9.1-x64.msi /qn /l*v install.log `
    DB_USERNAME=alyvix DB_PASSWORD=... DB_HOST=db.example DB_SSL_ROOT_CERT="C:\ProgramData\Alyvix\db-root.crt"
```

A change or a repair of an installed server is refused, before anything is stopped or written,
when the account that started the installer is not one of the Administrators (`PrepareActions`
reads the groups of its token; a group held "for refusals only", as before the consent of User
Account Control, counts). Windows Installer would otherwise do the work with full rights for
every user, with the answers of that user. The check of the workflow tries it with a user made
for the run.

A first installation without `DB_USERNAME` and `DB_PASSWORD` is refused before anything is
changed. A value given on the command line of `msiexec` is visible to the other administrators of
the machine while it runs; with the pages the password never reaches a command line.

## When something fails

- A wrong answer on a page is explained on that page, which cannot be left.
- A program folder that holds a link, or an item of another account (made before the installation
  by a user who is not an administrator, for example), is refused before anything is stopped or
  copied: the message names the item and says what to do.
- A failure of `--configure` or `--install-service` undoes the installation: Windows Installer
  puts the old files back, the services that ran are started again, and services are removed only
  if this run made them. A `config.json` that this run wrote, which holds the password in clear,
  is removed; one that was there before stays. The message is the one of the server command.
- A service says that it runs before it has reached its database. So the last step waits until
  the web server takes connections on its port (up to 90 seconds), which it does only when the
  orchestrator has finished its start. A server that does not get there does **not** undo the
  installation: the files and the configuration are in place, and the message says where the log
  of the server is. Usually it is the database; run the installer again, choose *Change*, correct
  the answer.

## Building

The workflow does it; by hand, from this folder, with the Rust toolchain and
[WiX 5.0.2](https://github.com/wixtoolset/wix/releases/tag/v5.0.2) (`dotnet tool install --global
wix --version 5.0.2`, then `wix extension add --global WixToolset.UI.wixext/5.0.2`):

```powershell
cargo build --release --package alyvix-server --package alyvix-setup-actions
wix build -arch x64 -ext WixToolset.UI.wixext -d Version=2.9.1 `
    -d BinDir=..\..\target\release -d Root=..\.. -o alyvix-server-2.9.1-x64.msi Package.wxs Pages.wxs
```

WiX 5.0.2 is the last version that is free to use; the later ones ask for a maintenance fee. The
upgrade code in `Package.wxs` must never change: it is how a new version finds the installed one.

Both programs link the C runtime statically ([.cargo/config.toml](../../.cargo/config.toml)), so
the package needs no redistributable on a new Windows Server; the workflow checks it.

## Limits

- The package is **not signed**: Windows shows "Unknown publisher" in the elevation prompt.
- The pages are in English only, with the pictures of WiX.
- The installer does not install PostgreSQL, Python or Alyvix 3, and does not turn TLS on in
  PostgreSQL: the wiki says how.
