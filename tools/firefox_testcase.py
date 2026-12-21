# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

"""A copy of a test case that asks for the browser engine Firefox, written to the standard output.

The first argument is the test case file to copy. check_service_runner.sh uploads the copy to a
server whose only runner has Chromium, so that no place can run it. The copy is a new test case,
with an identifier of its own. Run it with the Python of the runtime, which writes the file: only
the runtime knows the format.
"""

import sys
import tempfile
from pathlib import Path

from alyvix import testcase


def main() -> None:
    if len(sys.argv) != 2:
        sys.exit("usage: firefox_testcase.py <test case file>")
    source = testcase.load(Path(sys.argv[1]))
    settings = source.logic["settings"]
    if not isinstance(settings, dict) or not isinstance(settings.get("browser"), dict):
        sys.exit("the test case has no settings of the browser")
    settings["browser"]["engine"] = "firefox"
    copy = testcase.new(source.logic, source.layout)
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "firefox.alyvix"
        testcase.save(copy, path)
        sys.stdout.buffer.write(path.read_bytes())


if __name__ == "__main__":
    main()
