# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

"""Checks A15 and A20 of the security assumptions with the Python of the Alyvix agent.

Started by verify_windows.ps1 and verify_linux.sh with the interpreter of `system.python_home`.
Prints one line per check: "<id> PASS|FAIL|SKIP|INFO <details>". Everything it creates lives in a
temporary folder that is removed at the end.

What it stands in for:
- a test CA plays the internal CA of the orchestrator;
- a gevent WSGIServer with a CA-signed certificate plays the agent's HTTPS server, which requires a
  client certificate and hands the caller's common name to the application;
- requests plays both the agent calling the orchestrator (verify=<CA file>, IP SAN 127.0.0.1) and
  the web server / orchestrator calling the agent (client certificate).
"""

from __future__ import annotations

import datetime
import ipaddress
import re
import subprocess
import sys
import tempfile
from pathlib import Path

# The agent's HTTPS server: gevent WSGIServer, client certificate required, peer CN in the environ.
SERVER_CODE = r"""
import ssl
import sys
from gevent.pywsgi import WSGIHandler, WSGIServer

class PeerHandler(WSGIHandler):
    def get_environ(self):
        environ = super().get_environ()
        cert = self.socket.getpeercert() if hasattr(self.socket, "getpeercert") else None
        name = ""
        for rdn in (cert or {}).get("subject", ()):
            for key, value in rdn:
                if key == "commonName":
                    name = value
        environ["alyvix.peer_cn"] = name
        return environ

def app(environ, start_response):
    start_response("200 OK", [("Content-Type", "text/plain")])
    return [environ.get("alyvix.peer_cn", "").encode()]

key_file, cert_file, ca_file = sys.argv[1:4]
context = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH, cafile=ca_file)
context.load_cert_chain(cert_file, key_file)
context.verify_mode = ssl.CERT_REQUIRED
server = WSGIServer(("127.0.0.1", 0), app, ssl_context=context, handler_class=PeerHandler, log=None)
server.start()
print(server.server_port, flush=True)
server.serve_forever()
"""

# Hard-coded folders shared by every user of the machine.
# gettempdir() is /tmp on Linux: names built on it are guessable by other users (mkdtemp/mkstemp are not).
SHARED_FOLDER = re.compile(r"ProgramData|PROGRAMDATA|ALLUSERSPROFILE|Users\\\\Public|['\"]/tmp|['\"]/var/tmp|/dev/shm|\bgettempdir\b")
TEMPFILE_USE = re.compile(r"\btempfile\.")


def report(check: str, status: str, details: str) -> None:
    print(f"{check:<5} {status:<5} {details}", flush=True)


class Pki:
    """A test CA and the certificates it issues, written as PEM files in one folder."""

    def __init__(self, folder: Path, name: str) -> None:
        from cryptography import x509
        from cryptography.hazmat.primitives import hashes
        from cryptography.hazmat.primitives.asymmetric import ec
        from cryptography.x509.oid import NameOID

        self.folder = folder
        self.name = name
        self.key = ec.generate_private_key(ec.SECP256R1())
        subject = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, name)])
        now = datetime.datetime.now(datetime.timezone.utc)
        self.cert = (
            x509.CertificateBuilder()
            .subject_name(subject)
            .issuer_name(subject)
            .public_key(self.key.public_key())
            .serial_number(x509.random_serial_number())
            .not_valid_before(now - datetime.timedelta(minutes=5))
            .not_valid_after(now + datetime.timedelta(days=1))
            .add_extension(x509.BasicConstraints(ca=True, path_length=0), critical=True)
            .add_extension(
                x509.KeyUsage(
                    digital_signature=True, content_commitment=False, key_encipherment=False,
                    data_encipherment=False, key_agreement=False, key_cert_sign=True, crl_sign=True,
                    encipher_only=False, decipher_only=False,
                ),
                critical=True,
            )
            .add_extension(x509.SubjectKeyIdentifier.from_public_key(self.key.public_key()), critical=False)
            .sign(self.key, hashes.SHA256())
        )
        self.ca_file = self._write(f"{name}.crt", self.cert, None)

    def _write(self, file_name: str, cert, key) -> Path:  # type: ignore[no-untyped-def]
        from cryptography.hazmat.primitives import serialization

        path = self.folder / file_name
        path.write_bytes(cert.public_bytes(serialization.Encoding.PEM))
        if key is not None:
            path.with_suffix(".key").write_bytes(
                key.private_bytes(
                    serialization.Encoding.PEM,
                    serialization.PrivateFormat.PKCS8,
                    serialization.NoEncryption(),
                )
            )
        return path

    def issue(self, common_name: str, server: bool) -> tuple[Path, Path]:
        """Leaf certificate: server (SAN 127.0.0.1 and localhost) or client (clientAuth)."""
        from cryptography import x509
        from cryptography.hazmat.primitives import hashes
        from cryptography.hazmat.primitives.asymmetric import ec
        from cryptography.x509.oid import ExtendedKeyUsageOID, NameOID

        key = ec.generate_private_key(ec.SECP256R1())
        now = datetime.datetime.now(datetime.timezone.utc)
        builder = (
            x509.CertificateBuilder()
            .subject_name(x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, common_name)]))
            .issuer_name(self.cert.subject)
            .public_key(key.public_key())
            .serial_number(x509.random_serial_number())
            .not_valid_before(now - datetime.timedelta(minutes=5))
            .not_valid_after(now + datetime.timedelta(days=1))
            .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
            .add_extension(
                x509.AuthorityKeyIdentifier.from_issuer_public_key(self.key.public_key()), critical=False
            )
        )
        if server:
            builder = builder.add_extension(
                x509.SubjectAlternativeName(
                    [x509.DNSName("localhost"), x509.IPAddress(ipaddress.ip_address("127.0.0.1"))]
                ),
                critical=False,
            ).add_extension(x509.ExtendedKeyUsage([ExtendedKeyUsageOID.SERVER_AUTH]), critical=False)
        else:
            builder = builder.add_extension(
                x509.ExtendedKeyUsage([ExtendedKeyUsageOID.CLIENT_AUTH]), critical=False
            )
        cert = builder.sign(self.key, hashes.SHA256())
        cert_file = self._write(f"{self.name}-{common_name}.crt", cert, key)
        return cert_file, cert_file.with_suffix(".key")


