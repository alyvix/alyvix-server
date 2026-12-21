<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Install on Windows

This page installs **shape 1 on Windows**: a server with desktop sessions that runs Alyvix 4 test
cases. At the end, one agent runs one test case. To run the new test cases too, add a runner
afterwards ([Add a runner](Add-a-runner)).

Read [Requirements](Requirements) first. Run every command in **PowerShell as Administrator**.

The example values used on this page:

| Value | Example |
| --- | --- |
| Installation folder | `C:\Program Files\Alyvix` |
| Configuration and state folder | `C:\ProgramData\Alyvix` (fixed) |
| Folder of the Alyvix 4 test cases | `C:\AlyvixTestCases` |
| Python of Alyvix 4 | `C:\Program Files\Python312` |
| Database role and database | `alyvix`, `alyvix_server` |
| Tenant | `demo` |
| Agent account | `alyvix01` |

```mermaid
flowchart TD
    s1["1. PostgreSQL with TLS"]
    s2["2. Python with Alyvix 4 and a browser"]
    s3["3. Remote Desktop"]
    s4["4. Files of the server"]
    s5["5. config.json"]
    s6["6. Services and first start"]
    s7["7. License"]
    s8["8. Administrator token"]
    s9["9. First agent account"]
    s10["10. First test case"]
    s1 -->|"database ready"| s2 -->|"agents can run Alyvix 4"| s3 -->|"desktops can open"| s4
    s4 -->|"executable and agent in place"| s5 -->|"settings written"| s6
    s6 -->|"server id exists"| s7 -->|"seats available"| s8 -->|"API usable"| s9 -->|"desktop open"| s10
```

_The order of the steps. Each step needs the one before it._

## With the installer

The installer `alyvix-server-<version>-x64.msi` does steps 4, 5 and 6 for you: it copies the
files, asks the settings, writes `config.json`, registers the two services and starts them. You
still do steps 1 to 3 before it (the installer does not install PostgreSQL, Python or Alyvix 4)
and steps 7 to 10 after it.

Until a release is published, the installer is an artifact of the workflow **Windows installer**
of the repository (Actions > Windows installer > the last run > Artifacts). The download holds
the `.msi` and `alyvix-server.exe`; the executable alone is what step 1.3 needs.

