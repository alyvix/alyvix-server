# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

"""Alyvix agent: runs the test cases inside the desktop of one Alyvix account.

The Alyvix Orchestrator starts this program at the logon of the account (Windows logon task,
Linux XDG autostart entry) with:

    alyvix_client.py --orchestrator-port 7443 --ca-cert <internal CA> --log-level error

Security model (see SECURITY.md of Alyvix Server):
- No configuration file is read and no secret is on the command line.
- At every start a new self-signed certificate is created in the private folder of the account;
  its SHA-256 is registered with the orchestrator, which then accepts only that certificate.
- The HTTPS server of the agent requires a client certificate signed by the internal CA and allows
  each route by the certificate's common name: every route to the orchestrator, only stop, break
  and screenshot to the web server.
- The orchestrator is verified with the internal CA. It identifies the agent by the OS account
  that owns the connection, so the agent never says who it is.
- On Windows the orchestrator also asks for the proof of the account: the text of a file that only
  this account reads, in the folder `proofs` of the data folder. Its answer 401 names the file.
- Only one copy runs per account: a second logon finds the lock file taken and exits.
"""

from gevent import monkey

monkey.patch_all(thread=False)  # threads stay real threads: the robot loop runs in one

import argparse
import base64
import datetime
import getpass
import hashlib
import ipaddress
import json
import os
import re
import ssl
import sys
import threading
import time
import traceback
from enum import Enum
from pathlib import Path
from socket import gethostname

import cv2
import numpy as np
import requests
from flask import Flask, request
from gevent.pywsgi import WSGIHandler, WSGIServer

from alyvix.core.contouring import ContouringManager
from alyvix.core.utilities import common
from alyvix.core.utilities.parser import ParserManager
from alyvix.tools.alyvixserver import AlyvixServerManager
from alyvix.tools.crypto import CryptoManager
from alyvix.tools.library import LibraryManager
from alyvix.tools.screen import ScreenManager

ORCHESTRATOR_ROLE = "alyvix-orchestrator"
WEB_SERVER_ROLE = "alyvix-web-server"
FIRST_PORT = 5000
REQUEST_TIMEOUT = 60
CERTIFICATE_DAYS = 365


class ErrorLevel(Enum):
    OFF = 1
    DEBUG = 2
    ERROR = 3


def parse_arguments():
    parser = argparse.ArgumentParser(description="Alyvix agent")
    parser.add_argument("--orchestrator-port", type=int, required=True, help="port of the Alyvix Orchestrator on 127.0.0.1")
    parser.add_argument("--ca-cert", required=True, help="certificate of the internal CA of the orchestrator")
    parser.add_argument("--log-level", default="error", choices=["off", "error", "debug"])
    return parser.parse_args()


# --- the account ------------------------------------------------------------------------------


def account_names():
    """(domain, username) of this process; only informative, the orchestrator asks the OS."""
    username = getpass.getuser()
    domain = os.environ.get("USERDOMAIN", "") if os.name == "nt" else ""
    return domain, username


def private_folder():
    """A folder only this account can use: %LOCALAPPDATA%\\Alyvix\\agent, or $XDG_STATE_HOME/alyvix."""
    if os.name == "nt":
        base = os.environ.get("LOCALAPPDATA") or os.path.join(os.path.expanduser("~"), "AppData", "Local")
        folder = Path(base) / "Alyvix" / "agent"
    else:
        base = os.environ.get("XDG_STATE_HOME") or os.path.join(os.path.expanduser("~"), ".local", "state")
        folder = Path(base) / "alyvix"
    folder.mkdir(parents=True, exist_ok=True)
    if os.name != "nt":
        os.chmod(folder, 0o700)
    return folder


def lock_path():
    if os.name != "nt" and os.environ.get("XDG_RUNTIME_DIR"):
        return Path(os.environ["XDG_RUNTIME_DIR"]) / "alyvix-client.lock"
    return private_folder() / "alyvix-client.lock"


