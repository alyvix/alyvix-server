#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# Checks the Linux security assumptions (A10, A12, A13, A15, A20, A22,
# A23, A26) on this machine. Run as root.
#
# Prints one line per check ("A10   PASS  details") and writes the same lines to
# verify_report_<host>_<date>.txt next to this script. Send that file back.
#
# It does not touch the Alyvix installation. What it creates is removed at the end, also when a
# check fails or the script is stopped with Ctrl+C:
#   - users alyvixverify (agent of a tenant), alyvixverify2 (agent of another tenant),
#     alyvixverifyweb (stands in for the alyvix-web user of the web server), marked
#     "AlyvixVerify temporary user";
#   - folders AlyvixVerify.* next to test_case_path and under /var/lib;
#   - audit rules with the key alyvixverify; transient systemd units (collected when they end).
#
# Optional environment: ALYVIX_CONFIG_FILE (default /etc/alyvix/config.json),
# PYTHON_HOME (agent Python folder, default system.python_home of the config).

set -uo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPORT="$SCRIPT_DIR/verify_report_$(hostname)_$(date +%Y%m%d-%H%M).txt"
CONFIG_FILE=${ALYVIX_CONFIG_FILE:-/etc/alyvix/config.json}
MARK="AlyvixVerify temporary user"
AGENT=alyvixverify
OTHER=alyvixverify2
WEB=alyvixverifyweb
OLD_SVC=alyvixverifysvc
AUDIT_KEY=alyvixverify
TOP=""
WORK=""
BACKGROUND_PIDS=()

result() {
    # ASCII only, so that the report reads the same everywhere.
    printf '%-5s %-5s %s\n' "$1" "$2" "$3" | LC_ALL=C tr -cd '\11\12\40-\176' | tee -a "$REPORT"
}

has() { command -v "$1" >/dev/null 2>&1; }

as_user() {
    local user=$1
    shift
    runuser -u "$user" -- "$@" >/dev/null 2>&1
}

yes_no() { if "$@"; then echo yes; else echo no; fi; }

# "5.8" style comparison of the running kernel against a minimum.
kernel_at_least() {
    local major minor
    IFS=. read -r major minor _ <<<"$(uname -r)"
    minor=${minor%%[!0-9]*}
    ((major > $1 || (major == $1 && minor >= $2)))
}

config_value() {
    # Prints the value of a dotted key of config.json, or nothing.
    [ -r "$CONFIG_FILE" ] && has python3 || return 0
    python3 - "$CONFIG_FILE" "$1" <<'PY' 2>/dev/null
import json, sys
value = json.load(open(sys.argv[1], encoding="utf-8"))
for name in sys.argv[2].split("."):
    value = value.get(name, "") if isinstance(value, dict) else ""
print(value if isinstance(value, str) else "")
PY
}

remove_leftovers() {
    # Idempotent: also removes what a previous, interrupted run (of this or the older version) left.
    local user pid
    for pid in ${BACKGROUND_PIDS[@]+"${BACKGROUND_PIDS[@]}"}; do kill -KILL "$pid" >/dev/null 2>&1; done
    if has auditctl; then auditctl -D -k "$AUDIT_KEY" >/dev/null 2>&1; fi
    for user in "$AGENT" "$OTHER" "$WEB" "$OLD_SVC"; do
        if getent passwd "$user" | cut -d: -f5 | grep -qx "$MARK"; then
            pkill -KILL -u "$user" >/dev/null 2>&1
            userdel -r "$user" >/dev/null 2>&1 || userdel "$user" >/dev/null 2>&1
        fi
    done
    [ -n "$TOP" ] && rm -rf -- "$TOP"
    [ -n "$WORK" ] && rm -rf -- "$WORK"
    rm -rf -- /var/lib/AlyvixVerify.*
    return 0
}

cleanup() {
    echo "Cleaning up..."
    remove_leftovers
    echo "Report written to $REPORT"
}

create_user() {
    # $1 name, $2 "home" or "system"
    if getent passwd "$1" >/dev/null; then
        echo "User $1 exists and was not created by this script: remove it or run on another machine." >&2
        return 1
    fi
    if [ "$2" = home ]; then
        useradd -m -d "/home/$1" -c "$MARK" -s /bin/false -U "$1" && chmod 0700 "/home/$1"
    else
        useradd -r -M -c "$MARK" -s /bin/false -U "$1"
    fi
}

