#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

# Check of the Helm chart packaging/helm/alyvix in a throwaway cluster made with kind, with the
# commands of the wiki page "Install with containers", section "Kubernetes with Helm", as they are
# written there (release alyvix in the namespace alyvix):
#
#  1. A cluster of one node with the filter of the runners in the seccomp folder of its kubelet
#     (step 6), and the two images loaded into it. Its pods run without AppArmor, so the
#     AppArmor restriction of user namespaces is lifted on this machine first (see below).
#  2. PostgreSQL 18 with TLS in the cluster, which the chart does not hold: its certificate is made
#     by --db-tls-init in a container with the host name of the database Service, as Compose does.
#  3. The Secrets of the database, the ConfigMap of the sign-in files, the chart without runners
#     (step 1). The server pod is ready.
#  4. The license (step 3): the check cannot ask for one, so the server id and the local key of
#     the license of the check go into the volumes of the server first; then the request, the
#     import, and a restart of the server. The certificate of the internal authority goes into
#     its ConfigMap (step 4).
#  5. Through a port-forward of the Service: a tenant, the secret and the parameter of the test
#     case portal_login, the test case. Then the runner in the list of the chart (step 5): the
#     chart makes its token in a Secret and runners.json of the server with the SHA-256 of that
#     token, and the server starts again with it; a second upgrade keeps the token and does not
#     start the server again. Before that, the NetworkPolicies of the chart: a pod that is not a
#     runner reaches HTTPS of the server, and not its runner endpoint.
#  6. The runner pod enrols and connects, and reports its runtime, Chromium and the sandbox of the
#     browser; one run of the test case with the browser happens on it and is stored. The page is
#     the site of the Compose check, served in the cluster.
#
# Every password, key and token is made here, for this run only; the cluster is deleted at the
# end. Needs Docker, kind, kubectl, helm, curl, jq and openssl.
#
# Images: ALYVIX_SERVER_IMAGE and ALYVIX_RUNNER_IMAGE (default alyvix-server:latest and
# alyvix-runner:latest; the chart takes them by name with the tag latest). ALYVIX_CHECK_TESTCASE:
# the test case file (default: portal_login.alyvix of the fixtures of the runtime checkout next to
# this repository). ALYVIX_CHECK_LICENSE_BUNDLE: the license of the check (see check.sh); without
# it no run starts, so it is required here.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
repository=$(cd "$here/../.." && pwd)
testcase_file=${ALYVIX_CHECK_TESTCASE:-$repository/../alyvix-alpha/alyvix/spec/fixtures/archives/portal_login.alyvix}
server_image=${ALYVIX_SERVER_IMAGE:-alyvix-server:latest}
runner_image=${ALYVIX_RUNNER_IMAGE:-alyvix-runner:latest}
tenant=check
runner_name=check-runner-1
cluster=alyvix-check
# shellcheck source=common.sh
source "$here/check/common.sh"

[ -n "$license_bundle" ] || fail "ALYVIX_CHECK_LICENSE_BUNDLE is not set: without a license no run starts."
[ -f "$testcase_file" ] || fail "the test case file is missing: $testcase_file"

work=$(mktemp -d)
forward=""
finish() {
    local status=$? deployment
    if [ "$status" -ne 0 ]; then
        log "state of the cluster"
        kubectl --namespace alyvix get all,pvc,configmap,secret --output wide || true
        kubectl --namespace alyvix describe pods || true
        for deployment in $(kubectl --namespace alyvix get deployments --output name 2> /dev/null); do
            log "logs of $deployment"
            kubectl --namespace alyvix logs "$deployment" --all-containers --timestamps --tail 300 || true
        done
        if [ -s "$work/port-forward.log" ]; then
            log "port-forward"
            cat "$work/port-forward.log"
        fi
    fi
    if [ -n "$forward" ]; then
        kill "$forward" 2> /dev/null || true
    fi
    kind delete cluster --name "$cluster" > /dev/null 2>&1 || true
    rm -rf "$work"
    exit "$status"
}
trap finish EXIT

# The commands of the wiki run in $work, with the files they name there; packaging/helm/alyvix is
# the chart of this checkout.
cd "$work"
ln -s "$repository/packaging" packaging

# --- 1. The cluster ------------------------------------------------------------------------

log "a cluster with kind"
# The nodes of kind are containers, so their pods run without AppArmor. With the setting of Ubuntu
# 23.10 and later, kernel.apparmor_restrict_unprivileged_userns = 1, a program without a profile
# gets no user namespace and the browser of the runner starts only without its sandbox. Real
# nodes give the pods the AppArmor profile of the container runtime; here the setting is lifted
# on this machine instead (wiki: "The sandbox of the browser and AppArmor").
if [ "$(sysctl --values kernel.apparmor_restrict_unprivileged_userns 2> /dev/null || echo 0)" != 0 ]; then
    sudo sysctl --write kernel.apparmor_restrict_unprivileged_userns=0 > /dev/null
    ok "kernel.apparmor_restrict_unprivileged_userns was 1 on this machine: set to 0, as pods in kind run without AppArmor"