def acquire_single_instance():
    """Hold an exclusive lock for the life of this process.

    The OS releases the lock when the process exits, also after a crash, so the next logon can
    start the agent again. A logon while this copy runs exits at once.
    """
    path = lock_path()
    lock_file = open(path, "a+", encoding="utf-8")
    try:
        if os.name == "nt":
            import msvcrt

            lock_file.seek(0)
            msvcrt.locking(lock_file.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        print("alyvix_client is already running for this account; this copy exits.", flush=True)
        lock_file.close()
        raise SystemExit(0)
    lock_file.seek(0)
    lock_file.truncate()
    lock_file.write(f"{os.getpid()}\n")
    lock_file.flush()
    return lock_file


# --- certificate ------------------------------------------------------------------------------


def create_certificate(folder):
    """A new EC certificate for 127.0.0.1, its key, and the SHA-256 of its DER encoding."""
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import ec
    from cryptography.x509.oid import NameOID

    key = ec.generate_private_key(ec.SECP256R1())
    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "alyvix-agent")])
    now = datetime.datetime.now(datetime.timezone.utc)
    certificate = (
        x509.CertificateBuilder()
        .subject_name(name)
        .issuer_name(name)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(minutes=5))
        .not_valid_after(now + datetime.timedelta(days=CERTIFICATE_DAYS))
        .add_extension(
            x509.SubjectAlternativeName([x509.IPAddress(ipaddress.ip_address("127.0.0.1")), x509.DNSName("localhost")]),
            critical=False,
        )
        .sign(key, hashes.SHA256())
    )
    certificate_file = folder / "agent.crt"
    key_file = folder / "agent.key"
    for path, content in (
        (key_file, key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption())),
        (certificate_file, certificate.public_bytes(serialization.Encoding.PEM)),
    ):
        descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(descriptor, "wb") as file:
            file.write(content)
    fingerprint = hashlib.sha256(certificate.public_bytes(serialization.Encoding.DER)).hexdigest()
    return certificate_file, key_file, fingerprint


# --- state ------------------------------------------------------------------------------------

arguments = parse_arguments()
_instance_lock = acquire_single_instance()
DOMAIN, USERNAME = account_names()
if os.name != "nt":
    # The Alyvix library reads these variables, which only Windows sets.
    os.environ.setdefault("userdomain", DOMAIN)
    os.environ.setdefault("username", USERNAME)
PRIVATE_FOLDER = private_folder()
CA_CERT = arguments.ca_cert
ORCHESTRATOR_ADDRESS = f"127.0.0.1:{arguments.orchestrator_port}"
ORCHESTRATOR = f"https://{ORCHESTRATOR_ADDRESS}"
# The internal CA is <data folder>/certs/internal/ca.crt; the proofs are in <data folder>/proofs.
PROOF_FOLDER = Path(CA_CERT).resolve().parents[2] / "proofs"
PROOF_USER = "alyvix"
# The proof of this account, once the orchestrator asked for it.
proof = None
error_level = {"off": ErrorLevel.OFF, "debug": ErrorLevel.DEBUG}.get(arguments.log_level, ErrorLevel.ERROR)

run_data = {}
run = False
semaphore = "green"
test_case_name = None
test_case_id = None
lock = threading.Lock()


# --- requests to the orchestrator ---------------------------------------------------------------


def read_proof(response):
    """True when the answer asked for the proof of this account and its file was read."""
    global proof
    name = response.headers.get("alyvix-proof-file", "")
    # The name is the identifier of this account, never a path.
    if response.status_code != 401 or re.fullmatch(r"S-1-[0-9-]+", name) is None:
        return False
    proof = (PROOF_FOLDER / name).read_text(encoding="ascii").strip()
    return True


