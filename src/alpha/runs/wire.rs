// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a runner and the orchestrator say to each other around the session of a run, on the
//! connection that the runner opened. The messages have the framing of the session protocol.
//!
//! ```text
//! without a certificate:  runner: enrol            orchestrator: enrolled | refused   (closed)
//! with a certificate:     runner: hello            orchestrator: welcome | refused
//!   before the first run: orchestrator: prepare    runner: prepared   (once for each package
//!                         list that the schedules of the tenant need now)
//!   while idle:           orchestrator: ping       runner: pong (it may ask a new certificate)
//!   one run:              orchestrator: start (with the packages and the files of the run),
//!                         then the bytes of the test case file, then the bytes of each file
//!                         runner: installs the packages when the run has some
//!                         runner: started | failed
//!                         ... the session of the run, relayed to the runtime ...
//!                         runner: the event `runner.ended`
//!                         orchestrator: send_report    runner: the bytes of the report   (closed)
//! ```
//!
//! Each side treats the other as one that can be taken over: a message has a size limit for each
//! direction ([`Message`]), is read into these types, and anything else ends the connection.

use std::time::Duration;

use alyvix_format::Sha256Digest;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncWrite};

use crate::alpha::entities::enums::Platform;
use crate::alpha::entities::tenant_packages;
use crate::alpha::schemas::{FileName, PackageHashes, PackageName, PackageVersion};
use crate::alpha::session::framing::{self, FramingError};

/// The version of these messages. Another version is refused with a clear message. Version 2
/// sends the files of a run after the test case file, which a runner of version 1 would take as
/// bytes of the session. Version 3 sends every hash of a package (`hashes`), which a runner of
/// version 2 cannot read. Version 4 prepares the package lists of the tenant when a runner
/// connects (`prepare`, `prepared`), and `hello` says whether the browser starts with its
/// sandbox.
pub const PROTOCOL_VERSION: u32 = 4;

/// The code of the refusal of an enrolment that may pass later: `runners.json` does not declare
/// the token yet, or the runner is declared but its tenant does not exist yet, or the server has
/// not read a valid `runners.json` yet. The runner
/// tries again by itself; any other refusal of its enrolment ends it.
pub const ENROLMENT_WAITING: &str = "enrolment_waiting";

/// How long a runner gives the installation of a package list: the runtime gives its installer
/// 30 minutes, and the runner has a second timer a minute later.
pub const INSTALL_TIME_LIMIT: Duration = Duration::from_secs(31 * 60);

/// The messages of one direction, with the largest one that the side that reads them takes.
pub trait Message: DeserializeOwned {
    const MAX_BYTES: u64;
}

impl Message for FromRunner {
    /// The orchestrator reads `enrol` before it knows the runner, so the limit stays small: a
    /// certificate request is about one kibibyte.
    const MAX_BYTES: u64 = 256 * 1024;
}

impl Message for FromOrchestrator {
    /// The runner reads only from the server that it verified. The largest message is `start`
    /// with the 500 packages that an allow list has at most, each with 256 hashes, and the 100
    /// files that a tenant has at most: 500 x (256 x 67 bytes for a quoted hash and its comma +
    /// about 250 bytes of name and version) is about 8.7 million bytes, and 100 x about 310
    /// bytes of a file name and its size is 31 thousand: under 9 MiB.
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
}

/// It has no `Debug`: `enrol` holds the one-time token.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromRunner {
    Enrol {
        protocol_version: u32,
        token: String,
        request_pem: String,
    },
    Hello {
        protocol_version: u32,
        executable_version: String,
        /// `None`: the runtime is not installed, and no run can start there.
        runtime_version: Option<String>,
        platform: Platform,
        capabilities: Vec<String>,
        /// `true`: the browser of the test cases starts with its sandbox; `false`: only without
        /// it; `None`: it does not start, or the runtime is not installed.
        browser_sandbox: Option<bool>,
    },
    /// The answer to `prepare`. `code`: `None` when the list is installed.
    Prepared {
        code: Option<NotPrepared>,
    },
    Pong {
        /// A certificate request, when the certificate of the runner is near its end.
        renew: Option<String>,
    },
    Started,
    /// The run could not start on the runner.
    Failed {
        code: String,
        message: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromOrchestrator {
    Enrolled(Certificate),
    Refused {
        code: String,
        message: String,
    },
    Welcome {
        name: String,
        /// How many connections the runner keeps open: one for each run at the same time.
        slots: u32,
        heartbeat_seconds: u32,
    },
    /// A package list that the runner installs before the connection takes a run.
    Prepare {
        packages: Vec<Package>,
    },
    Ping,
    Renewed(Certificate),
    Start {
        time_limit_ms: u64,
        /// The size of the test case file, which follows this message.
        archive_bytes: u64,
        /// The Python packages of the test case, which the runner installs before the run. Not
        /// sent when there are none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        packages: Vec<Package>,
        /// The files of the file parameters, whose bytes follow the test case file in this
        /// order. Not sent when there are none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<FileHeader>,
    },
    SendReport,
}

/// One Python package of a run: what `requirements.txt` asks for, with the SHA-256 of each of its
/// files in the allow list of the tenant. Checked when it is read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Package {
    pub name: PackageName,
    pub version: PackageVersion,
    pub hashes: PackageHashes,
}

