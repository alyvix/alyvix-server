<!--
SPDX-FileCopyrightText: 2026 Alan Pipitone
SPDX-License-Identifier: AGPL-3.0-or-later
-->

# Helm chart of Alyvix Server

This chart runs Alyvix Server and its runners in Kubernetes, with the two images of
`packaging/container/Dockerfile`. How the images are built, and what each rule below protects, is
in [docs/containers.md](../../../docs/containers.md).

The steps of an installation, with their commands, are on the wiki page "Install with
containers", section "Kubernetes with Helm". The workflow `Containers` runs those commands in a
cluster of one node made with kind (see "Checking the chart"). Other distributions of Kubernetes,
other storage classes and more than one node are not tried.

## What it makes

- One server Deployment with **one replica** and the strategy `Recreate`: two orchestrators must
  never use the same volumes, not even for a moment during an update. Its two volumes are
  `/etc/alyvix` (configuration) and `/var/lib/alyvix` (state).
- Two Services for the server: `<fullname>-server` with port 8443 (HTTPS), of the type
  `server.service.type`, and `<fullname>-server-runners` with port 7444 (the runner endpoint),
  always `ClusterIP`, so that a `LoadBalancer` or a `NodePort` for HTTPS never publishes the
  runner endpoint.
- For **each entry of `runners`**: one Deployment with **one replica**, its own volume, and a
  Secret `<fullname>-runner-<name>-token` with its enrolment token, unless the entry names a
  Secret of its own.
- A Secret `<fullname>-runners` with `runners.json`, which declares to the server the runners of
  the list, each with the SHA-256 of its token.
- Two NetworkPolicies, unless `networkPolicy.enabled` is `false` (see "The network" below).

### Why one workload for each runner

A runner of Alyvix has its own enrolment token, and after enrolment its own key and certificate,
which are kept in its volume. Two copies of the same runner would share or fight over that
identity, so a runner can never be scaled with `replicas`. To add capacity, add one entry to the
list and upgrade the release. A runner serves one tenant, the one named in its entry.

```yaml
runners:
  - name: rome-1        # the name of the runner, a DNS label
    tenant: rome        # the name of its tenant; it may be created later
    location: rome-dc   # optional, default: default
    slots: 2            # optional, default: 1
```

### The runners that the server accepts