systemd_run_usable() {
    # --pipe needs systemd 235 or newer.
    has systemd-run || return 1
    local version
    version=$(systemd-run --version | head -n1 | grep -o '[0-9]\+' | head -n1)
    [ -n "$version" ] && [ "$version" -ge 235 ]
}

forward_probe_lines() {
    local check status details
    while read -r check status details; do
        case "$status" in
        PASS | FAIL | SKIP | INFO) result "$check" "$status" "$details" ;;
        *) [ -n "$check" ] && result "$1" INFO "probe: $check $status $details" ;;
        esac
    done
}

# A10: tenant folders with POSIX ACLs. TOP stands in for test_case_path.
check_a10() {
    if ! has setfacl || ! has getfacl; then
        result A10 SKIP "setfacl/getfacl missing: install the acl package and run again"
        return
    fi
    local fs tenants tenant upload sub err
    fs=$(stat -f -c %T "$TOP")
    tenants="$TOP/tenants"
    tenant="$tenants/TenantA"
    upload="$TOP/upload"
    sub="$tenant/sub"
    # Parents: traverse only for everybody (0711); the tenant folder: root only plus the ACL.
    chown root:root "$TOP" && chmod 0711 "$TOP"
    mkdir -m 0711 "$tenants" && mkdir -m 0700 "$tenant" && mkdir -m 0700 "$upload"
    if ! err=$(setfacl -m "u:$AGENT:rwx,m::rwx" "$tenant" 2>&1); then
        result A10 FAIL "file system $fs refuses ACLs: $err"
        return
    fi
    setfacl -d -m "u:$AGENT:rwx,m::rwx" "$tenant"

    local reach list_root list_tenants agent_writes
    reach=$(yes_no as_user "$AGENT" ls "$tenant")
    list_root=$(yes_no as_user "$AGENT" ls "$TOP")
    list_tenants=$(yes_no as_user "$AGENT" ls "$tenants")
    agent_writes=$(yes_no as_user "$AGENT" sh -c "echo x >'$tenant/by_agent.txt'")

    # Inheritance of the default ACL by what root (an admin) creates later.
    mkdir "$sub" && echo data >"$sub/new.txt"
    local inherit_read inherit_write other_denied
    inherit_read=$(yes_no as_user "$AGENT" cat "$sub/new.txt")
    inherit_write=$(yes_no as_user "$AGENT" sh -c "echo x >>'$sub/new.txt'")
    other_denied=$(yes_no bash -c "! runuser -u $OTHER -- ls '$tenant' >/dev/null 2>&1")

    # Files moved or copied in by an admin, from a file with no group/other bits.
    echo data >"$upload/moved.txt" && chmod 0600 "$upload/moved.txt"
    echo data >"$upload/copied.txt" && chmod 0600 "$upload/copied.txt"
    mv "$upload/moved.txt" "$sub/"
    cp "$upload/copied.txt" "$sub/"
    local moved_before copied_before mask_cp moved_after copied_after write_after
    moved_before=$(yes_no as_user "$AGENT" cat "$sub/moved.txt")
    copied_before=$(yes_no as_user "$AGENT" cat "$sub/copied.txt")
    mask_cp=$(getfacl -p "$sub/copied.txt" 2>/dev/null | grep '^mask::' | cut -d: -f3)

    # Re-apply, as the orchestrator will do at every sync: entry and mask on everything, default on folders.
    setfacl -R -m "u:$AGENT:rwX,m::rwX" "$tenant"
    find "$tenant" -type d -exec setfacl -d -m "u:$AGENT:rwx,m::rwx" {} +
    moved_after=$(yes_no as_user "$AGENT" cat "$sub/moved.txt")
    copied_after=$(yes_no as_user "$AGENT" cat "$sub/copied.txt")
    write_after=$(yes_no as_user "$AGENT" sh -c "echo x >>'$sub/moved.txt' && echo x >>'$sub/copied.txt'")

    local detail="fs $fs; parents 0711: agent reaches its folder: $reach, lists test_case_path: $list_root, lists tenants: $list_tenants; agent writes in its folder: $agent_writes; file created later by root: agent reads $inherit_read, writes $inherit_write; other tenant denied: $other_denied; before re-apply agent reads mv-ed file: $moved_before, cp-ed file: $copied_before (cp mask: ${mask_cp:-none}); after re-apply: $moved_after / $copied_after, writes both: $write_after"
    if [ "$reach" = yes ] && [ "$list_root" = no ] && [ "$list_tenants" = no ] && [ "$agent_writes" = yes ] &&
        [ "$inherit_read" = yes ] && [ "$inherit_write" = yes ] && [ "$other_denied" = yes ] &&
        [ "$moved_after" = yes ] && [ "$copied_after" = yes ] && [ "$write_after" = yes ]; then
        result A10 PASS "$detail; the exacl crate itself is tested in step 12"
    else
        result A10 FAIL "$detail"
    fi
}