impl TryFrom<&tenant_packages::Model> for Package {
    type Error = &'static str;

    fn try_from(row: &tenant_packages::Model) -> Result<Self, Self::Error> {
        let hashes = row.hashes.iter().map(|hash| <[u8; 32]>::try_from(hash.as_slice()).map(Sha256Digest).map_err(|_| "a SHA-256 value has 32 bytes")).collect::<Result<Vec<Sha256Digest>, &'static str>>()?;
        Ok(Self { name: PackageName::try_from(row.name.clone())?, version: PackageVersion::try_from(row.version.clone())?, hashes: PackageHashes::try_from(hashes)? })
    }
}

/// Why a runner did not install a package list: the code with which a run of the list fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotPrepared {
    #[serde(rename = "packages_unavailable")]
    Unavailable,
    #[serde(rename = "packages_hash_mismatch")]
    HashMismatch,
    #[serde(rename = "packages_time_limit")]
    TimeLimit,
}

impl NotPrepared {
    /// The code of a run that fails for it.
    pub fn code(self) -> &'static str {
        match self {
            Self::Unavailable => "packages_unavailable",
            Self::HashMismatch => "packages_hash_mismatch",
            Self::TimeLimit => "packages_time_limit",
        }
    }
}

/// A file of a file parameter of a run: its name, checked when it is read, and its size. The
/// runner writes it at [`crate::alpha::runs::run::file_path`]: no path comes from a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHeader {
    pub file_name: FileName,
    pub size_bytes: u64,
}

/// A client certificate that the orchestrator signed.
#[derive(Debug, Serialize, Deserialize)]
pub struct Certificate {
    pub certificate_pem: String,
    /// The end of its life, in seconds of Unix time: the runner renews it before.
    pub not_after: i64,
}

