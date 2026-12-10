// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Python packages that the code nodes of a test case ask for in `requirements.txt`, and the
//! allow list of a tenant that they must be in.
//!
//! A line is read with the rule of the runtime (`alyvix.testcase.pinned`): one package of the
//! package index with one exact version, `name==1.2.3`, each package once; an empty line and a
//! comment ask for nothing. Names are compared as the package index compares them (PEP 503):
//! letters in lower case, and every run of `-`, `_` and `.` as one `-`.

use std::fmt;

use crate::alpha::entities::tenant_packages;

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

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(name: &str, version: &str) -> Pin {
        Pin { name: name.to_owned(), version: version.to_owned() }
    }

    fn allowed(name: &str, version: &str) -> tenant_packages::Model {
        tenant_packages::Model { tenant_id: 1, name: name.to_owned(), version: version.to_owned(), sha256: vec![0; 32] }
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
