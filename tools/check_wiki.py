# SPDX-FileCopyrightText: 2026 Alan Pipitone
# SPDX-License-Identifier: AGPL-3.0-or-later

"""Checks the pages of the wiki in `wiki/` before they are published.

Run it from anywhere:

    python tools/check_wiki.py                      # check the pages
    python tools/check_wiki.py --self-test          # check the checker
    python tools/check_wiki.py --mermaid-out DIR    # also write each mermaid block to DIR

What it checks, on every page:
- the page starts with the SPDX comment and every code fence is closed;
- every link to another page, written `[text](Page-Name)`, names a page that exists;
- every anchor, `[text](#anchor)` or `[text](Page-Name#anchor)`, names a heading of that page,
  with the rules GitHub uses to turn a heading into an anchor;
- no word of the forbidden list, no plan id and no personal path of a Windows machine.

Links and words inside code (fences and inline code) are not links. Links to web sites are not
followed. The mermaid blocks are parsed by the workflow `wiki.yml`, with the files that
`--mermaid-out` writes.

Prints one line per problem, "<file>:<line>: <problem>", and exits with 1 when there is one.
"""

from __future__ import annotations

import argparse
import hashlib
import re
import sys
from collections.abc import Iterator
from dataclasses import dataclass
from pathlib import Path

DEFAULT_WIKI = Path(__file__).resolve().parent.parent / "wiki"

SPDX_START = "<!--\nSPDX-FileCopyrightText: "
SPDX_LICENSE = "SPDX-License-Identifier: AGPL-3.0-or-later"

# SHA-256 of the forbidden words and two-word phrases, lower case, so that the words themselves do
# not appear in this repository: names of tools that must not be credited for the content, names
# of other products, the user name of a build machine, and the words of internal planning.
FORBIDDEN_WORDS: frozenset[str] = frozenset(
    {
        "28c9483d0805aa42d0bfe2feab26d4fb95dd995b6412faecb40267182415d271",
        "b1ece0f3fb4f7be072543180ff03e21b7b094b69fb6a7f4d48cb170282cd967a",
        "28ab7f1620ee84f641bfe56fa08b5b474e4c7b84546e53a33d3030aeb663db1f",
        "c857d09db23e6822e3600bc06ad8d58f92ed62bc8efd81c753f77048662cb97d",
        "c70eca6b0f88f44d81a41311647e50fda1ac454ec04ffd442b0eb4743a993131",
        "7d3194f79e645c42e4396dda38be04766810ec6a00d00aced3ffc2a0a1f1a9ef",
        "60965168ce762e949600281ba6d01fee136e5b6e8257b1f216f9025ed324474c",
        "3ea125d0bff386e6754b3782b300016fc79a9cf8f8669c0a5c3db64467ddb681",
        "5d72436256ada53828b51895a94bb8489e9f1ac4fe937a8024ef1594e7045ff6",
        "053ea4804ef1bb33d4a3d6fb024a614b6d257cebc2bc7cd915da9c9522f37ffc",
        "487b91042c7cf27a19e23ea8699f5f354b1a0c3af9e418138dc6150d830f970d",
        "de2187af3fb011708ca4ff6d21e4845236d6a6d25e7e90531b26a7923d16c73f",
        "df6b07176a9b17cc4c9afc257bd404732e7d09b76436c7890f7b7be14e579794",
        "13a48ccb5d200df44dd8fe52f86768d7868c8bad7fee9d14f9ae277fc8963507",
        "60d707583c55f4df14e7d263db98045ac6e77183d531a6652e69f14ac8d11f04",
        "461845f6b8be326a1ab0fb533060219badcd2dd14f12a4dbd1a9100ced50c0b0",
        "c5f9d8f01eaaecc599699fbc9ada0dd9c4da6a59258bc55d6e464373afc049d5",
        "5eff592cc497fccb48ebfffaca38a83f9167bc1661b4477e1fc1b66b658cd5a0",
    }
)
FORBIDDEN_PATTERNS: tuple[tuple[re.Pattern[str], str], ...] = (
    (re.compile(r"\b[PD]\d+-\d+\b"), "an id of the internal plan"),
    (re.compile(r"[A-Za-z]:\\Users\\", re.IGNORECASE), "a personal path"),
)

FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})\s*([^`\s]*)")
HEADING = re.compile(r"^ {0,3}(#{1,6})\s+(.*?)\s*#*\s*$")
INLINE_CODE = re.compile(r"(`+).*?\1")
LINK = re.compile(r"\]\(\s*<?([^)\s>]+)>?(?:\s+\"[^\"]*\")?\s*\)")
LINK_IN_TEXT = re.compile(r"!?\[([^\]]*)\]\([^)]*\)")
SCHEME = re.compile(r"^[A-Za-z][A-Za-z0-9+.-]*:")
WORD = re.compile(r"[a-z0-9]+")


@dataclass(frozen=True)
class Line:
    """A line of a page that is not inside a code fence."""

    number: int
    text: str


@dataclass(frozen=True)
class Page:
    """What the checks need from one page."""

    name: str
    path: Path
    text: str
    lines: tuple[Line, ...]
    anchors: frozenset[str]
    mermaid: tuple[str, ...]
    problems: tuple[str, ...]


def slug(heading: str) -> str:
    """The anchor GitHub gives to a heading."""
    text = LINK_IN_TEXT.sub(r"\1", heading).replace("`", "")
    return re.sub(r"[^\w\- ]", "", text.lower()).replace(" ", "-")


def anchors_of(headings: list[str]) -> frozenset[str]:
    """The anchors of the headings of one page; a repeated anchor gets "-1", "-2" and so on."""
    seen: dict[str, int] = {}
    result: set[str] = set()
    for heading in headings:
        base = slug(heading)
        count = seen.get(base, 0)
        seen[base] = count + 1
        result.add(base if count == 0 else f"{base}-{count}")
    return frozenset(result)


def parse(name: str, path: Path, text: str) -> Page:
    """Splits a page into the lines outside code, its anchors and its mermaid blocks."""
    problems: list[str] = []
    if not text.startswith(SPDX_START) or SPDX_LICENSE not in text.split("-->", 1)[0]:
        problems.append("1: the page does not start with the SPDX comment")
    lines: list[Line] = []
    headings: list[str] = []
    mermaid: list[str] = []
    fence: str | None = None
    fence_start = 0
    block: list[str] = []
    is_mermaid = False
    for number, raw in enumerate(text.split("\n"), start=1):
        match = FENCE.match(raw)
        if fence is None:
            if match:
                fence, fence_start = match.group(1), number
                is_mermaid = match.group(2) == "mermaid"
                block = []
                continue
            lines.append(Line(number, raw))
            heading = HEADING.match(raw)
            if heading:
                headings.append(heading.group(2))
        elif match and match.group(1)[0] == fence[0] and len(match.group(1)) >= len(fence) and not match.group(2):
            if is_mermaid:
                mermaid.append("\n".join(block) + "\n")
            fence = None
        else:
            block.append(raw)
    if fence is not None:
        problems.append(f"{fence_start}: this code fence is never closed")
    return Page(name, path, text, tuple(lines), anchors_of(headings), tuple(mermaid), tuple(problems))


def links_of(line: str) -> Iterator[str]:
    """The targets of the links of a line, without the ones inside inline code."""
    for match in LINK.finditer(INLINE_CODE.sub("", line)):
        yield match.group(1)


def check_link(target: str, page: Page, pages: dict[str, Page]) -> str | None:
    """Returns the problem of one link, or None when it is right."""
    if SCHEME.match(target):
        return None
    name, _, anchor = target.partition("#")
    if name:
        if "/" in name or "\\" in name or name.endswith(".md"):
            return f"write a link to a page as (Page-Name), without folder or .md: {target}"
        if name not in pages:
            return f"there is no page {name}: {target}"
        page = pages[name]
    if anchor and anchor not in page.anchors:
        return f"the page {page.name} has no heading with the anchor #{anchor}: {target}"
    return None


def find_forbidden(text: str, words: frozenset[str] = FORBIDDEN_WORDS) -> Iterator[tuple[int, str, str]]:
    """Yields (line, found text, reason) for each forbidden word, phrase or pattern of a text."""
    lower = text.lower()
    tokens = list(WORD.finditer(lower))
    for index, token in enumerate(tokens):
        candidates = [(token.start(), token.end())]
        if index + 1 < len(tokens):
            candidates.append((token.start(), tokens[index + 1].end()))
        for start, end in candidates:
            phrase = " ".join(WORD.findall(lower[start:end]))
            if hashlib.sha256(phrase.encode()).hexdigest() in words:
                yield lower.count("\n", 0, start) + 1, text[start:end], "a forbidden word"
    for pattern, reason in FORBIDDEN_PATTERNS:
        for match in pattern.finditer(text):
            yield text.count("\n", 0, match.start()) + 1, match.group(0), reason


def load(wiki: Path) -> dict[str, Page]:
    pages: dict[str, Page] = {}
    for path in sorted(wiki.glob("*.md")):
        pages[path.stem] = parse(path.stem, path, path.read_text(encoding="utf-8"))
    return pages


def check(wiki: Path, mermaid_out: Path | None) -> list[str]:
    """Checks every page of the folder and returns the problems."""
    pages = load(wiki)
    problems: list[str] = [f"{wiki}: the page {name}.md is missing" for name in ("Home", "_Sidebar", "_Footer") if name not in pages]
    for page in pages.values():
        problems.extend(f"{page.path}:{problem}" for problem in page.problems)
        for line in page.lines:
            for target in links_of(line.text):
                problem = check_link(target, page, pages)
                if problem:
                    problems.append(f"{page.path}:{line.number}: {problem}")
        for number, found, reason in find_forbidden(page.text):
            problems.append(f"{page.path}:{number}: {reason}: {found}")
    if mermaid_out is not None:
        mermaid_out.mkdir(parents=True, exist_ok=True)
        for page in pages.values():
            for index, block in enumerate(page.mermaid, start=1):
                (mermaid_out / f"{page.name}-{index}.mmd").write_text(block, encoding="utf-8")
    return problems


def self_test() -> None:
    assert slug("Step 4a: the runner as a Windows service") == "step-4a-the-runner-as-a-windows-service"
    assert slug("Python (shape 1 only)") == "python-shape-1-only"
    assert slug("The `config.json` file") == "the-configjson-file"
    assert slug("See [Home](Home) now") == "see-home-now"
    assert slug("A -- B") == "a----b"
    assert slug("snake_case and Ünïcode") == "snake_case-and-ünïcode"
    assert anchors_of(["Logs", "Logs", "Logs"]) == {"logs", "logs-1", "logs-2"}

    text = (
        "<!--\nSPDX-FileCopyrightText: 2026 Someone\nSPDX-License-Identifier: AGPL-3.0-or-later\n-->\n\n"
        "# Title\n\n## Two words\n\n```bash\n# Not a heading\n[x](Nowhere)\n```\n\n"
        "````mermaid\nflowchart LR\n  a --> b\n````\n\nSee `[x](Nowhere)`.\n"
    )
    page = parse("A", Path("A.md"), text)
    assert page.problems == ()
    assert page.anchors == {"title", "two-words"}
    assert page.mermaid == ("flowchart LR\n  a --> b\n",)
    assert all("Nowhere" not in target for line in page.lines for target in links_of(line.text))

    other = parse("B", Path("B.md"), "no comment\n```\nopen fence\n")
    assert len(other.problems) == 2
    pages = {"A": page, "B": other}
    assert check_link("https://example.com/a#b", page, pages) is None
    assert check_link("#two-words", page, pages) is None
    assert check_link("A#title", other, pages) is None
    assert check_link("B", page, pages) is None
    assert check_link("#missing", page, pages) is not None
    assert check_link("A#missing", other, pages) is not None
    assert check_link("C", page, pages) is not None
    assert check_link("B.md", page, pages) is not None
    assert check_link("../B", page, pages) is not None
    assert list(links_of('[a](Home "title") and [b](<Page-Name#x>)')) == ["Home", "Page-Name#x"]

    words = frozenset({hashlib.sha256(b"forbidden").hexdigest(), hashlib.sha256(b"two words").hexdigest()})
    # Built at run time, so that the repository holds no such id written out.
    plan_id = "P9" + "-99"
    found = list(find_forbidden(f"ok\nA Forbidden word\nTwo\nwords, and {plan_id} in C:\\Users\\x", words))
    assert [(line, reason) for line, _, reason in found] == [
        (2, "a forbidden word"),
        (3, "a forbidden word"),
        (4, "an id of the internal plan"),
        (4, "a personal path"),
    ], found
    assert list(find_forbidden("forbiddenness and P-256 and Users\\x", words)) == []


def main() -> int:
    parser = argparse.ArgumentParser(description="Check the pages of the wiki.")
    parser.add_argument("--wiki", type=Path, default=DEFAULT_WIKI, help="the folder of the pages (default: wiki/)")
    parser.add_argument("--mermaid-out", type=Path, help="write each mermaid block to this folder as <page>-<n>.mmd")
    parser.add_argument("--self-test", action="store_true", help="check the checker and stop")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        print("self-test passed")
        return 0
    if not args.wiki.is_dir():
        print(f"{args.wiki}: not a folder", file=sys.stderr)
        return 1
    problems = check(args.wiki, args.mermaid_out)
    for problem in problems:
        print(problem)
    print(f"{len(problems)} problem(s) in {args.wiki}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