# A22: the web server account: not root, only CAP_NET_BIND_SERVICE, hardened unit.
write_probe_a22() {
    cat >"$WORK/probe_a22.sh" <<'PROBE'
#!/bin/bash
# Runs as the stand-in web server user inside the sandbox of its unit. Args: config logdir tenant secrets
config=$1 logdir=$2 tenant=$3 secrets=$4
denied() { local out; out=$("$@" 2>&1) && return 1; grep -qi 'permission denied' <<<"$out"; }
caps=$(grep '^CapEff' /proc/self/status | awk '{print $2}')
if [ "$(id -u)" -ne 0 ]; then
    echo "A22a PASS runs as $(id -un) (uid $(id -u)), effective capabilities $caps"
else
    echo "A22a FAIL runs as root"
fi
if ! command -v python3 >/dev/null; then
    echo "A22b SKIP python3 missing"
else
    python3 - <<'PY'
import errno, socket
for port in (443, 1023, 1022):
    s = socket.socket()
    try:
        s.bind(("0.0.0.0", port))
        note = "" if port == 443 else " (443 is used by another program)"
        print(f"A22b PASS CAP_NET_BIND_SERVICE: bound 0.0.0.0:{port}{note}")
        break
    except OSError as err:
        if err.errno != errno.EADDRINUSE:
            print(f"A22b FAIL bind to port {port}: {err.strerror}")
            break
    finally:
        s.close()
else:
    print("A22b SKIP ports 443, 1023 and 1022 are all in use")
PY
fi
if cat "$config" >/dev/null 2>&1 && ! (echo x >>"$config") 2>/dev/null; then
    echo "A22c PASS reads config.json (root:group 0640), cannot write it"
else
    echo "A22c FAIL config.json: read or write not as expected"
fi
if echo "log line" >"$logdir/log_test.txt" 2>/dev/null; then
    echo "A22d PASS writes its own log folder (ReadWritePaths)"
else
    echo "A22d FAIL cannot write its log folder"
fi
if denied ls "$tenant" && denied cat "$tenant/testcase.alyvix"; then
    echo "A22e PASS tenant folder: listing and reading denied"
else
    echo "A22e FAIL tenant folder: listing or reading was not denied"
fi
if denied ls "$secrets" && denied cat "$secrets/master.key"; then
    echo "A22f PASS secrets folder (root 0700): listing and reading denied"
else
    echo "A22f FAIL secrets folder: listing or reading was not denied"
fi
PROBE
    chmod 0755 "$WORK/probe_a22.sh"
}

check_a22() {
    if ! systemd_run_usable; then
        result A22 SKIP "systemd-run 235 or newer is needed (--pipe)"
        return
    fi
    local config="$WORK/config/config.json" logdir="$WORK/weblog" tenant="$WORK/tenant" secrets="$WORK/secrets"
    mkdir -p "$WORK/config" "$logdir" "$tenant" "$secrets"
    echo '{"server": {"port": 443}}' >"$config"
    chown root:"$WEB" "$WORK/config" "$config" && chmod 0750 "$WORK/config" && chmod 0640 "$config"
    chown "$WEB:$WEB" "$logdir" && chmod 0750 "$logdir"
    echo '{}' >"$tenant/testcase.alyvix"
    chmod 0700 "$tenant" && setfacl -m "u:$AGENT:rwx,m::rwx" "$tenant" 2>/dev/null
    echo "not a real key" >"$secrets/master.key"
    chmod 0700 "$secrets" && chmod 0600 "$secrets/master.key"
    write_probe_a22
    systemd-run --wait --pipe --quiet --collect \
        -p User="$WEB" -p Group="$WEB" \
        -p AmbientCapabilities=CAP_NET_BIND_SERVICE -p CapabilityBoundingSet=CAP_NET_BIND_SERVICE \
        -p NoNewPrivileges=yes -p ProtectSystem=strict -p ProtectHome=yes -p PrivateTmp=yes \
        -p ReadWritePaths="$logdir" \
        /bin/bash "$WORK/probe_a22.sh" "$config" "$logdir" "$tenant" "$secrets" 2>&1 |
        forward_probe_lines A22
}

