# The package allow list: a guide for administrators

The code nodes of a test case may import Python packages that are not part of Alyvix. The test
case names them in its `requirements.txt`, one package with one exact version on a line
(`requests==2.32.3`). A tenant may use only the packages of its **allow list**, which an
administrator sets. This guide explains why the list exists, how to make it with a free tool, how
to send it to the server, how to change it, and what each refusal means.

The routes are described in [docs/alpha.md](alpha.md#the-package-allow-list). The commands below
were written for a Linux or macOS shell; on Windows the programs of a virtual environment are in
`Scripts\` instead of `bin/`.

## Why the list exists

A run of a test case installs nothing by itself. The runner installs the packages of a test case
before the run, and only the packages of the allow list of its tenant, each file checked by its
SHA-256 (see [When the packages are installed](#when-the-packages-are-installed)). The list is
two things at the same time:

- **A permission.** `pip` installs on a runner only the packages of the allow list, so the author
  of a test case cannot have any other package of the index installed there. A runner holds the
  secrets of the runs of its tenant and reaches the systems under test, so the packages that it
  installs are chosen by an administrator. The list limits what `pip` installs, not what the code
  does: a code node runs with the network of the runner, and can download and run code from
  wherever that network reaches. To limit that, limit the network of the runner (see
  [docs/containers.md](containers.md#the-network-of-the-runners)).
- **A supply-chain check.** A package file that changed on the package index after the list was
  made has another hash, and the runner refuses it.

This is also true where runners are containers. A container is made again from its image, but
while it runs, the runs inside it have the secrets of the tenant and the network of the runner.

```mermaid
flowchart LR
    subgraph admin["Administrator"]
        source["requirements.in: what the code imports"]
        tool["pip-compile or uv pip compile with --generate-hashes"]
        list["allow-list.txt: every package with all its hashes"]
    end
    subgraph server["Server"]
        route["PUT .../tenants/{tenant_id}/packages"]
        table["alpha.tenant_packages"]
        scheduler["scheduler: a run of a test case"]
        endpoint["runner endpoint: a runner connects"]
    end
    subgraph runner["Runner"]
        install["alyvix packages install, pip in hash-checking mode"]
        index["package index of the runner"]
        run["the run, with the installed packages"]
    end
    source -- "resolved for one Python version" --> tool
    tool -- "writes" --> list
    list -- "curl, Content-Type: text/plain" --> route
    route -- "replaces the whole list" --> table
    table -- "name, version and every hash of each package" --> scheduler
    table -- "the lists of the enabled schedules of the tenant" --> endpoint
    endpoint -- "prepare message, before the first run" --> install
    scheduler -- "start message, when the list is not installed yet" --> install
    index -- "the package files" --> install
    install -- "a file with one of the hashes" --> run
```

_The way of a list: the tool writes it, the server stores it, a runner gets the lists of the
schedules of its tenant when it connects and every run takes the hashes of its packages with it,
and the runner installs only files that have one of them._

## When the packages are installed

- **When a runner connects.** Before a connection of a runner takes a run, the server sends it
  the package lists that the enabled schedules of its tenant need now: for each schedule the
  `requirements.txt` of the revision that it runs (its fixed revision, or the head of its test
  case), checked against the allow list as it is at that moment. A list that the allow list
  refuses is left out; equal lists are sent once. The runner installs them one at a time, so the
  first runs do not pay for the installation. A list that is installed already costs only a
  check.
- **When a list cannot be installed** there, the server writes a warning with the name of the
  runner and the packages, and the runner takes runs all the same. A run of that list tries
  again, and fails with its code (see below) when it cannot install either.
- **At the first run that needs a list** that was not installed when the runner connected: a
  schedule, a test case or an allow list that changed while the runner was connected. The time of
  that installation is part of the time of the run.

A new list therefore reaches a runner that is connected only with its first run. To have it
installed before, connect the runner again: restart it, or change its location or its slots in
`runners.json` of the server, which closes its connections.

## What you need

- An access token of an administrator (`TOKEN` below). Keep it in a file that only you can read,
  not in a script.
- The id of the tenant (`TENANT_ID` below): `GET /v6/super-admin/tenants` lists the tenants with
  their ids.
- The Python version of your runners. The runner image of the server has Python 3.12; a runner on
  a host uses the Python of its runtime (`runtime_home` in `runner.json`):
  `<runtime_home>/python --version`.
- pip-tools or uv, in a virtual environment of their own:

```sh
python3 -m venv allow-list-tools
allow-list-tools/bin/python -m pip install pip-tools uv
```

## Make the list

### Every package that the code imports, with what it depends on

The runner installs the listed packages only, not what they depend on. So the `requirements.txt`
of the test case and the allow list both name every package: the ones that the code imports and
their dependencies. Write what the code imports in `requirements.in`, and let a tool find the
rest:

```text
requests==2.32.3
```

With uv, first the `requirements.txt` of the test case (exact versions, no hashes), then the allow
list from it, so both have the same versions:

```sh
allow-list-tools/bin/uv pip compile --python-version 3.12 requirements.in -o requirements.txt
allow-list-tools/bin/uv pip compile --generate-hashes --python-version 3.12 requirements.txt -o allow-list.txt
```

With pip-tools the same two steps. pip-compile resolves the versions for the Python that runs it,
so make its virtual environment with the Python version of your runners:

```sh
allow-list-tools/bin/pip-compile --strip-extras --output-file requirements.txt requirements.in
allow-list-tools/bin/pip-compile --generate-hashes --strip-extras --output-file allow-list.txt requirements.txt
```

The `requirements.txt` that the tools write (with their comments) goes into the test case as it is.
The allow list looks like this, and is sent as it is:

```text
# This file was autogenerated by uv via the following command:
#    uv pip compile --generate-hashes --python-version 3.12 requirements.txt -o allow-list.txt
certifi==2026.11.20 \
    --hash=sha256:7422df25243767b9877031a2248cb14d09ddac9beee846f4cef3d5c9191d488f \
    --hash=sha256:af1cb240a8133f105aa52684a3a3258339d7f2fd0bd4e2812698ff5cf5588c4e
    # via
    #   -r requirements.txt
    #   requests
charset-normalizer==3.5.3 \
    --hash=sha256:00edb7682962c596f774bfa126e6b6f885b7af2319f448d327591c284a482de8 \
```

(The file goes on with the other 171 hashes of `charset-normalizer` and the other packages.)

### Why a package has many hashes

A package of pure Python has one file for every system (`py3-none-any`), so one or two hashes.
A package with compiled code has one file for each system and each version of Python: the tools
write the hash of every file of that version, for example 172 for `charset-normalizer` 3.5.3. The
runner takes the file that fits its system and checks that it has one of these hashes. So one list
fits every kind of runner, Windows and Linux, and you do not need to choose files by hand.

### One Python version, one version of each package

Compile for one Python version, the one of your runners. Do not use `uv pip compile --universal`:
for a range of Python versions it can write the same package twice with different versions and
environment markers, for example:

```text
numpy==2.2.6 ; python_full_version < '3.11' \
numpy==2.4.6 ; python_full_version == '3.11.*' \
numpy==2.5.5 ; python_full_version >= '3.12' \
```

The server refuses that list: a tenant allows one version of a package, and the second and third
`numpy` are lines that cannot be used. An environment marker after `;` is accepted when a package
is there once, and it is not stored: the list is a permission, not an installation plan.

### Several test cases

A tenant has one allow list for all its test cases. Put what all of them import in one
`requirements.in` and compile it once; each test case then asks for the versions of that list.

### A package of pure Python without a tool

For a package of pure Python, which has one file, `pip` alone can give the hash:

```sh
allow-list-tools/bin/python -m pip download --no-deps --only-binary :all: --dest files requests==2.32.3
allow-list-tools/bin/python -m pip hash files/requests-2.32.3-py3-none-any.whl
```

The second command writes `--hash=sha256:...`; the line of the list is
`requests==2.32.3 --hash=sha256:...`. For a package with compiled code use one of the tools above:
`pip download` gives the file of one system only.

## Send the list and read it back

The list is sent whole: `PUT` replaces the list of the tenant in one step.

```sh
ALYVIX=https://alyvix.example.com
TOKEN=$(cat ~/.alyvix/admin-token)
TENANT_ID=7

curl --fail-with-body --request PUT "$ALYVIX/alpha/v1/super-admin/tenants/$TENANT_ID/packages" \
    --header "Authorization: Bearer $TOKEN" \
    --header 'Content-Type: text/plain' --header 'Accept: text/plain' \
    --data-binary @allow-list.txt
```

Use `--data-binary`: `--data` removes the line breaks, and the file can no longer be read. The
answer is the list as the server stores it: by name, names written as the package index writes
them (`Ruamel_Yaml` is `ruamel-yaml`), each hash on a line and the hashes sorted, without comments
and markers.

Read it back in the same format:

```sh
curl --fail-with-body "$ALYVIX/alpha/v1/super-admin/tenants/$TENANT_ID/packages" \
    --header "Authorization: Bearer $TOKEN" --header 'Accept: text/plain' --output current.txt
```

Without `Accept: text/plain` the answer is JSON:

```sh
curl --fail-with-body "$ALYVIX/alpha/v1/super-admin/tenants/$TENANT_ID/packages" \
    --header "Authorization: Bearer $TOKEN"
```

```json
{"packages": [{"name": "certifi", "version": "2026.11.20", "hashes": ["7422df25...", "af1cb240..."]}, ...]}
```

(Shortened here: each hash has 64 digits.)

The same JSON (`{"packages": [{"name", "version", "hashes"}]}`) is a body of `PUT` too, with
`Content-Type: application/json`.

## Change the list

The server keeps no history of the list and `PUT` always replaces all of it. So every change is
the same loop: read the list, change it, send it whole.

```sh
curl --fail-with-body "$ALYVIX/alpha/v1/super-admin/tenants/$TENANT_ID/packages" \
    --header "Authorization: Bearer $TOKEN" --header 'Accept: text/plain' --output current.txt
# change current.txt
curl --fail-with-body --request PUT "$ALYVIX/alpha/v1/super-admin/tenants/$TENANT_ID/packages" \
    --header "Authorization: Bearer $TOKEN" \
    --header 'Content-Type: text/plain' --header 'Accept: text/plain' \
    --data-binary @current.txt
```

- **Add a package:** compile the new package (with what it depends on), and add its lines to
  `current.txt`. Better still, keep the `requirements.in` of the tenant, add the package there,
  compile again and send the new `allow-list.txt`.
- **Move a package to another version:** a tenant allows one version of a package. Change the
  version in `requirements.in`, compile, send. Test cases that still ask for the old version are
  refused when they run (`package_not_allowed`) until they are saved with the new version.
- **Take a package away:** remove its line and its hash lines, and send the rest. Test cases that
  still ask for it are refused when they run.
- **Empty the list:** send an empty file.

Stored test cases never change when the list changes: the list is checked again at every run.

## When the list is refused

A list with lines that cannot be used is refused whole, with `422` and the number of each line
(the line where its package starts) and why:

```json
{
  "code": "invalid_request",
  "message": "The allow list cannot be used: see line 1. The details say why.",
  "details": [{"line": 1, "message": "Only packages with their hashes are taken: an option such as --index-url, -r or -e is not."}],
  "request_id": "5f0c3d1e9b8a4c7d8e2f1a0b3c4d5e6f"
}
```

| Message | What it means, what to do |
| --- | --- |
| Only packages with their hashes are taken: an option such as --index-url, -r or -e is not. | The line is an option, or a package line has an option other than `--hash=`. Remove the line: the runner takes its package index from its own settings. |
| A package is one name with one exact version, name==version, followed by its hashes. | A range (`>=`), an address, a folder or a name without a version. Compile again: the tools write exact versions. |
| Only SHA-256 hashes are taken: --hash=sha256:<64 hexadecimal digits>. | A hash of another algorithm. The tools write SHA-256. |
| A hash is --hash=sha256: followed by 64 lowercase hexadecimal digits. | A hash that was cut or written in capitals. |
| A package has at least one hash, --hash=sha256:<64 hexadecimal digits>. | Compiled without `--generate-hashes`, or a comment line between a package and its hashes. |
| A package has 1 to 256 SHA-256 values, each once. | More than 256 hashes, or one hash twice. |
| A package is in the list once; names are compared as the package index compares them. | A package twice, for example from `--universal`, or `ruamel.yaml` and `ruamel_yaml`. |
| A package name has 1 to 100 letters, digits, '.', '_' or '-', ... | A name with extras (`requests[socks]`) or other characters. Use `--strip-extras` with pip-compile. |
| A version is one exact version of 1 to 100 characters, ... | A version with `*` or spaces. |
| An allow list has at most 500 packages. | Remove the packages that no test case of the tenant uses. |

Other answers: `401` when the token is missing, not valid or expired, `403` `forbidden` when it
is not of an administrator, `404` when the tenant does not
exist, and `422` "The allow list is not text in UTF-8." for a file in another encoding.

## When a test case is refused or a run fails

The test case asks for name and version; the hashes count only on the runner.

| Code | When | What to do |
| --- | --- | --- |
| `package_not_allowed` | Saving a test case (422, with `"details": [{"package": "numpy==2.1.0"}]`), or a run: the list does not have the package with that version. A run is stored as failed without starting. | Add the package with that version to the list, or save the test case with a version of the list. |
| `requirements_invalid` | Saving a test case (422, with `"details": [{"line": 2}]`), or a run: a line of its `requirements.txt` is not `name==version`. | Write one package with one exact version on each line, without hashes or options. |
| `packages_hash_mismatch` | A run on a runner: the file that the package index of the runner gave has none of the hashes of the list. | The file changed on the index, or the index (a mirror) built its own files. Compile again from the index that the runners use and send the list; if the file changed for no clear reason, find out why first. |
| `packages_unavailable` | A run on a runner: the runner could not install the packages: its package index cannot be reached, or it has no built file of a package for the system and Python of the runner. | Check the index settings of the account of the runner (`pip.conf` or `pip.ini`, `PIP_INDEX_URL`). The runner installs built files only. |
| `packages_time_limit` | A run on a runner: the installation did not end within the time of the run. | A list that a runner did not have when it connected is installed at the first run that needs it; the installation goes on after the run fails, and the next runs find the packages. Run it again, connect the runner again so that it installs the list before its runs, or raise `alpha.run_time_limit_minutes` of the server. |
| `packages_missing` | A run on the machine of the server. | Only runners install packages: run test cases with packages on a runner. |

The code and a message of a failed run are in `error_code` and `error_message` of
`GET /alpha/v1/{tenant_name}/runs`.

## Limits

- At most 500 packages in the list of a tenant, each name once.
- 1 to 256 SHA-256 hashes for a package, each once.
- A name and a version of at most 100 characters.
- One version of a package for a tenant.
- No options in the list (`--index-url`, `--extra-index-url`, `-r`, `-e`, addresses): each runner
  takes its package index from its own settings, never from the server.
- A runner installs built files only (wheels): nothing of a package runs while it is installed.