fi
cat > kind.yaml <<YAML
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes:
  - role: control-plane
    # The filter of the runners where runner.seccompProfile of the chart looks for it (step 6).
    extraMounts:
      - hostPath: $here/runner-seccomp.json
        containerPath: /var/lib/kubelet/seccomp/alyvix/runner-seccomp.json
        readOnly: true
YAML
kind create cluster --name "$cluster" --config kind.yaml --wait 180s
kind load docker-image --name "$cluster" "$server_image" "$runner_image"
ok "a cluster of one node with the two images and the filter of the runners"

# --- 2. PostgreSQL with TLS ----------------------------------------------------------------

log "PostgreSQL with TLS"
kubectl create namespace alyvix
# The certificate names the host name of the container: the name of the database Service.
mkdir pgtls
docker run --rm --network none --hostname postgres --user "$(id -u):$(id -g)" --volume "$work/pgtls:/pgtls" \
    --entrypoint /usr/lib/alyvix/server/alyvix-server "$server_image" --db-tls-init /pgtls > /dev/null
# The server pod is not in the network of the database pod: TLS from any address, for the role of
# the server only. The role and its database are made by pg-init-role.sh, as in Compose.
printf '%s\n' 'local     all                     all     trust' 'hostssl   alyvix_server,postgres  alyvix  all        scram-sha-256' \
    'hostnossl all                     all     0.0.0.0/0  reject' 'hostnossl all                     all     ::/0       reject' > pgtls/pg_hba.conf
kubectl --namespace alyvix create secret generic postgres-tls \
    --from-file=server.crt=pgtls/server.crt --from-file=server.key=pgtls/server.key --from-file=pg_hba.conf=pgtls/pg_hba.conf
kubectl --namespace alyvix create configmap postgres-init --from-file=alyvix-role.sh="$here/pg-init-role.sh"
(umask 0077 && random > db-password)
cp pgtls/root.crt root.crt
kubectl --namespace alyvix create secret generic alyvix-db --from-file=password=./db-password
kubectl --namespace alyvix create secret generic alyvix-db-ca --from-file=root.crt=./root.crt
kubectl --namespace alyvix apply --filename - <<'YAML'
apiVersion: v1
kind: Service
metadata:
  name: postgres
spec:
  selector:
    app: postgres
  ports:
    - port: 5432
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: postgres
spec:
  replicas: 1
  selector:
    matchLabels:
      app: postgres
  template:
    metadata:
      labels:
        app: postgres
    spec:
      automountServiceAccountToken: false
      # The key belongs to root with the group of the database user (999 in the official image)
      # and mode 0440: PostgreSQL takes a key of root that only its group may also read.
      securityContext:
        fsGroup: 999
      containers:
        - name: postgres
          image: postgres:18.7
          args: [-c, ssl=on, -c, ssl_cert_file=/pgtls/server.crt, -c, ssl_key_file=/pgtls/server.key, -c, hba_file=/pgtls/pg_hba.conf]
          env:
            # The official image reads the file as root at its start.
            - name: POSTGRES_PASSWORD_FILE
              value: /db/password
          # Over TCP: while the image makes a new cluster, its server listens on the socket only.
          readinessProbe:
            exec:
              command: [pg_isready, --host, 127.0.0.1, --username, alyvix]
            periodSeconds: 2
          volumeMounts:
            - name: pgtls
              mountPath: /pgtls
              readOnly: true
            - name: password
              mountPath: /db
              readOnly: true
            - name: data
              mountPath: /var/lib/postgresql
            - name: init
              mountPath: /docker-entrypoint-initdb.d
              readOnly: true
      volumes:
        - name: pgtls
          secret:
            secretName: postgres-tls
            defaultMode: 0440
        - name: password
          secret:
            secretName: alyvix-db
            defaultMode: 0440
        - name: data
          emptyDir: {}
        - name: init
          configMap:
            name: postgres-init
YAML
kubectl --namespace alyvix rollout status deployment/postgres --timeout 300s
ok "PostgreSQL 18 runs with TLS"
role=$(kubectl --namespace alyvix exec deployment/postgres -- psql --username postgres --dbname postgres --no-psqlrc --tuples-only \
    --no-align --field-separator ' ' --command "SELECT rolsuper, rolcreatedb FROM pg_roles WHERE rolname = 'alyvix'")