def ask_orchestrator(method, path, body=None):
    """One request to the orchestrator; it goes a second time when the proof was asked for."""
    for attempt in range(2):
        response = requests.request(
            method,
            ORCHESTRATOR + path,
            json=body,
            auth=(PROOF_USER, proof) if proof else None,
            timeout=REQUEST_TIMEOUT,
            verify=CA_CERT,
        )
        if attempt == 1 or not read_proof(response):
            break
    return response


def orchestrator_with_proof():
    """The address of the orchestrator for a request that the Alyvix library sends itself."""
    # The request that does nothing makes sure that the proof is the one of this moment.
    ask_orchestrator("GET", "/agent/v1/ready")
    if not proof:
        return ORCHESTRATOR
    return f"https://{PROOF_USER}:{proof}@{ORCHESTRATOR_ADDRESS}"


# --- logging ----------------------------------------------------------------------------------


def send_log(message_dict):
    try:
        response = ask_orchestrator("POST", "/agent/v1/log", message_dict)
        if response.status_code != 200:
            write_log(message_dict)
    except Exception:
        write_log(message_dict)


def log_debug(message=None, extra_dict=None):
    if error_level != ErrorLevel.DEBUG:
        return
    frame = sys._getframe(1)
    stack_message = {
        "date": datetime.datetime.now().strftime("%Y-%m-%d %H:%M:%S"),
        "message": message or "debug",
        "log_level": ErrorLevel.DEBUG.name,
        "line_number": frame.f_lineno,
        "line_text": None,
        "function_name": frame.f_code.co_name,
        "class_name": type(frame.f_locals.get("self")).__name__ if "self" in frame.f_locals else None,
        "filename": frame.f_code.co_filename,
    }
    send_log({**stack_message, **(extra_dict or {})})


def log_error(exception, extra_dict=None):
    if error_level == ErrorLevel.OFF:
        return
    ex_type, ex_value, ex_traceback = sys.exc_info()
    class_name = "unknown"
    try:
        class_name = ex_traceback.tb_frame.f_locals["self"].__class__.__name__
    except Exception:
        pass
    trace = traceback.extract_tb(ex_traceback) if ex_traceback else []
    first = trace[0] if trace else None
    error = {
        "date": datetime.datetime.now().strftime("%Y-%m-%d %H:%M:%S"),
        "message": str(ex_value if ex_value is not None else exception),
        "log_level": ErrorLevel.ERROR.name,
        "line_number": first.lineno if first else None,
        "line_text": first.line if first else None,
        "function_name": first.name if first else None,
        "class_name": class_name,
        "exception_type": str(ex_type),
        "filename": first.filename if first else None,
    }
    send_log({**error, **(extra_dict or {})})


def write_log(message_dict):
    """Fallback when the orchestrator cannot be reached: a file in the account's own folder."""
    try:
        log_name = PRIVATE_FOLDER / (datetime.datetime.now().strftime("%Y%m%d") + "_AlyvixAgent.log")
        line = ", ".join(f"{key}:{value}" for key, value in message_dict.items())
        with open(log_name, "a", encoding="utf-8") as file_object:
            file_object.write(line + os.linesep)
    except Exception:
        print(message_dict)


# --- the robot loop ---------------------------------------------------------------------------


def split_engine_arguments(engine_arguments):
    """The `-a` arguments of the test case, split as the command line of Alyvix does."""
    engine_arguments = engine_arguments.replace("\\'", "<alyvix_escp_quote>")
    if engine_arguments.count("'") % 2 != 0:
        raise ValueError("odd single quotes in the test case arguments")
    for quoted in re.findall(r"'[^'][^\\']*'", engine_arguments, re.IGNORECASE | re.UNICODE):
        engine_arguments = engine_arguments.replace(quoted, quoted.replace(" ", "<alyvix_repl_space>"))
    engine_arguments = engine_arguments.replace("'", "").split(" ")
    return [
        argument.replace("<alyvix_repl_space>", " ").replace("<alyvix_escp_quote>", "'") for argument in engine_arguments
    ]


