// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Python packages that the code nodes of a test case ask for in `requirements.txt`, and the
//! allow list of a tenant that they must be in.
//!
//! A line is read with the rule of the runtime (`alyvix.testcase.pinned`): one package of the
//! package index with one exact version, `name==1.2.3`, each package once; an empty line and a
//! comment ask for nothing. Names are compared as the package index compares them (PEP 503):
//! letters in lower case, and every run of `-`, `_` and `.` as one `-`.
//!
//! An allow list is also read and written as a requirements file with hashes ([`hashed`],
//! [`write_hashed`]): the format of `pip-compile --generate-hashes` and of `uv pip compile
//! --generate-hashes`.

use std::fmt;

use alyvix_format::Sha256Digest;

use crate::alpha::entities::tenant_packages;
use crate::platform::identity::hex;

/// One package that a test case asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    /// As the package index writes it: see [`normalize`].
    pub name: String,
    pub version: String,
}

impl fmt::Display for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}=={}", self.name, self.version)
    }
}

/// Why the packages of a test case cannot be used by its tenant. A save is refused with it, and so
/// is a run, with the code and the message as the user reads them.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("Some lines of requirements.txt of the test case do not name one package with one exact version (name==version): lines {}.", numbers(.0))]
    RequirementsInvalid(Vec<usize>),
    #[error("The tenant does not allow these Python packages of the test case: {}. An administrator can add them to the allow list of the tenant.", .0.iter().map(ToString::to_string).collect::<Vec<String>>().join(", "))]
    PackageNotAllowed(Vec<Pin>),
}

fn numbers(lines: &[usize]) -> String {
    lines.iter().map(ToString::to_string).collect::<Vec<String>>().join(", ")
}

impl Refused {
    /// The stable code of the refusal.
    pub fn code(&self) -> &'static str {
        match self {
            Self::RequirementsInvalid(_) => "requirements_invalid",
            Self::PackageNotAllowed(_) => "package_not_allowed",
        }
    }
}

/// A name of the package index: letters and digits, with `.`, `_` or `-` inside.
pub fn is_name(text: &str) -> bool {
    let bytes = text.as_bytes();
    let inner = |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-');
    bytes.first().is_some_and(u8::is_ascii_alphanumeric) && bytes.last().is_some_and(u8::is_ascii_alphanumeric) && bytes.iter().all(inner)
}

/// One exact version: groups of letters and digits joined by one of `.`, `!`, `+`, `_` or `-`.
pub fn is_version(text: &str) -> bool {
    let separator = |byte: u8| matches!(byte, b'.' | b'!' | b'+' | b'_' | b'-');
    !text.is_empty() && text.split(|c: char| c.is_ascii() && separator(c as u8)).all(|group| !group.is_empty() && group.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}

/// The name as the package index writes it (PEP 503). `name` follows [`is_name`].
pub fn normalize(name: &str) -> String {
    name.split(['-', '_', '.']).filter(|part| !part.is_empty()).collect::<Vec<&str>>().join("-").to_ascii_lowercase()
}

/// The characters that end a line for `str.splitlines` of Python, after `\r\n`.
fn ends_line(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

/// White space for `str.strip` of Python.
fn is_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{1f}'
}

/// The packages of a `requirements.txt`, by name; or the numbers of the lines that cannot be used.
/// A package named twice is a line that cannot be used.
pub fn pinned(text: &str) -> Result<Vec<Pin>, Vec<usize>> {
    let mut packages: Vec<Pin> = Vec::new();
    let mut wrong = Vec::new();
    let text = text.replace("\r\n", "\n");
    for (index, line) in text.split(ends_line).enumerate() {
        let asked = line.split('#').next().unwrap_or_default().trim_matches(is_space);
        if asked.is_empty() {
            continue;
        }
        let pin = asked.split_once("==").and_then(|(name, version)| {
            let (name, version) = (name.trim_end_matches(is_space), version.trim_start_matches(is_space));
            (is_name(name) && is_version(version)).then(|| Pin { name: normalize(name), version: version.to_owned() })
        });
        match pin {
            Some(pin) if !packages.iter().any(|known| known.name == pin.name) => packages.push(pin),
            _ => wrong.push(index + 1),
        }
    }
    if !wrong.is_empty() {
        return Err(wrong);
    }
    packages.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(packages)
}

/// Whether a tenant with this allow list may use the packages of a test case: the rows of the list
/// that it asks for, by name. `requirements` is the text of its `requirements.txt`, `None` when it
/// has none.
pub fn check<'a>(requirements: Option<&str>, allowed: &'a [tenant_packages::Model]) -> Result<Vec<&'a tenant_packages::Model>, Refused> {
    let Some(text) = requirements else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::new();
    let mut missing = Vec::new();
    for pin in pinned(text).map_err(Refused::RequirementsInvalid)? {
        match allowed.iter().find(|row| row.name == pin.name && row.version == pin.version) {
            Some(row) => rows.push(row),
            None => missing.push(pin),
        }
    }
    if missing.is_empty() { Ok(rows) } else { Err(Refused::PackageNotAllowed(missing)) }
}