[ "$role" = "f f" ] || fail "the role alyvix of the server is a superuser or creates databases (superuser, create databases): $role"
ok "the chart is checked with a role of the server that is no superuser"

# --- 3. The chart without runners (step 1 of the wiki) -------------------------------------

log "the chart without runners"
make_signing_files "$work/sign-in"
cp sign-in/mapping.json mapping.json
cp sign-in/certs/jwt/public.pem jwt-public.pem
kubectl --namespace alyvix create configmap alyvix-sign-in \
    --from-file=mapping.json=./mapping.json --from-file=jwt-public.pem=./jwt-public.pem
# The images are the ones loaded into the node, by name with the tag latest.
helm install alyvix packaging/helm/alyvix --namespace alyvix \
    --set server.database.host=postgres \
    --set server.database.passwordSecret=alyvix-db \
    --set server.database.rootCertSecret=alyvix-db-ca \
    --set server.jwtConfigMap=alyvix-sign-in \
    --set image.server.tag=latest --set image.runner.tag=latest --set server.logLevel=debug
kubectl --namespace alyvix rollout status deployment/alyvix-server --timeout 300s
ok "the server pod is ready"

# --- 4. License and authority (steps 3 and 4 of the wiki) ------------------------------------

log "the license and the authority of the runners"
pod=$(kubectl --namespace alyvix get pod -l app.kubernetes.io/instance=alyvix,app.kubernetes.io/component=server -o name)
mkdir license
tar --extract --gzip --file "$license_bundle" --directory license
(cd license && tar --create --file - etc/alyvix/server_id var/lib/alyvix/certs/local) |
    kubectl --namespace alyvix exec --stdin "$pod" -- tar --extract --file - --no-same-owner --no-overwrite-dir --directory /
ok "the server id and the local key of the license of the check are in the volumes of the server"
cp license/var/lib/alyvix/license/license.txt license.txt
kubectl --namespace alyvix exec "$pod" -- /usr/lib/alyvix/server/alyvix-server --license-request > license-request.txt
[ -s license-request.txt ] || fail "--license-request in the server pod wrote nothing"
ok "--license-request in the server pod"
kubectl --namespace alyvix cp license.txt "${pod#pod/}:/tmp/license.txt"
kubectl --namespace alyvix exec "$pod" -- /usr/lib/alyvix/server/alyvix-server --import-license /tmp/license.txt
ok "--import-license in the server pod"
# The running orchestrator would read the license within 10 minutes; a restart uses it at once.
kubectl --namespace alyvix rollout restart deployment/alyvix-server
kubectl --namespace alyvix rollout status deployment/alyvix-server --timeout 300s
pod=$(kubectl --namespace alyvix get pod -l app.kubernetes.io/instance=alyvix,app.kubernetes.io/component=server -o name)
ok "the server pod started again ($pod)"
kubectl --namespace alyvix exec "$pod" -- cat /var/lib/alyvix/certs/internal/ca.crt > ca.crt
grep --quiet 'BEGIN CERTIFICATE' ca.crt || fail "the certificate of the internal authority is missing"
kubectl --namespace alyvix create configmap alyvix-authority --from-file=ca.crt=./ca.crt
ok "the certificate of the internal authority is in the ConfigMap alyvix-authority"

# --- 5. The API, and the runner in the chart (step 5 of the wiki) ---------------------------

log "tenant, test case and runner through the Service on port 8443"
kubectl --namespace alyvix port-forward service/alyvix-server 8443:8443 > port-forward.log 2>&1 &
forward=$!
wait_until 60 "the web server answers on HTTPS through the Service" https_answers
wait_until 60 "GET /alpha/v1/server answers 200 to an administrator" api_answers

# The page of the test case: the site of the Compose check, in the cluster.
kubectl --namespace alyvix create configmap site-login --from-file="$here/check/site/login"
kubectl --namespace alyvix apply --filename - <<YAML
apiVersion: v1
kind: Service
metadata:
  name: site
spec:
  selector:
    app: site
  ports:
    - port: 8080
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: site
spec:
  replicas: 1
  selector:
    matchLabels:
      app: site
  template:
    metadata:
      labels:
        app: site
    spec:
      automountServiceAccountToken: false
      containers:
        - name: site
          image: $runner_image
          imagePullPolicy: Never
          command: [python3, -m, http.server, --directory, /site, "8080"]
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities:
              drop: [ALL]
          volumeMounts:
            - name: login
              mountPath: /site/login
              readOnly: true
      volumes:
        - name: login
          configMap:
            name: site-login
YAML
kubectl --namespace alyvix rollout status deployment/site --timeout 300s