def draw_definition(lm, object_name):
    """The screenshot of an object's definition with its boxes, as JPEG."""
    object_definition = lm.build_objects_for_ide(object_name)
    image = np.frombuffer(base64.b64decode(object_definition["screen"]), dtype=np.uint8)
    image = cv2.imdecode(image, cv2.IMREAD_COLOR)
    overlay = image.copy()
    colors = {0: ((0, 0, 255), (255, 0, 255)), 1: ((0, 149, 0), (0, 188, 0)), 2: ((255, 0, 0), (255, 114, 0))}
    for box in object_definition["boxes"]:
        x1, y1 = box["x"], box["y"]
        x2, y2 = box["x"] + box["w"], box["y"] + box["h"]
        roi_x1, roi_y1 = box["roi_x"], box["roi_y"]
        roi_x2, roi_y2 = box["roi_x"] + box["roi_w"], box["roi_y"] + box["roi_h"]
        color_stroke, color_fill = colors.get(box["group"], colors[0])
        cv2.rectangle(overlay, (x1, y1), (x2, y2), color_fill, -1)
        cv2.addWeighted(overlay[y1:y2, x1:x2], 0.5, image[y1:y2, x1:x2], 0.5, 0, image[y1:y2, x1:x2])
        cv2.rectangle(image, (x1, y1), (x2, y2), color_stroke, 1)
        if box["is_main"] is False:
            cv2.rectangle(overlay, (roi_x1, roi_y1), (roi_x2, roi_y2), color_fill, -1)
            cv2.addWeighted(
                overlay[roi_y1:roi_y2, roi_x1:roi_x2], 0.2, image[roi_y1:roi_y2, roi_x1:roi_x2], 0.8, 0,
                image[roi_y1:roi_y2, roi_x1:roi_x2],
            )
            cv2.rectangle(image, (roi_x1, roi_y1), (roi_x2, roi_y2), color_stroke, 1)
    return cv2.imencode(".jpg", image, [int(cv2.IMWRITE_JPEG_QUALITY), 30])[1]


def reset_run_state():
    global run, test_case_id, test_case_name, semaphore
    with lock:
        common.break_flag = False
        common.stop_flag = False
        common.robot_is_running_flag = False
        common.is_in_fail_or_stop_section = False
        run = False
        test_case_id = None
        test_case_name = None
        semaphore = "green"