/// A package of an allow list in the format of the tools, as it is written: the name and the
/// version are checked by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hashed {
    /// The number of the line where the package starts.
    pub line: usize,
    pub name: String,
    pub version: String,
    pub hashes: Vec<Sha256Digest>,
}

/// A line of an allow list that cannot be used, and why, in words for the administrator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrongLine {
    pub line: usize,
    pub reason: &'static str,
}

const OPTION: &str = "Only packages with their hashes are taken: an option such as --index-url, -r or -e is not.";
const NOT_PINNED: &str = "A package is one name with one exact version, name==version, followed by its hashes.";
const OTHER_ALGORITHM: &str = "Only SHA-256 hashes are taken: --hash=sha256:<64 hexadecimal digits>.";
const HASH_FORMAT: &str = "A hash is --hash=sha256: followed by 64 lowercase hexadecimal digits.";
const NO_HASH: &str = "A package has at least one hash, --hash=sha256:<64 hexadecimal digits>.";

/// Where a comment starts, as `pip` reads one: a `#` at the start of a line or after white space.
fn comment_at(line: &str) -> Option<usize> {
    line.char_indices().find(|&(at, c)| c == '#' && line[..at].chars().next_back().is_none_or(is_space)).map(|(at, _)| at)
}

/// One package of a logical line: `name==version`, an environment marker after `;` that is not
/// kept, then the hashes. `None` for a line without content.
fn hashed_line(line: usize, text: &str) -> Result<Option<Hashed>, &'static str> {
    let words: Vec<&str> = text.split(is_space).filter(|word| !word.is_empty()).collect();
    if words.is_empty() {
        return Ok(None);
    }
    let (requirement, options) = words.split_at(words.iter().position(|word| word.starts_with('-')).unwrap_or(words.len()));
    if requirement.is_empty() {
        return Err(OPTION);
    }
    let requirement = requirement.join(" ");
    let pinned = requirement.split(';').next().unwrap_or_default();
    let (name, version) = pinned.split_once("==").ok_or(NOT_PINNED)?;
    let hash = |option: &&str| -> Result<Sha256Digest, &'static str> {
        let value = option.strip_prefix("--hash=").ok_or(OPTION)?;
        value.strip_prefix("sha256:").ok_or(OTHER_ALGORITHM)?.parse().map_err(|_| HASH_FORMAT)
    };
    let hashes = options.iter().map(hash).collect::<Result<Vec<Sha256Digest>, &'static str>>()?;
    if hashes.is_empty() {
        return Err(NO_HASH);
    }
    Ok(Some(Hashed { line, name: name.trim_matches(is_space).to_owned(), version: version.trim_matches(is_space).to_owned(), hashes }))
}

/// The packages of an allow list written as a requirements file with hashes: `name==version`
/// with one or more `--hash=sha256:<64 hex>`, on the same line or on continuation lines that end
/// with `\`. Comments and empty lines ask for nothing. Every other line is wrong: an option, an
/// address, a package without an exact version or without a hash, a hash of another algorithm.
pub fn hashed(text: &str) -> Result<Vec<Hashed>, Vec<WrongLine>> {
    let mut packages = Vec::new();
    let mut wrong = Vec::new();
    let mut read = |line: usize, logical: &str| match hashed_line(line, logical) {
        Ok(package) => packages.extend(package),
        Err(reason) => wrong.push(WrongLine { line, reason }),
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text).replace("\r\n", "\n");
    let (mut logical, mut first) = (String::new(), 1);
    for (index, line) in text.split(ends_line).enumerate() {
        if logical.is_empty() {
            first = index + 1;
        }
        let content = comment_at(line).map_or(line, |at| &line[..at]);
        // A comment ends a continued line, as for `pip`.
        if let Some(continued) = content.strip_suffix('\\').filter(|_| content.len() == line.len()) {
            logical.push_str(continued);
            continue;
        }
        logical.push_str(content);
        read(first, &logical);
        logical.clear();
    }
    // The last line ends with `\`.
    if !logical.is_empty() {
        read(first, &logical);
    }
    if wrong.is_empty() { Ok(packages) } else { Err(wrong) }
}

