<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Install on Linux

This page installs **shape 1 on Linux**: a server with desktop sessions (xrdp) that runs Alyvix 3
test cases. At the end, one agent runs one test case. To run the new test cases too, add a runner
afterwards ([Add a runner](Add-a-runner)).

Read [Requirements](Requirements) first. Run every command as **root** (or with `sudo`).

The example values used on this page:

| Value | Example |
| --- | --- |
| Executable | `/usr/lib/alyvix/server/alyvix-server` (fixed by the units) |
| Configuration, state, logs | `/etc/alyvix`, `/var/lib/alyvix`, `/var/log/alyvix` (fixed) |
| Folder of the Alyvix 3 test cases | `/srv/alyvix/testcases` |
| Python of Alyvix 3 | a virtual environment in `/opt/alyvix3` |
| Database role and database | `alyvix`, `alyvix_server` |
| Tenant | `demo` |
| Agent account | `alyvix01` |

```mermaid
flowchart TD
    s1["1. Packages of the distribution"]
    s2["2. PostgreSQL with TLS"]
    s3["3. Python with Alyvix 3"]
    s4["4. xrdp and a desktop"]
    s5["5. Files, users and units"]
    s6["6. config.json"]
    s7["7. First start"]
    s8["8. License"]
    s9["9. Administrator token"]
    s10["10. First agent account"]
    s11["11. First test case"]
    s1 -->|"programs installed"| s2 -->|"database ready"| s3 -->|"agents can run Alyvix 3"| s4
    s4 -->|"desktops can open"| s5 -->|"executable and units in place"| s6 -->|"settings written"| s7
    s7 -->|"server id exists"| s8 -->|"seats available"| s9 -->|"API usable"| s10 -->|"desktop open"| s11
```

_The order of the steps. Each step needs the one before it._

## With the package

The package `alyvix-server_<version>-1_amd64.deb` (Ubuntu 22.04 and 24.04, Debian 12 and 13) or
`alyvix-server-<version>-1.x86_64.rpm` (Enterprise Linux 9) does steps 5.1 to 5.3 for you: it
installs the executable, the agent, the units, the users, the folders and the public keys of the
license. It enables no service. You still do steps 1 to 4 before it, and step 5.4 (the folder of
the test cases) and steps 6 to 11 after it.

Until a release is published, the packages are an artifact of the workflow **Linux packages** of
the repository (Actions > Linux packages > the last run > Artifacts).

```bash
sudo apt-get install ./alyvix-server_<version>-1_amd64.deb     # Ubuntu, Debian
sudo dnf install ./alyvix-server-<version>-1.x86_64.rpm        # Enterprise Linux
```

