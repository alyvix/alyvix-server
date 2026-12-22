<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Add a runner

A runner executes the new test cases. This page adds one (**shape 3**) to a server of shape 1 or
2: as a Windows service, as a Linux systemd unit, or as a container. A runner can run on the
server machine itself or on another machine.

What every runner needs:

- The executable `alyvix-server` (the runner is one of its roles).
- The **Alyvix runtime** (the Python package `alyvix_alpha`) with its browsers, in a folder that
  only administrators or root can change. The runner starts its programs.
- The **certificate of the internal authority** of the server, to know the server.
- An **enrolment token** in a file of the runner, made by `alyvix-server --new-runner-token`.
- An **entry in `runners.json`** on the server: the name of the runner, its tenant, and the
  SHA-256 of its token.
- A network path to the **runner endpoint** of the server (`alpha.runner.listen`).

A runner serves **one tenant**, the one of its entry in `runners.json`. It has no listening port:
it only connects to the server. There is no step in the API: the server accepts exactly the
runners that `runners.json` declares, and nothing that the web server writes can add one.

## How a runner joins the server

```mermaid
sequenceDiagram
    participant A as Administrator
    participant R as Runner
    participant F as runners.json (server)
    participant O as Orchestrator (runner endpoint)
    A->>R: alyvix-server --new-runner-token (token file)
    R-->>A: the line "token_sha256" (the token stays in its file)
    A->>F: an entry: name, tenant, location, slots, token_sha256
    O->>F: read at its start and every 15 seconds
    O->>O: registers the runner once its tenant exists
    A->>R: runner.json and ca.crt, then start the service
    R->>R: alyvix browsers check, once at each start
    R->>O: TLS 1.3, no certificate yet: enrol (token, certificate request)
    opt the tenant does not exist yet
        O-->>R: enrolment_waiting: the runner tries again by itself
    end
    O-->>R: a client certificate valid 30 days, kept in identity.json of state_dir
    R->>O: TLS 1.3 with the client certificate: hello (versions, capabilities, browser sandbox)
    O-->>R: welcome (slots, heartbeat), then the package lists of the tenant
    loop while it runs
        O->>R: start a run, then the test case file
        R-->>O: the report file
        O-->>R: a new certificate when less than 10 days are left
    end
```

_The administrator makes the token on the runner and copies only its hash to the server. The
orchestrator reads `runners.json` and registers the runner by itself. Enrolment happens once:
after it the token works no more, the token file is not read again, and the runner renews its
certificate by itself. It opens one connection for each slot, and tries again by itself, with a
pause of at most 30 seconds, when the server cannot be reached or its tenant does not exist
yet._

## Step 1: open the runner endpoint on the server

In `config.json` of the server (see [Configuration](Configuration)):

```json
{
  "alpha": {
    "enabled": true,
    "runner": { "listen": "0.0.0.0:7444" }
  }
}
```

Restart the orchestrator and the web server. Use `127.0.0.1:7444` when the only runner is on the
server machine. Otherwise let the runner machines reach port 7444 through the firewall. The
containers of [Install with containers](Install-with-containers) have this already.

## Step 2: declare the runner in runners.json

`runners.json` is in the configuration folder of the server, next to `config.json`:
`C:\ProgramData\Alyvix\runners.json` or `/etc/alyvix/runners.json`. It has one entry for each
runner:

```json
{
  "runners": [
    {
      "name": "rome-1",
      "tenant": "rome",
      "location": "rome",
      "slots": 2,
      "token_sha256": "<the value that alyvix-server --new-runner-token printed>"
    }
  ]
}
```

| Field | Rule |
| --- | --- |
| `name` | 1 to 64 letters, digits, `.`, `_` or `-`; unique in the file |
| `tenant` | The name of the only tenant that the runner serves. The tenant may be created later: the runner waits for it |
| `location` | Optional, default `default`. A label that a schedule can ask for. Same characters as `name` |
| `slots` | Optional, default 1. From 1 to 64: how many runs at the same time |
| `token_sha256` | The SHA-256 of the token of the runner, 64 hexadecimal characters. The token is made in step 4 (4a, 4b or 4c), on the runner machine: put this entry in place then. Each runner has a token of its own: the same value for two runners is refused |

