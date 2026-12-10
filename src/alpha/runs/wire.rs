// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a runner and the orchestrator say to each other around the session of a run, on the
//! connection that the runner opened. The messages have the framing of the session protocol.
//!
//! ```text
//! without a certificate:  runner: enrol            orchestrator: enrolled | refused   (closed)
//! with a certificate:     runner: hello            orchestrator: welcome | refused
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
//! Each side treats the other as one that can be taken over: a message is small, is read into
//! these types, and anything else ends the connection.

use alyvix_format::Sha256Digest;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncWrite};

use crate::alpha::entities::enums::Platform;
use crate::alpha::entities::tenant_packages;
use crate::alpha::schemas::{FileName, PackageName, PackageVersion};
use crate::alpha::session::framing::{self, FramingError};

/// The version of these messages. Another version is refused with a clear message. Version 2
/// sends the files of a run after the test case file, which a runner of version 1 would take as
/// bytes of the session.
pub const PROTOCOL_VERSION: u32 = 2;
/// The largest message: a certificate or its request is about one kibibyte, and `start` with the
/// 500 packages that an allow list has at most and the 100 files that a tenant has at most is
/// under 240 kibibytes.
const MAX_MESSAGE_BYTES: u64 = 256 * 1024;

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

/// One Python package of a run: what `requirements.txt` asks for, with the SHA-256 of its file in
/// the allow list of the tenant. Checked when it is read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Package {
    pub name: PackageName,
    pub version: PackageVersion,
    pub sha256: Sha256Digest,
}

impl TryFrom<&tenant_packages::Model> for Package {
    type Error = &'static str;

    fn try_from(row: &tenant_packages::Model) -> Result<Self, Self::Error> {
        let sha256 = <[u8; 32]>::try_from(row.sha256.as_slice()).map_err(|_| "a SHA-256 value has 32 bytes")?;
        Ok(Self { name: PackageName::try_from(row.name.clone())?, version: PackageVersion::try_from(row.version.clone())?, sha256: Sha256Digest(sha256) })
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

pub async fn receive<T: DeserializeOwned>(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<T, WireError> {
    let body = framing::read_message_within(reader, MAX_MESSAGE_BYTES).await?.ok_or(WireError::Closed)?;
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
    async fn the_packages_of_a_run_are_checked_when_they_are_read() {
        let digest = "0f".repeat(32);
        let start = |package: serde_json::Value| json!({"type": "start", "time_limit_ms": 1, "archive_bytes": 1, "packages": [package]});
        let read = |message: serde_json::Value| serde_json::from_value::<FromOrchestrator>(message);

        let Ok(FromOrchestrator::Start { packages, .. }) = read(start(json!({"name": "Ruamel_Yaml", "version": "0.18.6", "sha256": digest}))) else { panic!("a start with a package") };
        assert_eq!((packages[0].name.as_str(), packages[0].version.as_str(), packages[0].sha256.0), ("ruamel-yaml", "0.18.6", [0x0f; 32]));
        for wrong in [json!({"name": "-a", "version": "1", "sha256": digest}), json!({"name": "a", "version": "1 --index-url x", "sha256": digest}), json!({"name": "a", "version": "1", "sha256": "AB".repeat(32)})] {
            assert!(read(start(wrong.clone())).is_err(), "{wrong}");
        }

        // From the allow list of a tenant; a damaged row is no package.
        let row = |sha256: Vec<u8>| tenant_packages::Model { tenant_id: 1, name: "requests".to_owned(), version: "2.32.0".to_owned(), sha256 };
        assert_eq!(Package::try_from(&row(vec![1; 32])).unwrap().sha256, Sha256Digest([1; 32]));
        assert!(Package::try_from(&row(vec![1; 31])).is_err());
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