The package manager brings the libraries that the executable needs. At the end the package prints
the next step, `alyvix-server --setup` ([step 6](#6-configjson)); then
`systemctl enable --now alyvix-orchestrator alyvix-web-server` ([step 7](#7-first-start)).

A new version of the package restarts the services that were running. A removal stops and
disables them and keeps `/etc/alyvix` and `/var/lib/alyvix`; only `apt-get purge` deletes those.

## 1. Packages of the distribution

The server reads the xrdp sessions in the way of **xrdp 0.10 and later**. Check the version that
your distribution gives before you choose it (`apt policy xrdp` or `dnf info xrdp`): a
distribution with xrdp 0.9 (for example Ubuntu 24.04) cannot keep the desktops of the agents.

Debian and Ubuntu:

```bash
apt-get update
apt-get install postgresql xrdp xorgxrdp xfce4 python3 python3-venv curl jq
```

Fedora, and Red Hat Enterprise Linux or its rebuilds with EPEL:

```bash
dnf install postgresql-server xrdp xorgxrdp @xfce-desktop-environment python3 curl jq
postgresql-setup --initdb
```

Any desktop environment works if it starts the XDG autostart entries of the user
(`~/.config/autostart`): Xfce does.

## 2. PostgreSQL with TLS

1. Start PostgreSQL: `systemctl enable --now postgresql`.
2. Create the role of the server. `CREATEDB` lets the orchestrator create the database at its
   first start:

   ```bash
   sudo -u postgres psql -c "CREATE ROLE alyvix LOGIN CREATEDB"
   sudo -u postgres psql -c "\password alyvix"
   ```

   Choose a long password and keep it for step 6.
3. Make the TLS certificates with the server executable (copy it first, see step 5.1):

   ```bash
   /usr/lib/alyvix/server/alyvix-server --db-tls-init /etc/alyvix/db-tls
   ```

   The command writes `root.crt`, `server.crt` and `server.key`, valid for `localhost`,
   `127.0.0.1` and the name of this machine, and prints what to change next.
4. Move the key and the certificate to PostgreSQL. Find its data folder with
   `sudo -u postgres psql -Atc "SHOW data_directory"`:

   ```bash
   data=$(sudo -u postgres psql -Atc "SHOW data_directory")
   install -o postgres -g postgres -m 0600 /etc/alyvix/db-tls/server.key "$data/server.key"
   install -o postgres -g postgres -m 0644 /etc/alyvix/db-tls/server.crt "$data/server.crt"
   rm /etc/alyvix/db-tls/server.key /etc/alyvix/db-tls/server.crt
   chmod 0644 /etc/alyvix/db-tls/root.crt
   ```

   The command writes its files with mode `0600`. The web server (user `alyvix-web`) reads
   `root.crt` too, so it must be readable by everyone; it is a certificate, not a secret.

5. Find the configuration files with `sudo -u postgres psql -Atc "SHOW config_file"` and
   `sudo -u postgres psql -Atc "SHOW hba_file"`. In `postgresql.conf` set:

   ```ini
   ssl = on
   ssl_cert_file = 'server.crt'
   ssl_key_file = 'server.key'
   ```

   (On Debian and Ubuntu, give the full paths, `'<data folder>/server.crt'`, because the
   configuration is not in the data folder.)
6. At the top of `pg_hba.conf`:

   ```text
   hostssl   alyvix_server  alyvix  127.0.0.1/32  scram-sha-256
   hostssl   alyvix_server  alyvix  ::1/128       scram-sha-256
   hostssl   postgres       alyvix  127.0.0.1/32  scram-sha-256
   hostssl   postgres       alyvix  ::1/128       scram-sha-256
   hostnossl all            all     0.0.0.0/0     reject
   hostnossl all            all     ::/0          reject
   ```

7. `systemctl restart postgresql`.

More in [Database](Database).

## 3. Python with Alyvix 3

The agents run this Python, so only root may change it. The server checks this at every start
and writes an error when another user can write the folder.

```bash
python3 -m venv /opt/alyvix3
/opt/alyvix3/bin/python -m pip install gevent flask requests cryptography opencv-python numpy playwright
```

Install Alyvix 3 into `/opt/alyvix3` as its guide says:
[Get started with Alyvix](https://alyvix.com/learn/getting_started.html). For the web steps of
Alyvix 3, install the Chromium of Playwright in a folder that every agent account reads, and give
the agents its path:

```bash
PLAYWRIGHT_BROWSERS_PATH=/opt/alyvix3/ms-playwright /opt/alyvix3/bin/python -m playwright install --with-deps chromium
echo 'PLAYWRIGHT_BROWSERS_PATH=/opt/alyvix3/ms-playwright' >> /etc/environment
```

## 4. xrdp and a desktop

1. Start xrdp: `systemctl enable --now xrdp`. It listens on port 3389 of every address,
   `127.0.0.2` included. Keep it running as root or as its own system account: the orchestrator
   opens a session only when the program that listens on the port belongs to the system (a user
   id below 1000), because that program is given the password of the agent account.
2. Make Xfce the session of xrdp for every user. On Debian and Ubuntu:

   ```bash
   update-alternatives --set x-session-manager /usr/bin/xfce4-session
   ```

   On Fedora and its family, write `xfce4-session` into `/etc/xrdp/startwm.sh` before the
   default lines, or into `~/.Xclients` of each agent account.
3. If you do not want people to log on from other machines, close port 3389 in the firewall: the
   orchestrator connects from the machine itself.

## 5. Files, users and units

1. The executable and the agent:

   ```bash
   install -D -m 0755 alyvix-server /usr/lib/alyvix/server/alyvix-server
   install -D -m 0644 alyvix_client/alyvix_client.py /usr/lib/alyvix/alyvix_client/alyvix_client.py
   ln -s /usr/lib/alyvix/server/alyvix-server /usr/bin/alyvix-server
   ```

2. The users, the folders and the units, from `packaging/linux` of the repository (`-D` makes
   `/etc/sysusers.d` and `/etc/tmpfiles.d`, which some systems, Ubuntu 24.04 among them, do not have):

   ```bash
   install -D -m 0644 packaging/linux/sysusers.d/alyvix.conf /etc/sysusers.d/alyvix.conf
   install -D -m 0644 packaging/linux/tmpfiles.d/alyvix.conf /etc/tmpfiles.d/alyvix.conf
   install -m 0644 packaging/linux/alyvix-orchestrator.service packaging/linux/alyvix-web-server.service /etc/systemd/system/
   systemd-sysusers
   systemd-tmpfiles --create /etc/tmpfiles.d/alyvix.conf
   systemctl daemon-reload
   ```

   `systemd-sysusers` creates the users `alyvix-web` and `alyvix-runner`.
3. The two public keys of the license:

   ```bash
   install -D -m 0644 packaging/certs/alyvix/public.pem /etc/alyvix/certs/alyvix/public.pem
   install -D -m 0644 packaging/certs/alyvix/signature/public.pem /etc/alyvix/certs/alyvix/signature/public.pem
   ```

4. The folder of the test cases: `install -d -m 0755 /srv/alyvix/testcases`.

## 6. config.json

Let the server ask the settings and write `/etc/alyvix/config.json`:

```bash
alyvix-server --setup
```

It asks one value after the other. Enter takes the answer in brackets: the value already in the
file, else one found on this machine, else the default of the server. For this guide answer
`/opt/alyvix3/bin` for the Python, `/srv/alyvix/testcases` for the test cases, `alyvix` for the
role, the password of step 2 (it does not show while you type it), and
`/etc/alyvix/db-tls/root.crt` for the certificate authority. At the end it shows the changes and
writes them when you confirm. The orchestrator encrypts the password at its first start and
removes it from the file.

In a script, give the same values on the command line instead (see
[Configuration](Configuration#setting-the-values-with-a-command); a password there is seen by the
other users while the command runs):

```bash
alyvix-server --configure system.python_home=/opt/alyvix3/bin system.test_case_path=/srv/alyvix/testcases \
    server.database.username=alyvix server.database.ssl_root_cert=/etc/alyvix/db-tls/root.crt \
    "server.database.password=<password of the role alyvix>"
```

Or write the file by hand, as root, with mode `0600`:

```json
{
  "system": {
    "test_case_path": "/srv/alyvix/testcases",
    "python_home": "/opt/alyvix3/bin"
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
      "ssl_root_cert": "/etc/alyvix/db-tls/root.crt"
    }
  }
}
```

On Linux `python_home` is the folder that holds `python3`. Instead of the password you may give
`password_file`: see [Configuration](Configuration#the-database-password).

## 7. First start

```bash
systemctl enable --now alyvix-orchestrator alyvix-web-server
systemctl status alyvix-orchestrator alyvix-web-server
```

At its first start the orchestrator creates the master key, the secrets store, the internal
certificate authority and `/etc/alyvix/server_id`, moves the database password into the secrets
store, creates the database and a self-signed HTTPS certificate (unless you put your own in
`/etc/alyvix/certs/webserver/from_ca/cert.crt` and `cert.key`), and sets the owning account and
the mode of its files. Its messages are in `journalctl -u alyvix-orchestrator`.

## 8. License

```bash
/usr/lib/alyvix/server/alyvix-server --license-request > license-request.txt
```

Send `license-request.txt` to Alyvix. When you receive the license file:

```bash
/usr/lib/alyvix/server/alyvix-server --import-license /path/to/license.txt
```

See [License](License).

## 9. Administrator token

Make a key, `mapping.json` and a token as described in
[APIs and sign-in](APIs-and-sign-in#make-your-own-administrator-token), then:

```bash
export TOKEN=$(cat /path/to/admin.token)
CA=/etc/alyvix/certs/webserver/self_signed/cert.crt
api() { curl --silent --show-error --cacert "$CA" --header "Authorization: Bearer $TOKEN" --header "Content-Type: application/json" "$@"; }
api https://localhost/v6/super-admin/license_status
```

The self-signed certificate is valid for `localhost`, the name of the machine and `127.0.0.1`.

## 10. First agent account

1. Create a local account for the agent, with a home folder and a password:

   ```bash
   useradd --create-home --shell /bin/bash alyvix01
   passwd alyvix01
   ```

2. Create the tenant and the agent in the API. Linux accounts have no domain: leave it empty.

   ```bash
   api --data '{"name": "demo"}' https://localhost/v6/super-admin/tenants
   api --data '{"domain": "", "username": "alyvix01", "password": "<password of alyvix01>",
                "width": 1280, "height": 800, "scaling_factor": 100, "control": "play"}' \
       https://localhost/v6/demo/sessions
   ```

3. Within a few seconds the orchestrator writes `~alyvix01/.config/autostart/alyvix_client.desktop`,
   opens an xrdp session for `alyvix01`, and the desktop starts the agent. Check the status:

   ```bash
   api https://localhost/v6/demo/sessions | jq '.sessions[] | {id, username, status}'
   ```

How the desktop is kept open is in [Desktop sessions and agents](Desktop-sessions-and-agents).

## 11. First test case

1. Copy a test case made with Alyvix 3 into the folder of the tenant, which the orchestrator has
   created and given to the agent accounts of the tenant:

   ```bash
   cp login.alyvix /srv/alyvix/testcases/tenants/demo/
   ```

2. Register it and enable it on the agent (use the ids that the answers give):

   ```bash
   api --data '{"name": "login", "filename": "login.alyvix"}' https://localhost/v6/demo/testcases
   api --request PUT --data '{"test_case_list": [{"id": 1, "enabled": true}]}' https://localhost/v6/demo/sessions/1
   ```

3. The agent runs it in a loop. Read its measures:

   ```bash
   api https://localhost/v6/demo/testcases/1/measures | jq
   ```

The orchestrator applies the permissions of the tenant folder again within 10 minutes, so a file
that you copy in gets them too. To send the measures to your monitoring, add a channel:
[Performance data](Performance-data#where-the-channels-are-configured).

## Next steps

- [Add a runner](Add-a-runner) to run the new test cases.
- [Security](Security): what you must protect on this machine.
- [Backup and restore](Backup-and-restore).