# A12: audit records through the netlink multicast group, read by root (the orchestrator).
check_a12() {
    if ! has auditctl; then
        result A12 SKIP "auditctl missing: install auditd and run again"
        return
    fi
    if ! systemctl is-active --quiet auditd; then
        result A12 SKIP "auditd is not running"
        return
    fi
    if ! kernel_at_least 3 16 || ! has python3; then
        result A12 SKIP "kernel 3.16 or newer and python3 are needed"
        return
    fi
    local file="$WORK/secrets_test.enc" out="$WORK/a12.out" err
    echo "ALYVIX_VERIFY=1" >"$file" && chmod 0600 "$file"
    if ! err=$(auditctl -w "$file" -p rwa -k "$AUDIT_KEY" 2>&1); then
        result A12 SKIP "cannot add an audit rule (rules locked with -e 2?): $err"
        return
    fi
    cat >"$WORK/listener.py" <<'PY'
import socket, sys, time
NETLINK_AUDIT = 9
AUDIT_NLGRP_READLOG = 1
s = socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, NETLINK_AUDIT)
s.bind((0, 1 << (AUDIT_NLGRP_READLOG - 1)))
s.settimeout(1.0)
print("READY", flush=True)
deadline = time.monotonic() + float(sys.argv[2])
while time.monotonic() < deadline:
    try:
        data = s.recv(65536)
    except socket.timeout:
        continue
    if sys.argv[1].encode() in data:
        print("FOUND", flush=True)
        sys.exit(0)
print("NOTFOUND", flush=True)
PY
    python3 "$WORK/listener.py" "key=\"$AUDIT_KEY\"" 20 >"$out" 2>&1 &
    local listener=$! waited=0
    while ! grep -q READY "$out" 2>/dev/null && [ $waited -lt 20 ] && kill -0 $listener 2>/dev/null; do
        sleep 1
        waited=$((waited + 1))
    done
    cat "$file" >/dev/null
    wait $listener
    if grep -q FOUND "$out"; then
        result A12 PASS "netlink audit multicast delivered the record of the rule to root (auditd running)"
    else
        result A12 FAIL "no record received: $(tr '\n' ' ' <"$out" | cut -c1-300)"
    fi
    auditctl -W "$file" -p rwa -k "$AUDIT_KEY" >/dev/null 2>&1
}