/// The parameters of the event `runner.ended`, which a runner sends when the process of a run
/// ended. It has the shape of an event of the session, because it comes where one is awaited.
#[derive(Debug, Serialize, Deserialize)]
pub struct Ended {
    /// The runner killed the run at its time limit.
    pub timed_out: bool,
    /// The size of the report file that the runner holds for this run.
    pub report_bytes: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("the connection was closed")]
    Closed,
    #[error("a message is not of the protocol: {0}")]
    NotProtocol(#[from] serde_json::Error),
    #[error(transparent)]
    Framing(#[from] FramingError),
}

pub async fn send(writer: &mut (impl AsyncWrite + Unpin), message: &impl Serialize) -> std::io::Result<()> {
    let body = serde_json::to_vec(message).map_err(std::io::Error::other)?;
    framing::write_message(writer, &body).await
}

pub async fn receive<T: Message>(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<T, WireError> {
    let body = framing::read_message_within(reader, T::MAX_BYTES).await?.ok_or(WireError::Closed)?;
    Ok(serde_json::from_slice(&body)?)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::io::BufReader;

    use super::*;

    #[tokio::test]
    async fn messages_have_a_type_and_a_large_or_unknown_one_is_refused() {
        let mut bytes = Vec::new();
        send(&mut bytes, &FromOrchestrator::Start { time_limit_ms: 1000, archive_bytes: 3, packages: Vec::new(), files: Vec::new() }).await.unwrap();
        send(&mut bytes, &json!({"type": "dance"})).await.unwrap();
        send(&mut bytes, &json!({"type": "pong", "renew": "x".repeat(300_000)})).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains(r#"{"type":"start","time_limit_ms":1000,"archive_bytes":3}"#), "{text}");

        let mut reader = BufReader::new(bytes.as_slice());
        assert!(matches!(receive(&mut reader).await.unwrap(), FromOrchestrator::Start { time_limit_ms: 1000, archive_bytes: 3, packages, files } if packages.is_empty() && files.is_empty()));
        assert!(matches!(receive::<FromOrchestrator>(&mut reader).await, Err(WireError::NotProtocol(_))));
        assert!(matches!(receive::<FromRunner>(&mut reader).await, Err(WireError::Framing(FramingError::TooLarge(_)))));
        assert!(matches!(receive::<FromRunner>(&mut BufReader::new(&b""[..])).await, Err(WireError::Closed)));
    }

    #[tokio::test]
    async fn the_largest_start_is_sent_and_read() {
        let hashes: Vec<String> = (0..256_u32).map(|number| format!("{number:064x}")).collect();
        let packages: Vec<serde_json::Value> = (0..500).map(|number| json!({"name": format!("p{number}{}", "x".repeat(95)), "version": "1".repeat(100), "hashes": hashes})).collect();
        let files: Vec<serde_json::Value> = (0..100).map(|_| json!({"file_name": "é".repeat(127) + "x", "size_bytes": u64::MAX})).collect();
        let start: FromOrchestrator = serde_json::from_value(json!({"type": "start", "time_limit_ms": u64::MAX, "archive_bytes": u64::MAX, "packages": packages, "files": files})).unwrap();
        let mut bytes = Vec::new();
        send(&mut bytes, &start).await.unwrap();
        assert!(bytes.len() > 8_000_000 && (bytes.len() as u64) < 9 * 1024 * 1024, "{}", bytes.len());
        let Ok(FromOrchestrator::Start { packages, files, .. }) = receive(&mut BufReader::new(bytes.as_slice())).await else { panic!("the start was not read") };
        assert_eq!((packages.len(), packages[499].hashes.as_slice().len(), files.len()), (500, 256, 100));
    }

    #[tokio::test]
    async fn the_packages_of_a_run_are_checked_when_they_are_read() {
        let digest = "0f".repeat(32);
        let start = |package: serde_json::Value| json!({"type": "start", "time_limit_ms": 1, "archive_bytes": 1, "packages": [package]});
        let read = |message: serde_json::Value| serde_json::from_value::<FromOrchestrator>(message);

        let Ok(FromOrchestrator::Start { packages, .. }) = read(start(json!({"name": "Ruamel_Yaml", "version": "0.18.6", "hashes": [digest, "01".repeat(32)]}))) else { panic!("a start with a package") };
        assert_eq!((packages[0].name.as_str(), packages[0].version.as_str(), packages[0].hashes.as_slice()), ("ruamel-yaml", "0.18.6", [Sha256Digest([0x01; 32]), Sha256Digest([0x0f; 32])].as_slice()));
        let wrong = [
            json!({"name": "-a", "version": "1", "hashes": [digest]}),
            json!({"name": "a", "version": "1 --index-url x", "hashes": [digest]}),
            json!({"name": "a", "version": "1", "hashes": ["AB".repeat(32)]}),
            json!({"name": "a", "version": "1", "hashes": []}),
            json!({"name": "a", "version": "1", "sha256": digest}),
        ];
        for wrong in wrong {
            assert!(read(start(wrong.clone())).is_err(), "{wrong}");
        }

        // From the allow list of a tenant; a damaged row is no package.
        let row = |hashes: Vec<Vec<u8>>| tenant_packages::Model { tenant_id: 1, name: "requests".to_owned(), version: "2.32.0".to_owned(), hashes };
        assert_eq!(Package::try_from(&row(vec![vec![2; 32], vec![1; 32]])).unwrap().hashes.as_slice(), [Sha256Digest([1; 32]), Sha256Digest([2; 32])]);
        for damaged in [vec![vec![1; 31]], vec![], vec![vec![1; 32], vec![1; 32]]] {
            assert!(Package::try_from(&row(damaged)).is_err());
        }
    }

    #[test]
    fn a_prepared_list_answers_with_one_of_the_codes_of_a_run_or_with_none() {
        let read = |message: serde_json::Value| serde_json::from_value::<FromRunner>(message);
        assert!(matches!(read(json!({"type": "prepared", "code": null})), Ok(FromRunner::Prepared { code: None })));
        assert!(matches!(read(json!({"type": "prepared", "code": "packages_hash_mismatch"})), Ok(FromRunner::Prepared { code: Some(NotPrepared::HashMismatch) })));
        assert!(read(json!({"type": "prepared", "code": "run_time_limit"})).is_err());
        for code in [NotPrepared::Unavailable, NotPrepared::HashMismatch, NotPrepared::TimeLimit] {
            assert_eq!(serde_json::to_value(code).unwrap(), json!(code.code()));
        }
        let Ok(FromOrchestrator::Prepare { packages }) = serde_json::from_value(json!({"type": "prepare", "packages": [{"name": "a", "version": "1", "hashes": ["0f".repeat(32)]}]})) else { panic!("a prepare") };
        assert_eq!(packages[0].name.as_str(), "a");
    }

    #[test]
    fn the_files_of_a_run_are_names_and_sizes_and_never_a_path() {
        let start = |file: serde_json::Value| serde_json::from_value::<FromOrchestrator>(json!({"type": "start", "time_limit_ms": 1, "archive_bytes": 1, "files": [file]}));
        let Ok(FromOrchestrator::Start { files, .. }) = start(json!({"file_name": "Kunden 2026.csv", "size_bytes": 12})) else { panic!("a start with a file") };
        assert_eq!((files[0].file_name.as_str(), files[0].size_bytes), ("Kunden 2026.csv", 12));
        for wrong in ["../x.csv", "a/b", "a\\b", "C:x", "..", "", "con.txt", "x.csv.", "x\u{0}"] {
            assert!(start(json!({"file_name": wrong, "size_bytes": 1})).is_err(), "{wrong:?}");
        }
        assert!(start(json!({"file_name": "x", "size_bytes": -1})).is_err());
    }
}