The server accepts exactly the runners that its `runners.json` declares (see the wiki page "Add a
runner"), and the chart writes that file from the list:

- For each entry without `tokenSecret`, the chart reads its token Secret back with `lookup`, and
  makes a random token (64 letters and digits) only when that Secret is not there: an upgrade
  keeps every token. Without access to the cluster (`helm template`, a client-side dry run, tools
  that render the chart without `lookup`) every render makes new tokens: install with `helm`
  itself, or give the tokens yourself.
- To give a token yourself, create a Secret with it under the key `token`, and set `tokenSecret`
  to its name and `tokenSha256` to the value that `alyvix-server --new-runner-token` printed for
  it (or to `sha256sum` of the token, without a new line).
- `runners.json` holds only the SHA-256 of each token. The container `runners-file` of the server
  pod copies it into the configuration volume, at the start and again whenever the list changes,
  so a change of the list does not start the server again: the new list is in use within about
  two minutes (Kubernetes refreshes the mounted Secret within about a minute).
- A runner taken out of the list is revoked and its connections are closed, and Helm deletes its
  Deployment, its volume and the token Secret of the chart. Put back with the same name and
  tenant, it gets a new token and a new volume, and enrols again.

## No secret in the values

No value of the chart holds a secret: the values only name Secrets and ConfigMaps that you
create before the installation, and the chart makes the token Secrets of the runners itself.

| Value | Kind | Key | Content |
| --- | --- | --- | --- |
| `server.database.passwordSecret` | Secret | `password` | the password of the database user |
| `server.database.rootCertSecret` | Secret | `root.crt` | the CA certificate of PostgreSQL |
| `server.jwtConfigMap` | ConfigMap | `mapping.json`, `jwt-public.pem` | the role mapping and the public key that checks the signed tokens (not secrets) |
| `runners[].tokenSecret` | Secret | `token` | optional: the enrolment token of that runner, given by you, with `tokenSha256` |
| `runner.authorityConfigMap` | ConfigMap | `ca.crt` | `/var/lib/alyvix/certs/internal/ca.crt` of the server |

The authority certificate exists only after the first start of the server, so the order is:

1. Create the two database Secrets and the ConfigMap of `server.jwtConfigMap`, and install the
   chart with `runners: []`. An init container copies `mapping.json`, the key and `runners.json`
   into the configuration volume at every start of the server pod (the orchestrator sets the
   owner and the mode of these files, which a mounted ConfigMap or Secret does not allow): after a
   change of the ConfigMap, restart the pod.
2. Copy the authority certificate out of the server pod into the ConfigMap.
3. Add each runner to `runners`, and upgrade the release.

The token works no more once the runner has enrolled, but keep its Secret: the pod needs it to
start, and the chart reads it back at every upgrade.

## Rules the chart keeps

- **Password file.** The Secret is mounted with `defaultMode: 0400`, and the server pod has **no
  `fsGroup`**, so the file belongs to root and nobody else can read it. The orchestrator refuses
  any other owner or mode. The password never goes into an environment variable.
- **Server capabilities.** The container runs as root (the orchestrator) with every capability
  dropped and only `CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `SETGID`, `SETUID` and `SYS_PTRACE` added,
  and with `allowPrivilegeEscalation: false`. The web server runs as `alyvix-web` with no
  capability. Never give the pod the process namespace of the node (`hostPID`).
- **Runners.** User 10001, no capability, no privilege escalation, a read-only root file system,
  no listening port, and no database address in their settings. `fsGroup: 10001` makes the state
  volume writable for the runner, with `fsGroupChangePolicy: OnRootMismatch`.
- **Runner limits.** `runner.resources` (default: request 0.5 CPU and 1 GiB, limit 4 CPUs and
  4 GiB) and a size for `/tmp` (`runner.tmpSize`, 2 GiB) and for `/dev/shm` (`runner.shmSize`),
  so that the code of one run cannot take the node. Count about 1 GiB of memory for each slot.
  The number of processes of a pod is the `podPidsLimit` of the kubelet: set it on the nodes of
  the runners. The defaults and what a user sees at a limit are in `docs/containers.md`, "Limits
  of a runner".
- **No service account token** is mounted in any pod.

## The network

The code of a test case in a runner is not trusted. With `networkPolicy.enabled: true` (the
default) the chart makes two NetworkPolicies:

- **Server pod**: HTTPS (8443) from anywhere; the runner endpoint (7444) only from the runner
  pods of the release. Its own traffic out (database, NATS, OpenTelemetry, identity provider) is
  not limited.
- **Runner pods**: nothing in; out, DNS (port 53, to any address), the runner endpoint of the
  server, and every other address except `networkPolicy.runnerBlockedRanges`.

The default blocked ranges are the link-local ones, `169.254.0.0/16` and `fd00:ec2::/32`, where
the metadata service of a cloud node gives the credentials of the node. Private ranges are not
blocked, because the applications under test are often there. **Add the ranges of the pods and
of the Services of your cluster and the address of the database**, unless a test case must reach
one of them:

```yaml
networkPolicy:
  runnerBlockedRanges:
    - 169.254.0.0/16
    - fd00:ec2::/32
    - 10.244.0.0/16      # the pods (example)
    - 10.96.0.0/12       # the Services (example)
    - 10.0.5.20/32       # the database (example)
```

The policies need a network plugin that enforces NetworkPolicies; without one they change
nothing.

## License and host name

The license of the server is bound to its host name (`server.hostname`), to the server id in the
configuration volume and to the local key in the state volume. Keep the three for the life of the
installation. Without a valid license no scheduled run starts.

## The filter of the runners

With the filter `RuntimeDefault` the browser cannot start its sandbox, and the runtime then
starts it without one and logs that. To keep the sandbox, copy
`packaging/container/runner-seccomp.json` to `<kubelet root>/seccomp/alyvix/runner-seccomp.json`
on every node that may run a runner (usually `/var/lib/kubelet/seccomp/`). This is the default
`runner.seccompProfile`; a pod whose filter file is missing on its node does not start.

The sandbox also needs user namespaces. On nodes with `kernel.apparmor_restrict_unprivileged_userns
= 1` (Ubuntu 23.10 and later) a pod gets them only under an AppArmor profile, such as the default
profile of the container runtime that Kubernetes applies when AppArmor is enabled on the node. A
pod that runs unconfined (a runtime without AppArmor support, kind, or `appArmorProfile:
Unconfined`) reports `browser_sandbox: false`, and the log of the runner names the setting. What to
do on those nodes: wiki page "Install with containers", section "The sandbox of the browser and
AppArmor".

## Checking the chart

```bash
helm lint --strict packaging/helm/alyvix --values packaging/helm/alyvix/ci/two-runners-values.yaml
helm template alyvix packaging/helm/alyvix --values packaging/helm/alyvix/ci/two-runners-values.yaml
```

In a throwaway cluster made with kind, with the two images built and the license of the check
(`ALYVIX_CHECK_LICENSE_BUNDLE`, see [docs/containers.md](../../../docs/containers.md)):

```bash
bash packaging/container/check/kubernetes.sh
```

It installs PostgreSQL with TLS and the chart with the commands of the wiki, checks that a pod
that is not a runner reaches HTTPS of the server and not its runner endpoint, imports the
license, adds one runner to the list, checks that the token Secret of the chart and
`runners.json` of the server match and that a second upgrade keeps the token, and checks that the
runner pod enrols, connects, reports the sandbox of its browser and runs a test case with the
browser. The cluster is deleted at the end.