# A13: /proc with hidepid=invisible hides the agents from each other; root sees everything.
check_a13() {
    if ! kernel_at_least 5 8; then
        result A13 SKIP "kernel $(uname -r): before 5.8 the hidepid options are shared with the system /proc"
        return
    fi
    if ! has unshare; then
        result A13 SKIP "unshare missing (util-linux)"
        return
    fi
    local other_pid mnt out
    runuser -u "$OTHER" -- sleep 120 &
    BACKGROUND_PIDS+=($!)
    disown # cleanup kills it: no "Killed" job notice
    sleep 1
    other_pid=$(pgrep -u "$OTHER" -x sleep | head -n1)
    if [ -z "$other_pid" ]; then
        result A13 SKIP "could not start a process of the second agent user"
        return
    fi
    mnt="$WORK/proc"
    mkdir -m 0755 "$mnt"
    # A second proc instance in a private mount namespace: the system /proc is not touched.
    out=$(unshare --mount --propagation private bash -c '
        mount -t proc -o hidepid=invisible proc "$1" || { echo MOUNT_FAILED; exit 0; }
        test -e "$1/$3" && test -r "$1/net/tcp" && echo ROOT_SEES
        runuser -u "$2" -- test -e "$1/$3" || echo OTHER_HIDDEN
        runuser -u "$2" -- bash -c "test -e \"$1/\$\$\"" && echo OWN_VISIBLE
    ' _ "$mnt" "$AGENT" "$other_pid" 2>&1)
    local detail="agent sees its own process: $(yes_no grep -q OWN_VISIBLE <<<"$out"), the other agent's process is hidden: $(yes_no grep -q OTHER_HIDDEN <<<"$out"), root sees it and net/tcp: $(yes_no grep -q ROOT_SEES <<<"$out")"
    if grep -q MOUNT_FAILED <<<"$out"; then
        result A13 FAIL "mount -t proc -o hidepid=invisible failed: $out"
    elif grep -q OWN_VISIBLE <<<"$out" && grep -q OTHER_HIDDEN <<<"$out" && grep -q ROOT_SEES <<<"$out"; then
        result A13 PASS "$detail"
    else
        result A13 FAIL "$detail"
    fi
}

# A23: the orchestrator (root) finds the process at the other end of a loopback TCP connection.
check_a23() {
    if ! has python3; then
        result A23 SKIP "python3 missing"
        return
    fi
    cat >"$WORK/peer.py" <<'PY'
import hashlib, os, pwd, shutil, socket, subprocess, sys, time

agent = sys.argv[1]
work = sys.argv[2]
uid = pwd.getpwnam(agent).pw_uid

def report(check, status, details):
    print(f"{check} {status} {details}", flush=True)

def hex_port(port):
    return f"{port:04X}"

def socket_owner(local_port, remote_port):
    """uid and inode of the connection 127.0.0.1:local -> 127.0.0.1:remote, from /proc/net/tcp."""
    with open("/proc/net/tcp") as table:
        next(table)
        for line in table:
            fields = line.split()
            local, remote = fields[1], fields[2]
            if local == f"0100007F:{hex_port(local_port)}" and remote == f"0100007F:{hex_port(remote_port)}":
                return int(fields[7]), int(fields[9])
    return None, None

def pid_of_inode(inode):
    target = f"socket:[{inode}]"
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        folder = f"/proc/{entry}/fd"
        try:
            for fd in os.listdir(folder):
                if os.readlink(f"{folder}/{fd}") == target:
                    return int(entry)
        except OSError:
            continue
    return None

def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as source:
        for chunk in iter(lambda: source.read(1 << 16), b""):
            digest.update(chunk)
    return digest.hexdigest()

# Peer lookup: an agent process connects, the "orchestrator" identifies it.
server = socket.socket()
server.bind(("127.0.0.1", 0))
server.listen(1)
port = server.getsockname()[1]
client_code = "import os, socket, sys, time; s = socket.create_connection(('127.0.0.1', int(sys.argv[1]))); s.sendall(f'{os.getpid()}\\n'.encode()); time.sleep(10)"
client = subprocess.Popen(["runuser", "-u", agent, "--", sys.executable, "-c", client_code, str(port)])
server.settimeout(30)
try:
    connection, address = server.accept()
    claimed = int(connection.makefile().readline().strip() or -1)
    owner_uid, inode = socket_owner(address[1], port)
    pid = pid_of_inode(inode) if inode else None
    exe = os.readlink(f"/proc/{pid}/exe") if pid else ""
    detail = f"socket uid {owner_uid} (agent uid {uid}), inode {inode}, pid {pid} (claimed {claimed}), exe {exe}"
    if owner_uid == uid and pid == claimed and exe:
        report("A23", "PASS", detail)
    else:
        report("A23", "FAIL", detail)
    connection.close()
except socket.timeout:
    report("A23", "FAIL", "the agent process did not connect within 30 s")
finally:
    client.kill()
    server.close()

# /proc/<pid>/exe is the running file, even after its path was replaced.
program = os.path.join(work, "agentbin")
shutil.copy2("/bin/sleep", program)
os.chmod(program, 0o755)
original = sha256(program)
process = subprocess.Popen(["runuser", "-u", agent, "--", program, "30"])
time.sleep(1)
running = None
for entry in os.listdir("/proc"):
    if entry.isdigit():
        try:
            if os.stat(f"/proc/{entry}").st_uid == uid and os.readlink(f"/proc/{entry}/exe").startswith(program):
                running = int(entry)
                break
        except OSError:
            continue
if running is None:
    report("A23b", "SKIP", "a copy of /bin/sleep did not run under another name (multi-call coreutils?)")
else:
    replacement = program + ".new"
    shutil.copy2("/bin/true", replacement)
    os.replace(replacement, program)
    link = os.readlink(f"/proc/{running}/exe")
    same = sha256(f"/proc/{running}/exe") == original
    replaced = sha256(program) != original
    detail = f"after replacing the path: /proc/{running}/exe -> {link!r}, hash of /proc/pid/exe equals the original: {same}, file at the path changed: {replaced}"
    report("A23b", "PASS" if same and replaced else "FAIL", detail)
process.kill()
PY
    python3 "$WORK/peer.py" "$AGENT" "$WORK" 2>&1 | forward_probe_lines A23
}

# A26: the RDP link to xrdp must be TLS (IronRDP never offers standard RDP security).
check_a26() {
    local ini=/etc/xrdp/xrdp.ini
    if [ ! -r "$ini" ]; then
        result A26 SKIP "$ini not found: is xrdp installed?"
        return
    fi
    local layer cert key
    layer=$(sed -n 's/^[[:space:]]*security_layer[[:space:]]*=[[:space:]]*//p' "$ini" | tail -n1 | tr -d '[:space:]')
    cert=$(sed -n 's/^[[:space:]]*certificate[[:space:]]*=[[:space:]]*//p' "$ini" | tail -n1 | tr -d '[:space:]')
    key=$(sed -n 's/^[[:space:]]*key_file[[:space:]]*=[[:space:]]*//p' "$ini" | tail -n1 | tr -d '[:space:]')
    # Empty certificate/key_file means xrdp's defaults.
    cert=${cert:-/etc/xrdp/cert.pem}
    key=${key:-/etc/xrdp/key.pem}
    local detail="security_layer=${layer:-negotiate (default)}, certificate $cert exists: $(yes_no test -r "$cert"), key $key exists: $(yes_no test -r "$key")"
    case "${layer:-negotiate}" in
    rdp) result A26 FAIL "$detail: xrdp offers only standard RDP security, the keeper would not connect; set security_layer=tls" ;;
    tls | negotiate)
        if [ -r "$cert" ] && [ -r "$key" ]; then
            result A26 PASS "$detail; IronRDP offers only TLS/CredSSP, so xrdp must pick TLS"
        else
            result A26 FAIL "$detail: without certificate and key xrdp cannot do TLS"
        fi
        ;;
    *) result A26 INFO "$detail: unknown value" ;;
    esac
}

