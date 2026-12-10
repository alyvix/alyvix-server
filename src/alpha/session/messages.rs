// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The messages of the session protocol that a run of the server uses, as the schemas of the
//! runtime write them (`spec/session-protocol.md` of the runtime repository). What the runtime
//! sends is read into these types and nothing else of it is used.

use std::collections::BTreeMap;

use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::alpha::entities::enums::{Platform, RunExit};
use crate::secrets::SecretString;
use crate::version::SERVER_VERSION;

/// The version of the protocol that the server speaks.
pub const PROTOCOL_VERSION: u32 = 1;
/// The event that ends a run.
pub const RUN_FINISHED: &str = "run.finished";

#[derive(Serialize)]
pub struct Initialize {
    protocol_version: u32,
    host: Host,
}

#[derive(Serialize)]
struct Host {
    name: &'static str,
    version: &'static str,
}

impl Default for Initialize {
    fn default() -> Self {
        Self { protocol_version: PROTOCOL_VERSION, host: Host { name: "alyvix-server", version: SERVER_VERSION } }
    }
}

#[derive(Debug, Deserialize)]
pub struct Initialized {
    pub protocol_version: u32,
    pub runtime_version: String,
    pub platform: Platform,
    /// What the process can give to nodes on its machine.
    pub capabilities: Vec<String>,
}

#[derive(Serialize)]
pub struct Load<'a> {
    /// The test case file, in the working folder of the run.
    pub path: &'a str,
}

/// Who started a run, as the report of the run says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Manual,
    Schedule,
}

/// The `run` command. It has no `Debug`: it holds the secrets of the run.
#[derive(Serialize)]
pub struct RunOptions {
    pub trigger: Trigger,
    /// The name stored by the server, written in the report.
    pub testcase_name: String,
    /// Values of the parameters that are not secrets and not files, by name.
    pub arguments: Map<String, Value>,
    /// The only place where a secret travels.
    #[serde(serialize_with = "exposed")]
    pub secrets: BTreeMap<String, SecretString>,
    /// Paths of the files of the file parameters, by name.
    pub files: BTreeMap<String, String>,
    pub report_dir: String,
    pub store_screenshots: bool,
}

fn exposed<S: Serializer>(secrets: &BTreeMap<String, SecretString>, serializer: S) -> Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(Some(secrets.len()))?;
    for (name, secret) in secrets {
        map.serialize_entry(name, secret.expose())?;
    }
    map.end()
}

#[derive(Debug, Deserialize)]
pub struct Started {
    pub run_id: Uuid,
}

#[derive(Debug, Deserialize)]
pub struct RunFinished {
    pub run_id: Uuid,
    pub exit: RunExit,
    pub state: u8,
    pub duration_us: u64,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    /// The report file, when the run wrote one.
    pub report_path: Option<String>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_run_command_has_the_names_of_the_protocol_and_the_secrets_in_clear() {
        let options = RunOptions {
            trigger: Trigger::Schedule,
            testcase_name: "login".to_owned(),
            arguments: Map::from_iter([("user".to_owned(), json!("ada"))]),
            secrets: BTreeMap::from([("password".to_owned(), SecretString::new("s3cret"))]),
            files: BTreeMap::new(),
            report_dir: "report".to_owned(),
            store_screenshots: true,
        };
        assert_eq!(
            serde_json::to_value(&options).unwrap(),
            json!({
                "trigger": "schedule", "testcase_name": "login", "arguments": {"user": "ada"},
                "secrets": {"password": "s3cret"}, "files": {}, "report_dir": "report", "store_screenshots": true,
            })
        );
        assert_eq!(serde_json::to_value(Initialize::default()).unwrap()["host"]["name"], "alyvix-server");
        assert_eq!(serde_json::to_value(Trigger::Manual).unwrap(), "manual");
    }

    #[test]
    fn the_end_of_a_run_is_read_with_or_without_a_failure() {
        let run_id = "0198c0de-0000-7000-8000-000000000001";
        let ok: RunFinished =
            serde_json::from_value(json!({"run_id": run_id, "exit": "ok", "state": 0, "duration_us": 1500})).unwrap();
        assert_eq!((ok.exit, ok.state, ok.duration_us, ok.report_path), (RunExit::Ok, 0, 1500, None));
        let failed: RunFinished = serde_json::from_value(json!({
            "run_id": run_id, "exit": "failed", "state": 3, "duration_us": 9, "error_code": "locator_not_found",
            "error_message": "The button was not found.", "report_path": "report/run.alyvix-report",
        }))
        .unwrap();
        assert_eq!(failed.error_code.as_deref(), Some("locator_not_found"));
        assert_eq!(failed.error_message.as_deref(), Some("The button was not found."));
        // A value that is not of the protocol is refused, not guessed.
        assert!(serde_json::from_value::<RunFinished>(json!({"run_id": run_id, "exit": "fine", "state": 0, "duration_us": 1})).is_err());
        assert!(serde_json::from_value::<Initialized>(json!({"protocol_version": 1, "runtime_version": "1", "platform": "amiga", "capabilities": []})).is_err());
    }
}
