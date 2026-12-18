# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

"""The test case of the package check of check.sh, written to the standard output.

One code node imports msgpack, a package with compiled code, packs and unpacks a value with it,
and gives the path of the compiled module as the output `extension`. The first argument is the
text of its requirements.txt. Run it with the Python of the runtime, which writes the file: only
the runtime knows the format.
"""

import sys
import tempfile
from pathlib import Path

from alyvix import testcase
from alyvix.testcase.migrations import JsonObject, JsonValue

CODE = """
import msgpack
from msgpack import _cmsgpack

from alyvix import node


@node
def run(ctx) -> {"extension": str}:
    value = {"answer": 42}
    if msgpack.unpackb(msgpack.packb(value)) != value:
        raise ValueError("msgpack did not give the value back")
    return {"extension": _cmsgpack.__file__}
"""


def main() -> None:
    if len(sys.argv) != 2:
        sys.exit("usage: package-testcase.py <text of requirements.txt>")
    nodes: list[JsonValue] = [
        {"id": "n1", "type": "flow.start"},
        {
            "id": "n2",
            "type": "code.python",
            "config": {"inputs": [], "outputs": [{"id": "extension", "type": "string"}]},
        },
        {"id": "n3", "type": "util.set_output", "inputs": {"name": {"value": "extension"}}},
    ]
    edges: list[JsonValue] = [
        {"kind": "exec", "from": ["n1", "then"], "to": ["n2", "in"]},
        {"kind": "exec", "from": ["n2", "then"], "to": ["n3", "in"]},
        {"kind": "data", "from": ["n2", "extension"], "to": ["n3", "value"]},
    ]
    logic: JsonObject = {
        "format": 1,
        "settings": {
            "browser": {
                "engine": "chromium",
                "viewport": {"width": 1280, "height": 800},
                "device_scale_factor": 1,
                "locale": "en-US",
            },
            "screenshots": {"on_success": False, "on_failure": True, "definition": True},
            "artifacts": {
                "video": "on_failure",
                "network_log": "on_failure",
                "diagnostic_trace": "off",
            },
            "measures": {
                "default_detail": "basic",
                "timing_source": "browser",
                "declared_from_code": True,
            },
        },
        "parameters": [],
        "variables": [],
        "graphs": {
            "main": {"nodes": nodes, "edges": edges},
            "fail": {"nodes": [{"id": "f1", "type": "flow.start"}], "edges": []},
            "exit": {"nodes": [{"id": "e1", "type": "flow.start"}], "edges": []},
        },
        "functions": {},
    }
    case = testcase.new(logic)
    case.archive.insert("code/n2.py", CODE.encode())
    case.archive.insert(testcase.REQUIREMENTS_ENTRY, sys.argv[1].encode())
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "compiled_package.alyvix"
        testcase.save(case, path)
        sys.stdout.buffer.write(path.read_bytes())


if __name__ == "__main__":
    main()