1. Do steps [1](#1-postgresql-with-tls), [2](#2-python-with-alyvix-4-and-a-browser) and
   [3](#3-remote-desktop).
2. Open the `.msi`. Windows asks for an administrator when the installation starts. The package
   is not signed yet, so Windows shows "Unknown publisher".
3. Answer the pages. Each field shows a proposal: the value of the installed server, else one
   found on this machine, else the default.

   | Page | What it asks | For this guide |
   | --- | --- | --- |
   | What to install | The server, or only the files of a runner for a server on another machine | Alyvix Server |
   | Destination Folder | The installation folder | `C:\Program Files\Alyvix` |
   | Database | Host, port, database, role, password, and the `root.crt` of the authority that signed the certificate of PostgreSQL | `localhost`, `5432`, `alyvix_server`, `alyvix`, the password of step 1.2, `C:\ProgramData\Alyvix\db-tls\root.crt` |
   | Alyvix 4 test cases | The Python folder of step 2 and the folder of the test cases. Empty both if this server runs only new test cases | `C:\Program Files\Python312`, `C:\AlyvixTestCases` |
   | New test cases | Whether the server also runs the new test cases, and where the runners connect | not ticked (see [Add a runner](Add-a-runner) later) |
   | Ports and log | The HTTPS port, the internal port, the log level | `443`, `7443`, `error` |

   A page with a wrong answer says what is wrong and does not let you go on.
4. Press **Install**. The installer starts the two services and waits until the server answers,
   so at the end the server is ready. If it says that the server did not start, the files and
   the settings are in place: read the log in `C:\ProgramData\Alyvix\logs` (usually the database
   is not reachable), correct the cause, then open the installer again and choose **Change**.
   Only an account of the Administrators group can change or repair an installed server.
5. Create the folder of the test cases if it does not exist (step 4.4), then go on with
   [step 7](#7-license).

**To change a setting later**, any of these:

- open *Settings > Apps > Alyvix Server > Modify* (or the `.msi` again) and choose **Change**: the
  pages show the current values, and only what you change is written. The services start again
  with the new values;
- `alyvix-server --configure KEY=VALUE` or `--setup`, then restart the services as the command
  prints (`Restart-Service AlyvixOrchestrator -Force; Start-Service AlyvixWebServer`);
- edit `config.json` by hand, then restart the services.

The three ways write the same file, so you can mix them.

**Without pages**, for a script. The names of the answers are in
[Configuration](Configuration#setting-the-values-with-a-command):

```powershell
msiexec /i alyvix-server-<version>-x64.msi /qn /l*v install.log `
    DB_USERNAME=alyvix DB_PASSWORD="<password of the role alyvix>" `
    DB_SSL_ROOT_CERT="C:\ProgramData\Alyvix\db-tls\root.crt" `
    PYTHON_HOME="C:\Program Files\Python312" TEST_CASE_PATH="C:\AlyvixTestCases"
```

A first installation without `DB_USERNAME` and `DB_PASSWORD` stops before it changes anything.
The log does not hold the password, but the other administrators of the machine can see the
command line while it runs.

**To remove the server**, use *Settings > Apps > Alyvix Server > Uninstall*. The services, the
logon tasks of the agents and the files go away; `C:\ProgramData\Alyvix` (settings, secrets, logs) stays, so a later installation
finds the server as it was.

## 1. PostgreSQL with TLS

1. Install PostgreSQL for Windows (see [Requirements](Requirements#postgresql)). Note the folder
   of its programs and of its data, for example `C:\Program Files\PostgreSQL\18\bin` and
   `C:\Program Files\PostgreSQL\18\data`.
2. Create the role of the server. `CREATEDB` lets the orchestrator create the database at its
   first start:

   ```powershell
   $pg = "C:\Program Files\PostgreSQL\18"
   & "$pg\bin\psql.exe" -U postgres -c "CREATE ROLE alyvix LOGIN CREATEDB"
   & "$pg\bin\psql.exe" -U postgres -c "\password alyvix"
   ```

   Choose a long password and keep it for step 5.
3. Make the TLS certificates of PostgreSQL with the server executable. It is not installed
   yet: use the `alyvix-server.exe` that comes with the installer, from the folder where you
   saved it (without the installer, copy it first, see step 4.1, and use that path):

   ```powershell
   .\alyvix-server.exe --db-tls-init "C:\ProgramData\Alyvix\db-tls"
   ```

   Run it from an elevated prompt ("Run as administrator"): only the administrators and the
   system can read the key that it writes. When `C:\ProgramData\Alyvix` is not there yet, the
   command makes it with the permissions of the data folder, so that no other user can add to it.

   The command writes `root.crt`, `server.crt` and `server.key`. The certificate is valid for
   `localhost`, `127.0.0.1` and the name of this machine. The command prints what to change next;
   the steps below are the same.
4. Move the key and the certificate into the data folder of PostgreSQL. Move, do not copy: the
   key must not stay in a folder that other users can read.

   ```powershell
   Move-Item "C:\ProgramData\Alyvix\db-tls\server.crt", "C:\ProgramData\Alyvix\db-tls\server.key" "$pg\data"
   ```

   The key keeps its permissions in the move, so let the account of the PostgreSQL service
   read it (PostgreSQL does not start without):

   ```powershell
   $account = (Get-CimInstance Win32_Service -Filter "Name LIKE 'postgresql%'").StartName
   icacls "$pg\data\server.key" /grant "${account}:R"
   ```

5. In `$pg\data\postgresql.conf` set:

   ```ini
   ssl = on
   ssl_cert_file = 'server.crt'
   ssl_key_file = 'server.key'
   ```

6. At the top of `$pg\data\pg_hba.conf` accept the role only over TLS, and refuse everything
   without TLS:

   ```text
   hostssl   alyvix_server  alyvix  127.0.0.1/32  scram-sha-256
   hostssl   alyvix_server  alyvix  ::1/128       scram-sha-256
   hostssl   postgres       alyvix  127.0.0.1/32  scram-sha-256
   hostssl   postgres       alyvix  ::1/128       scram-sha-256
   hostnossl all            all     0.0.0.0/0     reject
   hostnossl all            all     ::/0          reject
   ```

   The `postgres` lines let the orchestrator create `alyvix_server` when it is missing.
7. Restart PostgreSQL (`Restart-Service postgresql*`).

More on the database, a remote PostgreSQL and the move from the old database:
[Database](Database).

## 2. Python with Alyvix 4 and a browser

1. Install Python **for all users** in a folder that only administrators can change, for example
   `C:\Program Files\Python312`. Every agent account runs this Python.
2. Install Alyvix 4 into it as its guide says:
   [Get started with Alyvix](https://alyvix.com/learn/getting_started.html).
3. Install the packages that the agent needs:

   ```powershell
   & "C:\Program Files\Python312\python.exe" -m pip install gevent flask requests cryptography opencv-python numpy playwright
   ```

4. Give Alyvix 4 a browser for its web steps. It starts the Chromium of Playwright and, when it
   is missing, Google Chrome. The simplest choice for many agent accounts is Google Chrome
   installed for all users. To use the Chromium of Playwright instead, install it into a shared
   folder that every agent account reads:

   ```powershell
   [Environment]::SetEnvironmentVariable("PLAYWRIGHT_BROWSERS_PATH", "C:\Program Files\Alyvix\ms-playwright", "Machine")
   $env:PLAYWRIGHT_BROWSERS_PATH = "C:\Program Files\Alyvix\ms-playwright"
   & "C:\Program Files\Python312\python.exe" -m playwright install chromium
   ```

## 3. Remote Desktop

The orchestrator opens one Remote Desktop session for each agent, from this machine to
`127.0.0.2:3389`, with the user name and password of the agent account.

1. Allow Remote Desktop connections:

   ```powershell
   Set-ItemProperty "HKLM:\System\CurrentControlSet\Control\Terminal Server" -Name fDenyTSConnections -Value 0
   ```

2. **More than two agents:** Windows Server accepts two sessions at the same time for
   administration. For more, install the Remote Desktop Session Host role and its client access
   licenses, as Microsoft describes. This is your part: the server does not set it up, and this
   wiki cannot check your Microsoft licenses.

## 4. Files of the server

1. Copy the executable to `C:\Program Files\Alyvix\server\alyvix-server.exe`. The folder above
   it, `C:\Program Files\Alyvix`, is the installation folder.
2. Copy the agent `alyvix_client\alyvix_client.py` of the repository to
   `C:\Program Files\Alyvix\alyvix_client\alyvix_client.py`. The logon task starts it from there.
3. Copy the two public keys of the license from `packaging\certs\alyvix` of the repository:

   ```powershell
   New-Item -ItemType Directory -Force "C:\ProgramData\Alyvix\certs\alyvix\signature"
   Copy-Item packaging\certs\alyvix\public.pem "C:\ProgramData\Alyvix\certs\alyvix\public.pem"
   Copy-Item packaging\certs\alyvix\signature\public.pem "C:\ProgramData\Alyvix\certs\alyvix\signature\public.pem"
   ```

4. Create the folder of the test cases. The orchestrator makes and protects one folder for each
   tenant inside it.

   ```powershell
   New-Item -ItemType Directory -Force "C:\AlyvixTestCases"
   ```

Only administrators may change `C:\Program Files\Alyvix` and the Python folder: the
orchestrator starts the agent from there in every agent session.

## 5. config.json

Let the server ask the settings and write `C:\ProgramData\Alyvix\config.json`, from PowerShell
as Administrator:

```powershell
& "C:\Program Files\Alyvix\server\alyvix-server.exe" --setup
```

It asks one value after the other. Enter takes the answer in brackets: the value already in the
file, else one found on this machine (the Python folders and the PostgreSQL that their installers
registered, `C:\alyvix_testcases`), else the default of the server. For this guide answer
`C:\Program Files\Python312` for the Python, `C:\AlyvixTestCases` for the test cases, `alyvix`
for the role, the password of the role (it does not show while you type it), and
`C:\ProgramData\Alyvix\db-tls\root.crt` for the certificate authority. At the end it shows the
changes and writes them when you confirm. The orchestrator encrypts the password at its first
start and removes it from the file.

In a script, give the same values on the command line instead (see
[Configuration](Configuration#setting-the-values-with-a-command); a password there is seen by the
other users while the command runs):

```powershell
& "C:\Program Files\Alyvix\server\alyvix-server.exe" --configure `
    "system.python_home=C:\Program Files\Python312" "system.test_case_path=C:\AlyvixTestCases" `
    server.database.username=alyvix "server.database.ssl_root_cert=C:\ProgramData\Alyvix\db-tls\root.crt" `
    "server.database.password=<password of the role alyvix>"
```

Or write the file by hand, from a prompt as Administrator:

```json
{
  "system": {
    "test_case_path": "C:\\AlyvixTestCases",
    "python_home": "C:\\Program Files\\Python312"
  },
  "server": {
    "port": 443,
    "log_level": "error",
    "database": {
      "host": "localhost",
      "port": 5432,
      "name": "alyvix_server",
      "username": "alyvix",
      "password": "<password of the role alyvix>",
      "ssl_root_cert": "C:\\ProgramData\\Alyvix\\db-tls\\root.crt"
    }
  }
}
```

`host` must be a name of the certificate of PostgreSQL: `localhost`, `127.0.0.1` or the name of
the machine. Every key is described in [Configuration](Configuration).

## 6. Services and first start

```powershell
& "C:\Program Files\Alyvix\server\alyvix-server.exe" --install-service
Start-Service AlyvixOrchestrator
Start-Service AlyvixWebServer
```

`--install-service` registers `AlyvixOrchestrator` (LocalSystem) and `AlyvixWebServer`
(`NT SERVICE\AlyvixWebServer`), both with automatic start, and applies the permissions of the
files and folders. It also removes the services of earlier versions: `AlyvixServer`,
`Alyvix Server`, and `Alyvix Service` with its scheduled task `alyvix_check_service` (their
program folders stay). It does not install the runner.

At its first start the orchestrator:

- creates the master key and the secrets store, the internal certificate authority and the server
  id;
- moves the database password from `config.json` into the secrets store (the file then holds
  `encrypted_password`);
- creates the database `alyvix_server` and its tables;
- creates a self-signed HTTPS certificate for the web server, unless you put your own in
  `C:\ProgramData\Alyvix\certs\webserver\from_ca\cert.crt` and `cert.key`.

Check that both services run, and read [Troubleshooting](Troubleshooting) if not:

```powershell
Get-Service AlyvixOrchestrator, AlyvixWebServer
```

## 7. License

```powershell
& "C:\Program Files\Alyvix\server\alyvix-server.exe" --license-request | Set-Content -Encoding ascii license-request.txt
```

The request is one line of base64 text. Send `license-request.txt` to Alyvix. When you receive the license file:

```powershell
& "C:\Program Files\Alyvix\server\alyvix-server.exe" --import-license C:\path\to\license.txt
```

The running orchestrator reads it within 10 minutes; restart it to use it at once. See
[License](License).

## 8. Administrator token

Every API request needs a signed token. On NetEye, NetEye gives it. Without NetEye, make your
own key, `mapping.json` and token as described in
[APIs and sign-in](APIs-and-sign-in#make-your-own-administrator-token). Then, in the PowerShell
window that you use for the next steps:

```powershell
$token = Get-Content C:\path\to\admin.token
$headers = @{ Authorization = "Bearer $token" }
$api = "https://localhost/v6"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
```

With the self-signed certificate, let this machine trust it once, so that PowerShell accepts it:

```powershell
Import-Certificate -FilePath "C:\ProgramData\Alyvix\certs\webserver\self_signed\cert.crt" -CertStoreLocation Cert:\LocalMachine\Root
```

Check the token:

```powershell
Invoke-RestMethod -Headers $headers "$api/super-admin/license_status"
```

## 9. First agent account

1. Create a local Windows account for the agent and let it use Remote Desktop:

   ```powershell
   $password = Read-Host -AsSecureString "Password of alyvix01"
   New-LocalUser -Name alyvix01 -Password $password -PasswordNeverExpires
   Add-LocalGroupMember -Group "Remote Desktop Users" -Member alyvix01
   ```

2. Create the tenant and the agent in the API. The server stores the password in its secrets
   store; it is never shown again.

   ```powershell
   Invoke-RestMethod -Method Post -Headers $headers -ContentType application/json "$api/super-admin/tenants" -Body (@{ name = "demo" } | ConvertTo-Json)
   $agent = @{
       domain = $env:COMPUTERNAME; username = "alyvix01"; password = "<password of alyvix01>"
       width = 1280; height = 800; scaling_factor = 100; control = "play"
   }
   Invoke-RestMethod -Method Post -Headers $headers -ContentType application/json "$api/demo/sessions" -Body ($agent | ConvertTo-Json)
   ```

3. Within a few seconds the orchestrator opens the desktop of `alyvix01`, creates the logon task
   `alyvix_client_<computer>_alyvix01` (in lower case), and the agent starts in it. Check the status:

   ```powershell
   (Invoke-RestMethod -Headers $headers "$api/demo/sessions").sessions | Select-Object id, username, status
   ```

   The agent holds one seat of the license. How the desktop is kept open is in
   [Desktop sessions and agents](Desktop-sessions-and-agents).

## 10. First test case

1. Copy a test case made with Alyvix 4 (`login.alyvix`) into the folder of the tenant, which the
   orchestrator has created and protected:

   ```powershell
   Copy-Item login.alyvix C:\AlyvixTestCases\tenants\demo\
   ```

2. Register it, then enable it on the agent (use the ids that the answers give):

   ```powershell
   Invoke-RestMethod -Method Post -Headers $headers -ContentType application/json "$api/demo/testcases" -Body (@{ name = "login"; filename = "login.alyvix" } | ConvertTo-Json)
   $list = @{ test_case_list = @(@{ id = 1; enabled = $true }) } | ConvertTo-Json -Depth 3
   Invoke-RestMethod -Method Put -Headers $headers -ContentType application/json "$api/demo/sessions/1" -Body $list
   ```

3. The agent runs it, then runs it again in a loop. Read its measures:

   ```powershell
   Invoke-RestMethod -Headers $headers "$api/demo/testcases/1/measures"
   ```

To send the measures to your monitoring, add a channel to the tenant: see
[Performance data](Performance-data#where-the-channels-are-configured).

## Next steps

- [Add a runner](Add-a-runner) to run the new test cases.
- [Security](Security): what you must protect on this machine.
- [Backup and restore](Backup-and-restore): export the secrets now, while you remember the
  passphrase.