# The NetworkPolicies of the chart, from the site pod, which is not a runner. kind (v0.24 and
# later) enforces NetworkPolicies with kube-network-policies, next to its network plugin kindnet.
site_connects() { kubectl --namespace alyvix exec deployment/site -- python3 -I -c "$connect_probe" "$1" "$2"; }
# The Service of HTTPS has no runner endpoint; that one has a ClusterIP Service of its own.
services=$(kubectl --namespace alyvix get service alyvix-server alyvix-server-runners \
    --output jsonpath='{range .items[*]}{.metadata.name} {.spec.type} {.spec.ports[*].port};{end}')
[ "$services" = "alyvix-server ClusterIP 8443;alyvix-server-runners ClusterIP 7444;" ] ||
    fail "the Services of the server are \"$services\", not alyvix-server with 8443 only and alyvix-server-runners (ClusterIP) with 7444 only"
ok "the runner endpoint has a ClusterIP Service of its own; the Service of HTTPS has port 8443 only"
site_connects alyvix-server 8443 || fail "a pod that is not a runner cannot open a connection to alyvix-server:8443, so the probe below would prove nothing"
server_address=$(kubectl --namespace alyvix get pod -l app.kubernetes.io/instance=alyvix,app.kubernetes.io/component=server \
    --output jsonpath='{.items[0].status.podIP}')
for target in alyvix-server-runners "$server_address"; do
    reached=0
    site_connects "$target" 7444 || reached=$?
    [ "$reached" = 3 ] ||
        fail "a pod that is not a runner reached the runner endpoint at $target:7444, or the probe failed (exit code $reached): the NetworkPolicy of the server is missing, or the cluster does not enforce NetworkPolicies (kind before v0.24)"
done
ok "a pod that is not a runner reaches HTTPS of the server and not its runner endpoint (Service and pod $server_address)"

create_tenant_with_testcase http://site:8080
cat > runners.yaml <<YAML
runner:
  authorityConfigMap: alyvix-authority
runners:
  - name: $runner_name
    tenant: $tenant
    slots: 1
YAML
helm upgrade alyvix packaging/helm/alyvix --namespace alyvix --reuse-values --values runners.yaml
kubectl --namespace alyvix rollout status deployment/alyvix-server --timeout 300s
kubectl --namespace alyvix rollout status "deployment/alyvix-runner-$runner_name" --timeout 300s
pod=$(kubectl --namespace alyvix get pod -l app.kubernetes.io/instance=alyvix,app.kubernetes.io/component=server -o name)
ok "the server started again with the new list of runners ($pod), and the runner pod runs"
# The port-forward ends with the pod it went to.
kill "$forward" 2> /dev/null || true
wait "$forward" 2> /dev/null || true
kubectl --namespace alyvix port-forward service/alyvix-server 8443:8443 >> port-forward.log 2>&1 &
forward=$!
wait_until 60 "GET /alpha/v1/server answers 200 to an administrator" api_answers

token_sha256() {
    kubectl --namespace alyvix get secret "alyvix-runner-$runner_name-token" --output jsonpath='{.data.token}' |
        base64 --decode | sha256sum | cut --delimiter ' ' --fields 1
}
sha256=$(token_sha256)
kubectl --namespace alyvix exec "$pod" -- cat /etc/alyvix/runners.json > runners.json
jq --exit-status --arg name "$runner_name" --arg tenant "$tenant" --arg sha256 "$sha256" \
    '.runners == [{name: $name, tenant: $tenant, slots: 1, token_sha256: $sha256}]' runners.json > /dev/null ||
    fail "runners.json of the server does not declare $runner_name with the SHA-256 of the token in the Secret of the chart: $(cat runners.json)"
ok "the chart made the token of $runner_name in a Secret, and runners.json of the server holds its SHA-256"

helm upgrade alyvix packaging/helm/alyvix --namespace alyvix --reuse-values --values runners.yaml
kubectl --namespace alyvix rollout status deployment/alyvix-server --timeout 300s
[ "$(token_sha256)" = "$sha256" ] || fail "a second helm upgrade made a new token for $runner_name"
again=$(kubectl --namespace alyvix get pod -l app.kubernetes.io/instance=alyvix,app.kubernetes.io/component=server -o name)
[ "$again" = "$pod" ] || fail "a second helm upgrade with the same runners started the server again ($pod, then $again)"
ok "a second helm upgrade keeps the token and does not start the server again"

# --- 6. The runner pod and a run with the browser --------------------------------------------

log "the runner pod: enrolment, connection, a run with the browser"
# The runner checks its browser before it connects, for two minutes at most.
wait_until 300 "the runner enrolled and connected from its pod" runner_connected
check_runner_report
run_with_browser
check_browser_sandbox

log "all checks passed"
