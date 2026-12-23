<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# License

The server runs test cases only with a valid license. The license says until when it is valid and
how many **seats** it gives. It is made for one installation on one machine.

## What it binds to

| Part | Where | Notes |
| --- | --- | --- |
| The full name (FQDN) of the machine | The system; in a container, its host name | Changing it makes the license invalid |
| The server id | Windows: registry `HKLM\Software\Alyvix\server_id`. Linux: `/etc/alyvix/server_id` | Made once by the orchestrator, or by `--license-request` |
| The local key pair | `certs/local/private.key` and `public.pem` of the state folder | The private key decrypts the license |

The instance code of the server is derived from the full name and the server id. A license made
for another instance code is `DISABLED`. Keep the three parts for the whole life of the
installation, and back them up (see [Backup and restore](Backup-and-restore)).

The server also needs the two public keys of the license service, in the configuration folder:
`certs/alyvix/public.pem` (it encrypts the request) and `certs/alyvix/signature/public.pem` (it
checks the signature of a license). They come from `packaging/certs/alyvix` of the repository. They
are public keys: they make no license.

## Request and import

```mermaid
sequenceDiagram
    participant A as Administrator
    participant S as alyvix-server
    participant V as Alyvix (vendor)
    A->>S: --license-request (or GET /v6/super-admin/license)
    S->>S: make the server id and the local key pair, if missing
    S-->>A: the request: one line of base64 text, encrypted for the vendor
    A->>V: send the request
    V-->>A: the license file
    A->>S: --import-license FILE (or POST /v6/super-admin/license)
    S->>S: check the signature and the instance code, save license/license.txt
    S-->>A: the command: valid, status, expiration, sessions, plan. The API: success
```

_The server never contacts the vendor: the request and the license travel as files that you
carry._

Command line, as an administrator or root:

```bash
alyvix-server --license-request > license-request.txt
alyvix-server --import-license license.txt
```

On Windows PowerShell write the request with `| Set-Content -Encoding ascii license-request.txt`.

`--import-license` prints `valid`, `status`, `expiration`, `sessions` and `plan`. A running
orchestrator reads the new license within 10 minutes; restart it to use it at once.

A license that cannot work on this server is refused, and the license in use stays as it is:

- a license made for another instance code: the command prints the two codes. Make a new request
  on this server and send it to the vendor;
- a license that is already expired: the command prints the date. Ask the vendor for a new one;
- a file that is not a license of the vendor (changed, cut, or signed by somebody else).

With the API (role `admin`): `GET /v6/super-admin/license` gives `{"license_request": "..."}`;
`POST /v6/super-admin/license` with `{"license": "<content of the file>"}` installs it. A
refused license gets the answer `InvalidLicense` (status 500, as in the older versions of the
API); the reason is in the log of the orchestrator.

## Status

`GET /v6/super-admin/license_status` gives `service_status`, the two instance codes, the plan, the
expiration date and `licensed_sessions`.

| `service_status` | Valid | Meaning |
| --- | --- | --- |
| `ACTIVE` | yes | |
| `EXPIRING` | yes | It expires within one month: ask for a new one |
| `EXPIRED` | no | No test case runs |
| `DISABLED` | no | No license, or a license for another instance code |

## Seats

- Each **agent** (Alyvix 3 test cases) holds one seat, also when idle. The first agents by id, up
  to the number of seats, are licensed; the others get no desktop.
- Each **run of a new test case** in progress holds one seat, from the seats that the agents leave
  free, and never more than the slots of the runners.

When the license limits the runs, the orchestrator writes a warning with the numbers.

## In containers and after a move

- In Compose the host name is `alyvix-server` (`hostname:` of the service); in the Helm chart it is
  `server.hostname`. The server id is in the configuration volume, the local key in the state
  volume. A new container on the same volumes with the same host name keeps the license.
- A new machine with a new name needs a new license. Restoring `server_id` and the local key on a
  machine with the same full name keeps it.