def run_one_test_case(data):
    """Run the test case of `run_api` and post its measures to the orchestrator."""
    global test_case_name, test_case_id, semaphore

    fname = os.path.join(data["testcase_path"], data["testcase_filename"])
    engine_arguments_text = data["testcase_arguments"] or ""
    pkey = data["private_key"]
    with lock:
        test_case_name = data["testcase_name"]
        test_case_id = data["testcase_id"]
    current_test_case_id = data["testcase_id"]
    screenshot_compression = data["screenshot_compression"]
    testcase_waiting_period = data["testcase_waiting_period"]
    all_annotation_images = data["all_annotation_images"]

    engine_arguments = split_engine_arguments(engine_arguments_text) if engine_arguments_text else []
    cli_map = {f"arg{index}": value for index, value in enumerate(engine_arguments, start=1)}

    cipher_key = cipher_iv = None
    if pkey is not None:
        cm = CryptoManager()
        cm.create_key(pkey)
        cipher_key = cm.get_key()
        cipher_iv = cm.get_iv()

    lm = LibraryManager()
    fname = lm.get_correct_filename(fname)
    filename_no_extension = os.path.splitext(os.path.basename(fname))[0]
    invalid = [char for char in filename_no_extension if char in [str(c) for c in lm.get_invalid_filename_chars()]]
    if invalid:
        print(f"Invalid file name ({filename_no_extension}), the following characters are not valid: {' '.join(invalid)}")
        return
    if not os.path.isfile(fname):
        print(fname + " does NOT exist")
        return
    lm.load_file(fname)
    library_json = lm.get_json()
    library_json["maps"] = lm.get_map()
    library_json["maps"]["cli"] = cli_map

    start_time = time.time()
    date_from_ts = datetime.datetime.fromtimestamp(start_time)
    millis = date_from_ts.strftime("%f")[:-3]
    date_formatted = date_from_ts.strftime("%Y%m%d_%H%M%S") + "_" + millis + "_UTC" + time.strftime("%z")
    print(date_from_ts.strftime("%Y/%m/%d %H:%M:%S") + "." + millis + ": " + filename_no_extension + " starts")

    code = gethostname() + "_" + USERNAME + "_" + test_case_name + "_" + date_formatted
    chunk = {"host": gethostname(), "user": USERNAME, "test_case_filename": filename_no_extension, "code": code,
             "test_case_name": test_case_name}
    t_start = time.time()
    pm = ParserManager(library_json=library_json, chunk=chunk, engine_arguments=engine_arguments, verbose=2,
                       output_mode="alyvix", cipher_key=cipher_key, cipher_iv=cipher_iv)
    pm.execute_script()
    performances = pm.get_unique_flattern_performances()

    with lock:
        interrupted = common.break_flag or common.stop_flag
    if not interrupted:
        sys_exit = 0
        failed_objects = []
        not_executed_cnt = 0
        for perf in performances:
            if perf["exit"] == "not_executed":
                not_executed_cnt += 1
                continue
            warning_s = lm.get_warning_thresholds(perf["object_name"])
            critical_s = lm.get_critical_thresholds(perf["object_name"])
            if perf["performance_ms"] != -1 and lm.measure_is_enable(perf["object_name"]) is True:
                if warning_s is not None and perf["state"] == 1 and sys_exit < 1:
                    sys_exit = 1
                if critical_s is not None and perf["state"] == 2 and sys_exit < 2:
                    sys_exit = 2
            elif perf["performance_ms"] == -1 and lm.break_is_enable(perf["object_name"]) is True:
                failed_objects.append(perf["performance_name"])
                sys_exit = 2
        t_end = time.time() - t_start
        exit_value = "true"
        if not_executed_cnt == len(performances):
            sys_exit = 2
        if sys_exit > 1:
            exit_value = "false"

        for perf in performances:
            if exit_value == "true":
                perf["screenshot"] = None
                perf["definition"] = None
                if not all_annotation_images:
                    perf["annotation"] = None
                elif perf["annotation"] is not None:
                    perf["annotation"] = cv2.imencode(".jpg", perf["annotation"], [int(cv2.IMWRITE_JPEG_QUALITY), 30])[1]
            elif perf["annotation"] is not None:
                perf["annotation"] = cv2.imencode(".jpg", perf["annotation"], [int(cv2.IMWRITE_JPEG_QUALITY), 30])[1]
                perf["definition"] = draw_definition(lm, perf["object_name"])

        test_case_common = {
            "test_case_filename": filename_no_extension,
            "test_case_name": test_case_name,
            "test_case_duration_ms": int(t_end * 1000),
            "test_case_start_ns": int(t_start * 1000 * 1000 * 1000),
            "test_case_arguments": engine_arguments_text or None,
            "test_case_exit": exit_value,
            "test_case_state": sys_exit,
            "screenshot_recording": True,
            "screenshot_compression": screenshot_compression,
            # The orchestrator replaces both with the identity it got from the OS.
            "user_id": data["user_id"],
            "tenant_id": data["tenant_id"],
        }
        AlyvixServerManager().publish_message_v2(
            orchestrator_with_proof() + "/agent/v1/performances/" + str(current_test_case_id),
            objects=performances,
            start_time=start_time,
            filename=filename_no_extension,
            test_case_common=test_case_common,
            verify=CA_CERT,
        )

    with lock:
        semaphore = "green"
    waited = time.time()
    while time.time() - waited < testcase_waiting_period:
        time.sleep(1)
        with lock:
            if common.break_flag or common.stop_flag:
                break