/// An allow list in the format that [`hashed`] reads: a package with its version, then one hash on
/// a line, by name and with the hashes sorted.
pub fn write_hashed(rows: &[tenant_packages::Model]) -> String {
    let mut text = String::new();
    for row in rows {
        text.push_str(&format!("{}=={}", row.name, row.version));
        for hash in &row.hashes {
            text.push_str(" \\\n    --hash=sha256:");
            text.push_str(&hex(hash));
        }
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(name: &str, version: &str) -> Pin {
        Pin { name: name.to_owned(), version: version.to_owned() }
    }

    fn allowed(name: &str, version: &str) -> tenant_packages::Model {
        tenant_packages::Model { tenant_id: 1, name: name.to_owned(), version: version.to_owned(), hashes: vec![vec![0; 32]] }
    }

    fn hashed_one(line: usize, name: &str, version: &str, hashes: &[u8]) -> Hashed {
        Hashed { line, name: name.to_owned(), version: version.to_owned(), hashes: hashes.iter().map(|&byte| Sha256Digest([byte; 32])).collect() }
    }

    #[test]
    fn an_allow_list_is_read_as_the_tools_write_it_with_continuation_lines_comments_and_markers() {
        let (a, b, c) = ("aa".repeat(32), "bb".repeat(32), "cc".repeat(32));
        let compiled = format!(
            "\u{feff}#\r\n# This file is autogenerated by pip-compile with Python 3.12\r\n#\r\n\r\ncertifi==2024.8.30 \\\r\n    --hash=sha256:{a} \\\r\n    --hash=sha256:{b}\r\n    # via requests\r\nNumPy==2.1.0 ; python_version >= \"3.10\" and sys_platform == 'win32' \\\r\n    --hash=sha256:{c}\r\nrequests==2.32.3 --hash=sha256:{a} --hash=sha256:{b}  # one line\r\nsix==1.16.0;python_version<'4' \\\r\n  --hash=sha256:{c} \\"
        );
        assert_eq!(hashed(&compiled), Ok(vec![hashed_one(5, "certifi", "2024.8.30", &[0xaa, 0xbb]), hashed_one(9, "NumPy", "2.1.0", &[0xcc]), hashed_one(11, "requests", "2.32.3", &[0xaa, 0xbb]), hashed_one(12, "six", "1.16.0", &[0xcc])]));
        assert_eq!(hashed(""), Ok(Vec::new()));
        assert_eq!(hashed("# nothing\n\n   \n"), Ok(Vec::new()));

        // Each refusal, with the line where the package starts.
        let refused = |text: &str| hashed(text).unwrap_err();
        let cases = [
            ("--index-url https://example.com/simple", OPTION),
            ("-r other.txt", OPTION),
            ("-e ./local", OPTION),
            ("--hash=sha256:{a}", OPTION),
            ("requests==2.32.3 --no-binary :all: --hash=sha256:{a}", OPTION),
            ("requests==2.32.3 --hash sha256:{a}", OPTION),
            ("https://example.com/requests-2.32.3-py3-none-any.whl --hash=sha256:{a}", NOT_PINNED),
            ("requests>=2 --hash=sha256:{a}", NOT_PINNED),
            ("requests==2.32.3 --hash=md5:0123456789abcdef0123456789abcdef", OTHER_ALGORITHM),
            ("requests==2.32.3 --hash=sha256:{A}", HASH_FORMAT),
            ("requests==2.32.3 --hash=sha256:00", HASH_FORMAT),
            ("requests==2.32.3", NO_HASH),
            ("requests==2.32.3 \\\n# a comment ends the line\n    --hash=sha256:{a}", NO_HASH),
        ];
        for (line, reason) in cases {
            let line = line.replace("{a}", &a).replace("{A}", &a.to_uppercase());
            assert_eq!(refused(&line)[0], WrongLine { line: 1, reason }, "{line}");
        }
        let wrong = refused(&format!("# list\nok==1 \\\n  --hash=sha256:{a}\nwrong==1\n\n-r x.txt\n"));
        assert_eq!(wrong, [WrongLine { line: 4, reason: NO_HASH }, WrongLine { line: 6, reason: OPTION }]);
    }

    #[test]
    fn an_allow_list_is_written_with_one_hash_on_a_line_and_read_back_the_same() {
        let rows = [
            tenant_packages::Model { tenant_id: 1, name: "numpy".to_owned(), version: "2.1.0".to_owned(), hashes: vec![vec![0x0c; 32], vec![0xab; 32]] },
            tenant_packages::Model { tenant_id: 1, name: "requests".to_owned(), version: "2.32.3".to_owned(), hashes: vec![vec![0x01; 32]] },
        ];
        let text = write_hashed(&rows);
        assert_eq!(text, format!("numpy==2.1.0 \\\n    --hash=sha256:{} \\\n    --hash=sha256:{}\nrequests==2.32.3 \\\n    --hash=sha256:{}\n", "0c".repeat(32), "ab".repeat(32), "01".repeat(32)));
        assert_eq!(hashed(&text), Ok(vec![hashed_one(1, "numpy", "2.1.0", &[0x0c, 0xab]), hashed_one(4, "requests", "2.32.3", &[0x01])]));
        assert_eq!(write_hashed(&[]), "");
    }

    #[test]
    fn a_line_names_one_package_with_one_exact_version_as_the_runtime_reads_it() {
        let text = "# The packages of the code nodes\r\nRequests == 2.32.0  # HTTP\n\nruamel.yaml==0.18.6\rpython_dateutil==2.9.0.post0\u{2028}zope.interface==7.0+local.1\n";
        assert_eq!(pinned(text), Ok(vec![pin("python-dateutil", "2.9.0.post0"), pin("requests", "2.32.0"), pin("ruamel-yaml", "0.18.6"), pin("zope-interface", "7.0+local.1")]));
        assert_eq!(pinned(""), Ok(Vec::new()));
        assert_eq!(pinned("  \n# nothing\n"), Ok(Vec::new()));
        assert_eq!(normalize("Foo__Bar.-baz"), "foo-bar-baz");

        // Options, addresses, folders, ranges, extras and markers are refused, as a package named twice.
        let lines = ["requests>=2", "requests", "-r other.txt", "--index-url https://example.com", "https://example.com/a.whl", "./local", "requests[socks]==2.32.0", "requests==2.32.0; python_version > '3'", "requests==2.*", "-requests==1", "requests_==1", "a===1", "a==1..2", "a==1 2", "é==1"];
        for line in lines {
            assert_eq!(pinned(line), Err(vec![1]), "{line}");
        }
        assert_eq!(pinned("Requests==1\n\nrequests==2\nruamel.yaml==1\nruamel_yaml==1\n"), Err(vec![3, 5]));
    }

    #[test]
    fn a_test_case_uses_only_packages_of_the_allow_list_with_their_version() {
        let list = [allowed("requests", "2.32.0"), allowed("ruamel-yaml", "0.18.6")];
        assert_eq!(check(None, &list), Ok(Vec::new()));
        assert_eq!(check(Some("ruamel.yaml==0.18.6\nrequests==2.32.0"), &list), Ok(vec![&list[0], &list[1]]));
        let refused = check(Some("Requests==2.31.0\nruamel.yaml==0.18.6\nnumpy==2.0.0"), &list).unwrap_err();
        assert_eq!(refused, Refused::PackageNotAllowed(vec![pin("numpy", "2.0.0"), pin("requests", "2.31.0")]));
        assert_eq!((refused.code(), refused.to_string().contains("numpy==2.0.0, requests==2.31.0")), ("package_not_allowed", true));
        let invalid = check(Some("requests\n"), &list).unwrap_err();
        assert_eq!((invalid.code(), invalid.to_string().ends_with("lines 1.")), ("requirements_invalid", true));
    }
}