check_a15() {
    local folder python
    folder=${PYTHON_HOME:-$(config_value system.python_home)}
    [ -z "$folder" ] && folder=$(config_value server.python_home)
    # Same rule as the server: <python_home>/python3, or /usr/bin/python3 when empty.
    if [ -n "$folder" ]; then python="${folder%/}/python3"; else python=/usr/bin/python3; fi
    if [ ! -x "$python" ]; then
        result A15 SKIP "Python not found ($python): set PYTHON_HOME"
        return
    fi
    # As an agent account, so that only what every user sees in that Python counts.
    runuser -u "$AGENT" -- "$python" -s "$SCRIPT_DIR/verify_agent.py" 2>&1 | forward_probe_lines A15
}

# --- main ------------------------------------------------------------------------------------

if [ "$(id -u)" -ne 0 ]; then
    echo "Run this script as root."
    exit 1
fi
if ! has runuser || ! has useradd; then
    echo "runuser and useradd are needed."
    exit 1
fi

trap cleanup EXIT
trap 'exit 130' INT TERM
: >"$REPORT"
result HOST INFO "$(hostname), $(. /etc/os-release 2>/dev/null && echo "$PRETTY_NAME"), kernel $(uname -r), $(systemctl --version 2>/dev/null | head -n1)"

remove_leftovers
create_user "$AGENT" home || exit 1
create_user "$OTHER" home || exit 1
create_user "$WEB" system || exit 1

# Next to test_case_path, so that A10 runs on the same file system as the tenant folders.
test_case_path=$(config_value system.test_case_path)
base=/var/tmp
if [ -n "$test_case_path" ] && [ -d "$test_case_path" ]; then
    base=$(dirname "$test_case_path")
else
    result A10 INFO "system.test_case_path not found in $CONFIG_FILE: testing on /var/tmp"
fi
rm -rf -- "$base"/AlyvixVerify.*
TOP=$(mktemp -d "$base/AlyvixVerify.XXXXXX")
WORK=$(mktemp -d /var/lib/AlyvixVerify.XXXXXX)
chmod 0755 "$WORK"
if ! as_user "$AGENT" test -x "$base"; then
    result A10 INFO "$base is not traversable by other users: the agents could not reach test_case_path either"
fi
# The agent Python check runs as the agent user and must read the script.
if ! as_user "$AGENT" test -r "$SCRIPT_DIR/verify_agent.py"; then
    cp "$SCRIPT_DIR/verify_agent.py" "$WORK/verify_agent.py" && chmod 0644 "$WORK/verify_agent.py"
    SCRIPT_DIR_AGENT="$WORK"
else
    SCRIPT_DIR_AGENT="$SCRIPT_DIR"
fi

check_a10
check_a22
check_a12
check_a13
check_a23
check_a26
SCRIPT_DIR="$SCRIPT_DIR_AGENT" check_a15