def alyvix_robot_f():
    while True:
        try:
            with lock:
                run_script = run
                busy = common.robot_is_running_flag
                common.is_from_server = True
                data = dict(run_data)
            if run_script and not busy:
                with lock:
                    common.robot_is_running_flag = True
                try:
                    run_one_test_case(data)
                finally:
                    reset_run_state()
        except Exception as error:
            reset_run_state()
            log_error(error, {"domain": DOMAIN, "username": USERNAME})
        time.sleep(1)


# --- HTTPS server -----------------------------------------------------------------------------


class PeerHandler(WSGIHandler):
    """Gives the application the common name of the caller's client certificate."""

    def get_environ(self):
        environ = super().get_environ()
        certificate = self.socket.getpeercert() if hasattr(self.socket, "getpeercert") else None
        name = ""
        for rdn in (certificate or {}).get("subject", ()):
            for key, value in rdn:
                if key == "commonName":
                    name = value
        environ["alyvix.peer_role"] = name
        return environ


app = Flask(__name__)


def allowed(*roles):
    """The caller's role, from its client certificate, must be one of `roles`."""
    return request.environ.get("alyvix.peer_role") in roles


def json_answer(body, status=200):
    return json.dumps(body), status, {"Content-Type": "application/json"}


FORBIDDEN = json_answer({"success": False, "error": "forbidden"}, 403)


@app.route("/", methods=["GET"])
def index():
    if not allowed(ORCHESTRATOR_ROLE):
        return FORBIDDEN
    return json_answer({"success": True, "domain": DOMAIN, "username": USERNAME, "hostname": gethostname()})


@app.route("/run_api", methods=["POST"])
def run_api():
    global run_data, run, semaphore
    if not allowed(ORCHESTRATOR_ROLE):
        return FORBIDDEN
    with lock:
        run_data = request.get_json()
        run = True
        semaphore = "red"
    return json_answer({"success": True})


@app.route("/break_api", methods=["GET", "POST"])
def break_api():
    if not allowed(ORCHESTRATOR_ROLE, WEB_SERVER_ROLE):
        return FORBIDDEN
    with lock:
        if common.is_in_fail_or_stop_section is False:
            common.break_flag = True
    return json_answer({"success": True})


@app.route("/stop_api", methods=["GET", "POST"])
def stop_api():
    if not allowed(ORCHESTRATOR_ROLE, WEB_SERVER_ROLE):
        return FORBIDDEN
    with lock:
        if common.is_in_fail_or_stop_section is False:
            common.stop_flag = True
    return json_answer({"success": True})


@app.route("/is_busy_api", methods=["GET"])
def is_busy_api():
    if not allowed(ORCHESTRATOR_ROLE):
        return FORBIDDEN
    with lock:
        answer = {"is_busy": run, "semaphore": semaphore, "test_case_name": test_case_name, "test_case_id": test_case_id,
                  "domain": DOMAIN, "username": USERNAME}
    return json_answer(answer)