def fetch(url: str, ca_file: Path, client: tuple[Path, Path] | None) -> str:
    """GET that verifies the server with the given CA file, optionally with a client certificate."""
    import requests

    cert = (str(client[0]), str(client[1])) if client else None
    response = requests.get(url, verify=str(ca_file), cert=cert, timeout=10)
    response.raise_for_status()
    return response.text


def refused(url: str, ca_file: Path, client: tuple[Path, Path] | None) -> str | None:
    """None when the request was refused (what the check wants), else the body it got."""
    try:
        return fetch(url, ca_file, client)
    except Exception:  # any TLS or connection error means "refused" here
        return None


def check_tls(folder: Path) -> None:
    try:
        import cryptography
        import gevent
        import requests
        import urllib3
    except ImportError as err:
        for check in ("A15a", "A15b", "A20"):
            report(check, "SKIP", f"module missing in this Python: {err.name}")
        return
    report(
        "A15",
        "INFO",
        f"python {sys.version.split()[0]}, requests {requests.__version__}, urllib3 {urllib3.__version__}, "
        f"gevent {gevent.__version__}, cryptography {cryptography.__version__}",
    )

    internal = Pki(folder, "internal-ca")
    other = Pki(folder, "other-ca")
    server_cert, server_key = internal.issue("agent", server=True)
    web_client = internal.issue("alyvix-web-server", server=False)
    foreign_client = other.issue("alyvix-web-server", server=False)

    server = subprocess.Popen(
        [sys.executable, "-c", SERVER_CODE, str(server_key), str(server_cert), str(internal.ca_file)],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    try:
        port = (server.stdout.readline() if server.stdout else "").strip()
        if not port.isdigit():
            report("A15b", "FAIL", "gevent WSGIServer did not start with ssl_context, a CA-signed certificate and CERT_REQUIRED")
            report("A15a", "SKIP", "no server to test against")
            report("A20", "SKIP", "no server to test against")
            return
        url = f"https://127.0.0.1:{port}/"
        try:
            body = fetch(url, internal.ca_file, web_client)
        except Exception as err:  # every client error is a finding here, so it is reported
            report("A15b", "FAIL", f"TLS request with a valid client certificate failed: {type(err).__name__}: {err}")
            report("A15a", "SKIP", "see A15b")
            report("A20", "SKIP", "see A15b")
            return
        report("A15b", "PASS", "gevent WSGIServer serves a CA-signed EC certificate made by cryptography, with ssl_context")

        wrong_ca = refused(url, other.ca_file, web_client)
        if wrong_ca is None:
            report("A15a", "PASS", "requests verifies the server with verify=<CA file> on https://127.0.0.1 (IP SAN), and refuses a server of another CA")
        else:
            report("A15a", "FAIL", "requests accepted a server certificate signed by another CA")

        without_cert = refused(url, internal.ca_file, None)
        foreign_cert = refused(url, internal.ca_file, foreign_client)
        details = (
            f"peer CN seen by the application: {body!r}; no client certificate refused: {without_cert is None}; "
            f"client certificate of another CA refused: {foreign_cert is None}"
        )
        if body == "alyvix-web-server" and without_cert is None and foreign_cert is None:
            report("A20", "PASS", details)
        else:
            report("A20", "FAIL", details)
    finally:
        server.kill()
        server.wait(timeout=10)


def check_shared_folders() -> None:
    import importlib.util

    spec = importlib.util.find_spec("alyvix")
    if spec is None or not spec.submodule_search_locations:
        report("A15c", "SKIP", "the alyvix package is not installed in this Python")
        return
    package = Path(next(iter(spec.submodule_search_locations)))
    shared: list[str] = []
    temp_uses = 0
    for source in sorted(package.rglob("*.py")):
        try:
            lines = source.read_text(encoding="utf-8", errors="replace").splitlines()
        except OSError:
            continue
        for number, line in enumerate(lines, start=1):
            if line.lstrip().startswith("#"):
                continue
            if SHARED_FOLDER.search(line):
                shared.append(f"{source.relative_to(package)}:{number}")
            if TEMPFILE_USE.search(line):
                temp_uses += 1
    temp_note = f"tempfile used {temp_uses} times (unique private files, fine unless the name is fixed)"
    if shared:
        listed = ", ".join(shared[:15]) + (" ..." if len(shared) > 15 else "")
        report("A15c", "FAIL", f"hard-coded shared folders in {package}: {listed}; {temp_note}")
    else:
        report("A15c", "PASS", f"no hard-coded shared folder in {package}; {temp_note}")


def main() -> None:
    with tempfile.TemporaryDirectory(prefix="AlyvixVerify.") as name:
        try:
            check_tls(Path(name))
        except Exception as err:  # keep going: A15c does not depend on the TLS checks
            report("A15b", "FAIL", f"unexpected error: {type(err).__name__}: {err}")
    check_shared_folders()


if __name__ == "__main__":
    main()