The orchestrator reads the file when it starts and then every 15 seconds: no restart is needed.
A missing file declares no runner. A file that is not valid is refused as a whole, its log names
the entry and what is wrong with it, and the runners declared before stay as they were until it
is corrected. Only the Administrators or root may change the file: the orchestrator sets its
permissions at every start (the web server may only read it).

The server keeps only the hash: the token never leaves the runner machine. With Compose,
`start.sh` writes the file for the runner of `images.env`; with Kubernetes the chart writes it
(see [Install with containers](Install-with-containers)). What the server does when the file
changes is in [Change, renew, remove](#change-renew-remove).

## Step 3: install the runtime

The runtime comes as a wheel, `alyvix_alpha-<version>-*.whl`, built from the runtime repository
(see [Requirements](Requirements#the-program)). Install it into its own virtual environment, with
its browsers, as an administrator or root.

Windows (PowerShell as Administrator):

```powershell
$runtime = "C:\Program Files\Alyvix\runtime"
python -m venv $runtime
& "$runtime\Scripts\python.exe" -m pip install C:\path\to\alyvix_alpha-<version>-win_amd64.whl
$env:PLAYWRIGHT_BROWSERS_PATH = "$runtime\browsers"
& "$runtime\Scripts\alyvix.exe" browsers install
```

Linux (as root):

```bash
python3 -m venv /opt/alyvix-runtime
/opt/alyvix-runtime/bin/python -m pip install /path/to/alyvix_alpha-<version>-*.whl
PLAYWRIGHT_BROWSERS_PATH=/opt/alyvix-runtime/browsers /opt/alyvix-runtime/bin/alyvix browsers install --with-deps
chmod -R a+rX,go-w /opt/alyvix-runtime
```

`alyvix browsers install` without a name installs Chromium. A test case can also ask for Firefox
or WebKit (its settings in Alyvix Studio, Browser engine): install them on the runner with
`alyvix browsers install chromium firefox webkit`, in the same folder. A runner looks for its
browsers once, when it starts, and tells the server which ones it has: **restart the runner after
you install a browser**. A test case that asks for a browser that no runner has is not sent to
any runner: the user sees a warning when they save it with a schedule, and a run does not start
(see [Troubleshooting](Troubleshooting#runners)).

Whoever can add or change a file in these folders runs code as the runner. Keep them closed to
other users.

## Step 4a: the runner as a Windows service

The service is `AlyvixRunner` ("Alyvix Runner"). It runs as the virtual account
`NT SERVICE\AlyvixRunner`, which has no password and no privilege but `SeChangeNotifyPrivilege`.

1. Put the executable in `C:\Program Files\Alyvix\server\alyvix-server.exe`. On a server of
   shape 1 it is already there. On a machine that is only a runner, open the installer
   `alyvix-server-<version>-x64.msi` and choose **Only a runner** on its first page (without
   pages: `msiexec /i alyvix-server-<version>-x64.msi /qn INSTALL_ROLE=runner`): it installs the
   files and asks nothing else. A new version of the installer later stops the runner service,
   replaces the executable and starts the service again. Without the installer, copy the
   executable there.
2. Put the certificate of the internal authority on the machine. On the server machine itself,
   use it where it is: `C:\ProgramData\Alyvix\certs\internal\ca.crt`. On another machine, copy that
   file to `C:\ProgramData\Alyvix\ca.crt`.
3. Write `C:\ProgramData\Alyvix\runner.json`:

   ```json
   {
     "orchestrator": "alyvix.example.com:7444",
     "authority_file": "C:\\ProgramData\\Alyvix\\ca.crt",
     "token_file": "C:\\ProgramData\\AlyvixRunner\\state\\token.txt",
     "state_dir": "C:\\ProgramData\\AlyvixRunner\\state",
     "work_dir": "C:\\ProgramData\\AlyvixRunner\\work",
     "runtime_home": "C:\\Program Files\\Alyvix\\runtime\\Scripts",
     "browsers": "C:\\Program Files\\Alyvix\\runtime\\browsers"
   }
   ```

   Only the Administrators may own and change it:

   ```powershell
   $settings = "$env:ProgramData\Alyvix\runner.json"
   icacls $settings /setowner '*S-1-5-32-544'
   icacls $settings /inheritance:r /grant:r '*S-1-5-18:(F)' '*S-1-5-32-544:(F)' '*S-1-5-32-545:(R)'
   ```

4. Install the service:

   ```powershell
   & "C:\Program Files\Alyvix\server\alyvix-server.exe" --install-runner-service
   ```

   The command **refuses**, and names the path and the accounts, when:

   - `runner.json` is missing, cannot be read, or is not the settings of a runner;
   - `state_dir` or `work_dir` is not an absolute path, or holds `runner.json`;
   - an account other than SYSTEM, the Administrators or TrustedInstaller can change `runner.json`,
     the `authority_file`, the folder `runtime_home` or the folder `browsers` (only the folders
     themselves are checked, not every file in them).

   Then it creates `state_dir`, `work_dir` and `C:\ProgramData\Alyvix\logs\runner`, gives each one
   a protected permission list (the runner may modify; the Administrators and SYSTEM have full
   control), and registers the service with automatic start and a restart 60 seconds after a
   crash. It does not start it. Run it again after a change: it sets everything again.
5. Make the token in the file of `token_file`, inside `state_dir`, which only the runner, the
   Administrators and SYSTEM can now read:

   ```powershell
   & "C:\Program Files\Alyvix\server\alyvix-server.exe" --new-runner-token "C:\ProgramData\AlyvixRunner\state\token.txt"
   ```

   It prints one line, `"token_sha256": "..."`: put it into the entry of the runner in
   `runners.json` on the server (step 2). The token itself is not printed.
6. Start it: `Start-Service AlyvixRunner`. If the server has not read the entry yet, the runner
   waits and enrols by itself within half a minute.

Its messages are in `C:\ProgramData\Alyvix\logs\runner\YYYYMMDD_AlyvixService.log`. When it cannot
start at all, the reason is in the Application event log, source `AlyvixRunner`. To remove it:
`alyvix-server.exe --uninstall-runner-service` (its folders are kept: they hold its key and
certificate).

## Step 4b: the runner as a Linux unit

The unit `alyvix-runner.service` runs `alyvix-server --runner` as the system user `alyvix-runner`,
with no capability, `NoNewPrivileges`, its own `/tmp`, a read-only system except
`/var/lib/alyvix-runner` (mode `0700`), that `/tmp` and `/dev/shm`, no view of the homes, of the
devices and of the processes of other users, the kernel settings out of reach, `UMask=0077`, and
limits for all its runs together:
2048 processes and threads, 4 GiB of memory, no swap (see
[The settings of a runner](#the-settings-of-a-runner)). It restarts 5 seconds
after a failure.

1. Install the executable, the user and the unit (on a server of shape 1 installed by hand only the
   unit is new; the `.deb` and `.rpm` packages already have all three, so skip this step there):

   ```bash
   install -D -m 0755 alyvix-server /usr/lib/alyvix/server/alyvix-server
   install -D -m 0644 packaging/linux/sysusers.d/alyvix.conf /etc/sysusers.d/alyvix.conf
   install -m 0644 packaging/linux/alyvix-runner.service /etc/systemd/system/
   systemd-sysusers
   systemctl daemon-reload
   ```

2. The certificate of the internal authority: on the server machine itself, use
   `/var/lib/alyvix/certs/internal/ca.crt`; on another machine, copy it to `/etc/alyvix/ca.crt`
   (owner root, mode `0644`).
3. Write `/etc/alyvix/runner.json` (owner root, mode `0644`). The unit lets the runner write only
   in `/var/lib/alyvix-runner`, so both folders are there:

   ```json
   {
     "orchestrator": "alyvix.example.com:7444",
     "authority_file": "/etc/alyvix/ca.crt",
     "token_file": "/var/lib/alyvix-runner/token",
     "state_dir": "/var/lib/alyvix-runner",
     "work_dir": "/var/lib/alyvix-runner/work",
     "runtime_home": "/opt/alyvix-runtime/bin",
     "browsers": "/opt/alyvix-runtime/browsers"
   }
   ```

4. On Ubuntu 23.10 and later: the AppArmor profile of the browsers, see
   [The sandbox of the browser on Linux](#the-sandbox-of-the-browser-on-linux).
5. The token, made as the user of the runner, so that the file is its own with mode `0600`:

   ```bash
   install -d -o alyvix-runner -g alyvix-runner -m 0700 /var/lib/alyvix-runner
   runuser -u alyvix-runner -- /usr/lib/alyvix/server/alyvix-server --new-runner-token /var/lib/alyvix-runner/token
   ```

   It prints one line, `"token_sha256": "..."`: put it into the entry of the runner in
   `runners.json` on the server (step 2). The token itself is not printed.
6. Start it: `systemctl enable --now alyvix-runner`. Its messages: `journalctl -u alyvix-runner`.
   If the server has not read the entry yet, the runner waits and enrols by itself within half
   a minute.

On Linux, `--install-runner-service` does nothing but print the `systemctl` command.

## Step 4c: the runner as a container

The runner image has its settings in `/etc/alyvix/runner.json`: the authority in
`/run/secrets/alyvix_authority`, the token in `/run/secrets/alyvix_runner_token`, the state in
`/var/lib/alyvix-runner`, and the runs in `/tmp/alyvix-runs`. It takes only the address of the
server from the environment, `ALYVIX_RUNNER_ORCHESTRATOR`.

With Compose, `start.sh` makes the token, declares the runner and starts the service `runner` of
`packaging/container/compose.yaml` when `RUNNER_TENANT` is set (see
[Install with containers](Install-with-containers#the-short-way-one-file-two-commands)). For a runner on
another Docker host, make its token and its line for `runners.json` there (64 hexadecimal
characters, without a new line, as `--new-runner-token` makes them), then start it with
`docker run`:

```bash
(umask 0077 && openssl rand -hex 32 | tr --delete '\n' > runner-token)
printf '"token_sha256": "%s"\n' "$(sha256sum runner-token | cut --delimiter ' ' --fields 1)"
sudo chown 10001:10001 runner-token && sudo chmod 0400 runner-token
docker run --detach --name alyvix-runner-rome-1 --restart unless-stopped \
    --read-only --tmpfs /tmp:mode=1777 --shm-size 1g \
    --cap-drop ALL --security-opt no-new-privileges:true \
    --security-opt seccomp=packaging/container/runner-seccomp.json \
    --env ALYVIX_RUNNER_ORCHESTRATOR=alyvix.example.com:7444 \
    --volume "$PWD/ca.crt:/run/secrets/alyvix_authority:ro" \
    --volume "$PWD/runner-token:/run/secrets/alyvix_runner_token:ro" \
    --volume alyvix-runner-rome-1:/var/lib/alyvix-runner \
    alyvix-runner:latest
```

Each runner needs its own volume: it holds the key of that runner. With Kubernetes, add one entry
to `runners` of the chart, which makes the token and the entry of `runners.json` by itself (see
[Install with containers](Install-with-containers#kubernetes-with-helm)).

## Step 5: check the runner

```bash
curl --silent --show-error --cacert web.crt --header "Authorization: Bearer $TOKEN" \
    https://alyvix.example.com/alpha/v1/super-admin/runners
```

| Field | Good value |
| --- | --- |
| `enrolled` | `true` |
| `open_connections` | The number of slots |
| `runtime_version` | The version of the runtime |
| `capabilities` | Includes `browser` |
| `browser_sandbox` | `true`. `false`: the browser starts only without its sandbox. `null`: it does not start, or the runtime is missing |
| `certificate_expires_at` | About 30 days ahead, renewed by itself |

## The sandbox of the browser on Linux

The browser of the test cases builds its sandbox with user namespaces. With the kernel setting
`kernel.apparmor_restrict_unprivileged_userns = 1` (Ubuntu 23.10 and later) AppArmor gives them only
to programs that a profile allows. Without a profile the runner reports `browser_sandbox: false`
(step 5) and its log (`journalctl -u alyvix-runner`) names the setting:

```text
The browser of the test cases starts only without its sandbox on this runner, ... Here the kernel
setting kernel.apparmor_restrict_unprivileged_userns = 1 gives the user namespaces of the sandbox
only to a browser under an AppArmor profile that allows them. ...
```

`sysctl kernel.apparmor_restrict_unprivileged_userns` shows the setting; when it is missing or `0`
there is nothing to do. Otherwise install the profile `alyvix-browsers`, with the folder `browsers`
of `runner.json` in it (without a symbolic link in the path), as root:

```bash
# From the packages; installed by hand, it is packaging/linux/apparmor.d/alyvix-browsers.
install -D -m 0644 /usr/share/alyvix/apparmor/alyvix-browsers /etc/apparmor.d/alyvix-browsers
sed -i 's|^@{alyvix_browsers} = .*|@{alyvix_browsers} = /opt/alyvix-runtime/browsers|' /etc/apparmor.d/alyvix-browsers
apparmor_parser --replace /etc/apparmor.d/alyvix-browsers
```

AppArmor loads it again at every start of the system. The runner checks its browser when it
starts: restart a runner that already runs (`systemctl restart alyvix-runner`), and check that it
reports `browser_sandbox: true`. When the folder `browsers` changes, change the profile too.

The profile allows user namespaces and nothing else: the browsers stay unconfined. It needs
AppArmor 4 (`/etc/apparmor.d/abi/4.0`), which every system with that kernel setting has. Setting
the kernel setting to `0` instead gives user namespaces to every program of the machine.

A runner in a container takes the profile of its container runtime: see
[Install with containers](Install-with-containers#the-sandbox-of-the-browser-and-apparmor).

## The settings of a runner

`runner.json` is in the configuration folder (`C:\ProgramData\Alyvix` or `/etc/alyvix`). Each key
can be overridden by a variable `ALYVIX_RUNNER_<KEY>` (for example
`ALYVIX_RUNNER_ORCHESTRATOR`); on Windows the service reads the variables of the machine.

| Key | Default | Meaning |
| --- | --- | --- |
| `orchestrator` | required | The runner endpoint of the server, `host:port` |
| `authority_file` | required | The certificate of the internal authority of the server |
| `token_file` | none | The enrolment token, made by `alyvix-server --new-runner-token`. Read only while the runner has no certificate |
| `state_dir` | required | The key and certificate of the runner (`identity.json`) and the Python packages of the test cases. Only the runner may read it |
| `runtime_home` | required | The folder of the Python executable of the runtime (`Scripts` or `bin`) |
| `browsers` | required | The folder of the browsers of the runtime |
| `work_dir` | required | Where the folder of each run is made. Nothing else is kept there |
| `max_processes` | 200 | Processes of one run at the same time (Windows) |
| `max_memory_mb` | 2048 | Memory of all the processes of one run (Windows) |
| `max_report_mb` | 64 | A larger report is not sent |

On Windows a run is a job object with these limits, and every process of the run ends with it.
On Linux a run is a process group, and the runner sets no limit for one run. The limits are for
the whole runner, all its slots together: the unit sets `TasksMax=2048`, `MemoryMax=4G` and no
swap, and the container its own limits (see [Install with containers](Install-with-containers)).
Count about 1 GiB of memory for each slot. To raise them for the unit:

```bash
sudo systemctl edit alyvix-runner    # then, under [Service]: MemoryMax=8G and TasksMax=4096
sudo systemctl restart alyvix-runner
```

When the memory is full, the kernel ends the largest process, nearly always the browser of one
run: that run fails, and the others go on. When the processes are at the limit, the run that
starts one more fails.

## Change, renew, remove

Every change is a change of `runners.json`, read within 15 seconds. The log of the orchestrator
says what it did.

| Task | How |
| --- | --- |
| Change the location or the slots | Change them in the entry. The open connections are closed, and the runner connects again with the new values |
| The state folder was lost | Empty the token file, or give a new one, and run `--new-runner-token` again; put the new line into the entry and restart the runner. The certificate of the old state folder keeps working until the runner is removed |
| Take a runner out for a while | Remove its entry. The runner is revoked and its connections are closed, but it keeps its certificate: put the same entry back (same name and tenant) and it connects again by itself |
| Revoke a runner for good | Remove its entry, or `DELETE /alpha/v1/super-admin/runners/{runner_id}`, which also forgets its certificate and its token at once. Its connections are closed. After the `DELETE` it comes back only with a new token in its entry |
| Move a runner to another tenant | Not possible: the key of a runner never passes from one tenant to another. Declare it under a new name, with a new token, and empty its state folder |
| A run is going when the runner stops | The run is killed, and the server stores it as failed with the code `runner_lost` |

A runner whose tenant does not exist (not yet, or renamed) is not accepted: it waits, and enrols
or connects again once a tenant with that name exists. A name that the registry already has for
another tenant is not accepted, and the log says so.