@app.route("/take_screen_api", methods=["GET"])
def take_screen_api():
    if not allowed(ORCHESTRATOR_ROLE, WEB_SERVER_ROLE):
        return FORBIDDEN
    img_width = int(request.args.get("width", "1200"))
    img_height = int(request.args.get("height", "800"))
    img_quality = min(max(int(request.args.get("quality", "100")), 1), 100)
    img_format = request.args.get("format", "png").lower()
    autocontouring = request.args.get("autocontouring", "false").lower()

    sm = ScreenManager()
    scaling_factor = sm.get_scaling_factor()
    screen = sm.grab_desktop(sm.get_color_mat)
    screen_h, screen_w = int(screen.shape[0]), int(screen.shape[1])
    if img_width > screen_w or img_height > screen_h:
        img_width, img_height = screen_w, screen_h
    if img_width != screen_w or img_height != screen_h:
        screen = cv2.resize(screen, (img_width, img_height), interpolation=cv2.INTER_AREA)
        screen_h, screen_w = int(screen.shape[0]), int(screen.shape[1])

    if img_format == "png":
        image = cv2.imencode(".png", screen, [cv2.IMWRITE_PNG_COMPRESSION, int((100 - img_quality) * 9 / 100)])
    elif img_format in ("jpeg", "jpg"):
        img_format = "jpg"
        image = cv2.imencode(".jpg", screen, [cv2.IMWRITE_JPEG_QUALITY, img_quality])
    else:
        return json_answer({"error": "type not supported"}, 500)

    answer = {"screenshot-grab": base64.b64encode(image[1]).decode("ascii"), "height": screen_h, "width": screen_w,
              "scaling_factor": scaling_factor, "domain": DOMAIN, "username": USERNAME, "format": img_format,
              "quality": img_quality}
    if autocontouring == "true":
        contouring_manager = ContouringManager(
            canny_threshold1=250 * 0.2, canny_threshold2=250 * 0.3, canny_apertureSize=3, hough_threshold=10,
            hough_minLineLength=30, hough_maxLineGap=1, line_angle_tolerance=0, ellipse_width=2, ellipse_height=2,
            text_roi_emptiness=0.45, text_roi_proportion=1.3, image_roi_emptiness=0.1, vline_hw_proportion=2,
            vline_w_maxsize=10, hline_wh_proportion=2, hline_h_maxsize=10, rect_w_minsize=5, rect_h_minsize=5,
            rect_w_maxsize_01=800, rect_h_maxsize_01=100, rect_w_maxsize_02=100, rect_h_maxsize_02=800,
            rect_hw_proportion=2, rect_hw_w_maxsize=10, rect_wh_proportion=2, rect_wh_h_maxsize=10,
            hrect_proximity=10, vrect_proximity=10, vrect_others_proximity=40, hrect_others_proximity=80)
        contouring_manager.auto_contouring(screen, scaling_factor)
        answer["autocontoured_rects"] = (
            contouring_manager.getImageBoxes() + contouring_manager.getRectBoxes() + contouring_manager.getTextBoxes()
        )
    return json_answer(answer)


def tls_context(certificate_file, key_file):
    """Server side: our certificate; callers must present a certificate of the internal CA."""
    context = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH, cafile=CA_CERT)
    context.load_cert_chain(str(certificate_file), str(key_file))
    context.verify_mode = ssl.CERT_REQUIRED
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    return context


def start_server(context):
    """Listen on the first free port from FIRST_PORT; returns the server and its port."""
    port = FIRST_PORT
    while True:
        server = WSGIServer(("127.0.0.1", port), app, ssl_context=context, handler_class=PeerHandler, log=None)
        try:
            server.start()
            return server, port
        except OSError:
            print(f"Port {port} is busy. Try port {port + 1}!")
            port += 1


def handshake(port, fingerprint):
    """Register our port and certificate; retried until the orchestrator stores them."""
    body = {"port": port, "certificate_sha256": fingerprint}
    while True:
        try:
            response = ask_orchestrator("POST", "/agent/v1/handshake", body)
            if response.status_code == 200:
                log_debug(f"registered on port {port}")
                return
            print(f"The orchestrator refused the handshake ({response.status_code}); retrying.")
        except Exception as error:
            print(f"The orchestrator is not reachable yet: {error}")
        time.sleep(2)


def main():
    certificate_file, key_file, fingerprint = create_certificate(PRIVATE_FOLDER)
    server, port = start_server(tls_context(certificate_file, key_file))
    threading.Thread(target=alyvix_robot_f, daemon=True).start()
    threading.Thread(target=handshake, args=(port, fingerprint), daemon=True).start()
    server.serve_forever()


if __name__ == "__main__":
    main()
