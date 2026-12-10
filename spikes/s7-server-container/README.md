# Spike S7, second half: Alyvix Server in a container

## Question and answer

Does the Alyvix Server executable, as it is today, run in a container with its two services as
two users? **Yes**, when the container is started with the capability `SYS_PTRACE`. The spike
also found a wrong permission in the server, which is corrected on this branch. See the findings
below.

Checked by the workflow `.github/workflows/alpha-spike-s7.yml` on a GitHub machine (Ubuntu
24.04): the server is built there (16 minutes), copied into an Ubuntu 24.04 image, and started
next to a PostgreSQL 18 container.

How a whole installation in containers is put together (who executes the test cases, how the
executors register, how tenants are kept apart, where the files of the administrator go) is in
[ARCHITECTURE.md](ARCHITECTURE.md).

The first half of the spike (a runner container that enrols, dials out with mutual TLS and
relays a session) is in the runtime repository, with a stand-in for the orchestrator.

## What was proved

| Check                                                              | Result                    |
| ------------------------------------------------------------------ | ------------------------- |
| The server builds on Linux from a clean machine                    | yes                       |
| PostgreSQL accepts only TLS, with certificates of `--db-tls-init`  | yes                       |
| The orchestrator runs as root, the web server as `alyvix-web`      | yes                       |
| The database password comes from a secret file of root             | yes                       |
| `config.json` holds no password and is not rewritten               | yes                       |
| The web server registers with the orchestrator                     | yes, with `SYS_PTRACE`    |
| The web server answers on HTTPS                                    | yes (401 without a token) |
| The web server reaches its certificate without help                | yes                       |
| The container runs with six capabilities, all others dropped       | yes                       |
| The web server processes hold no capability                        | yes                       |

## How the containers are set up

```mermaid
flowchart LR
    subgraph net ["One network name space (localhost)"]
        PG["postgres container: PostgreSQL 18, TLS only"]
        subgraph server ["server container"]
            ORCH["alyvix-server --orchestrator (root)"]
            WEB["alyvix-server --webserver (alyvix-web)"]
        end
    end
    INIT["pg-tls-init: alyvix-server --db-tls-init"]
    VOL[("volume pgtls: root.crt, server.crt, server.key, pg_hba.conf")]
    INIT -->|"writes the certificates once"| VOL
    VOL -->|"server certificate and key"| PG
    VOL -->|"root.crt, to verify the database"| ORCH
    ORCH -->|"TLS, verified"| PG
    WEB -->|"TLS, verified"| PG
    WEB -->|"internal endpoint 127.0.0.1:7443"| ORCH
    CLIENT["check: HTTPS on port 8443"] -->|"HTTPS"| WEB
```

_The server container shares the network of the database container, so the database is
`localhost`, the name that the certificate of `--db-tls-init` carries._

`entrypoint.sh` does what the two systemd units do on a host: it creates the folders of
`tmpfiles.d`, starts the orchestrator as root, waits until the internal endpoint listens, and
starts the web server as `alyvix-web` with `setpriv`.

The database password is a Compose secret, mounted at `/run/secrets/alyvix_db_password` and named
by `server.database.password_file`. `check.sh` creates the file for this run and gives it to
root with mode 0600, which needs `sudo`: the orchestrator refuses a password file that other
users can read. Why the container does not use `encrypted_password` is in
[ARCHITECTURE.md](ARCHITECTURE.md#the-database-password).

## Findings for the server

1. **The orchestrator needs the capability `SYS_PTRACE` in a container.** It finds out which
   process is on the other end of a loopback connection by reading `/proc/<pid>/fd`. For a
   process of another user, which the web server is, the kernel allows that only with this
   capability, and Docker does not give it by default. Without it the registration of the web
   server is refused with 403 for ever. On a host root has the capability.

   **Decision: the container is started with the capability, and the check stays as it is.**
   The check is what keeps another program of the web server account from speaking as the web
   server; a weaker check without the capability would give that up. What limits the capability:
   - every other capability is dropped (`cap_drop: [ALL]`); the container keeps `CHOWN`,
     `DAC_OVERRIDE`, `FOWNER`, `SETGID`, `SETUID` and `SYS_PTRACE`;
   - the container may not gain new privileges (`no-new-privileges`);
   - the web server changes user before it starts, so it holds no capability at all (checked);
   - the capability reaches only the processes of this container, because the container does not
     share the PID name space of the host. It must never be started with `--pid=host`.

   The error of the orchestrator for a caller it cannot identify now names the capability, and
   `SECURITY.md` says what a container needs.
2. **`/etc/alyvix/certs` was created for root only. Corrected on this branch.** The orchestrator
   creates the folder itself with its file mask of 0077 (the mask of the systemd unit) and set the
   right owner and mode only on `certs/webserver` and `certs/jwt` below it. The web server could
   not pass through `certs`, did not find its certificate and ended. The orchestrator now gives
   the folder the permissions of the data folders (`root 0755`) at every start, as it already did
   for the `certs` folder of the state. The spike no longer creates the folder before. A new
   installation on a Linux host should have failed in the same way; this was not tried on a host.
3. **System libraries.** The build needs `libasound2-dev`, `libopus-dev`, `libwayland-dev`,
   `libxkbcommon-dev`, `libsqlite3-dev`, `libacl1-dev` and `pkg-config`. The executable is linked
   with `libasound.so.2` and `libacl.so.1`, so the image needs `libasound2t64` and `libacl1`.
   The sound library comes in with the RDP client and has no use in a server container.
4. **`mapping.json` and the JWT public key** are missing in a new installation; the web server
   logs two errors and starts all the same. Every request is then answered with 401.
5. The web server looks for `.pgpass` in the home of the user that started it; the entry point
   sets `HOME` to a folder that does not exist.

## Running

The executable must be built first, with the `timeperiod` crate next to the repository.

```sh
cargo build --release
cd spikes/s7-server-container
bash check.sh          # needs Docker with Compose, curl and sudo
```

In the workflow the crate is cloned with a read-only token kept in the secret
`TIMEPERIOD_GIT_TOKEN` of the repository.

## Not checked

- A read-only root file system for the server container.
- The capabilities the orchestrator needs once agents and desktop sessions are configured.
- The corrected permission on a Linux host with systemd, and on Windows (there the folder is the
  same as the `certs` folder of the state, which already had these permissions).
- The two services in two containers, and the database on another machine.
- Agents, desktop sessions and test case folders: nothing is configured for them here.
- Podman and Kubernetes.
