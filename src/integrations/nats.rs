// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Publication of the measures on NATS as InfluxDB line protocol (`nats_influxdb_version` 1), and
//! of the lines of version 2 that the runs of the new test cases make (`alpha::publication`).
//!
//! One connection per channel is kept open and reused; it is dropped on failure and when the
//! channel is changed or deleted, and opened again by the next publication. The CA, certificate
//! and key of a channel come from the secrets store and stay in memory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use async_nats::connection::State;
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use crate::pki;
use crate::pyjson::{py_str, truthy};
use crate::secrets::{SecretKey, Secrets};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest wait for a channel when the lines of version 2 of a run are sent: the connection
/// and the flush each have [`CONNECT_TIMEOUT`].
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(20);
const LINE_PROTOCOL_V1: i32 = 1;

#[derive(Debug, Clone)]
pub struct NatsChannel {
    pub id: i32,
    pub nats_ip_port: String,
    pub nats_subject_name: String,
    pub nats_influxdb_version: i32,
}

/// `(ca, private key, public certificate)` files of a channel in the previous versions; read only
/// by the upgrade, which moves them into the secrets store.
pub fn channel_cert_files(cert_dir: &Path, channel_id: i32) -> (PathBuf, PathBuf, PathBuf) {
    let folder = channel_dir(cert_dir, channel_id);
    (
        folder.join(format!("ca_channel_{channel_id}.pem")),
        folder.join(format!("private_channel_{channel_id}.key")),
        folder.join(format!("public_channel_{channel_id}.pem")),
    )
}

pub fn channel_dir(cert_dir: &Path, channel_id: i32) -> PathBuf {
    cert_dir.join(format!("channel_{channel_id}"))
}

/// A measurement name of the line protocol: a comma would begin a tag, a space the fields, and
/// a line end another line.
fn escape(value: &str) -> String {
    value.replace(['\r', '\n'], " ").replace(',', "\\,").replace(' ', "\\ ")
}

/// A tag value of the line protocol: as a measurement name, and an equals sign is escaped too.
fn escape_tag(value: &str) -> String {
    escape(value).replace('=', "\\=")
}

/// The subject of the lines of version 2: the one of the channel and `.v2`. A consumer of version
/// 1, which subscribes to the subject of the channel, never gets them.
pub fn subject_v2(channel: &NatsChannel) -> String {
    format!("{}.v2", channel.nats_subject_name)
}

/// A JSON number as Python sees it: an int or a float. Booleans count as 0 and 1.
#[derive(Debug, Clone, Copy)]
enum PyNumber {
    Int(i64),
    Float(f64),
}

impl PyNumber {
    fn of(value: &Value) -> Option<Self> {
        match value {
            Value::Bool(flag) => Some(Self::Int(i64::from(*flag))),
            Value::Number(number) => number
                .as_i64()
                .map(Self::Int)
                .or_else(|| number.as_f64().map(Self::Float)),
            _ => None,
        }
    }

    /// `int(cumulative + self)`.
    fn add_to(self, cumulative: i64) -> i64 {
        match self {
            Self::Int(int) => cumulative.saturating_add(int),
            Self::Float(float) => (cumulative as f64 + float).trunc() as i64,
        }
    }
}

/// `value == -1` in Python.
fn is_minus_one(value: Option<&Value>) -> bool {
    value
        .and_then(PyNumber::of)
        .is_some_and(|number| match number {
            PyNumber::Int(int) => int == -1,
            PyNumber::Float(float) => float == -1.0,
        })
}

fn get_str(perf: &Map<String, Value>, key: &str) -> String {
    py_str(perf.get(key).unwrap_or(&Value::Null))
}

/// One line per transaction: `measurement,<tags> <fields> <timestamp>`.
///
/// measurement: test case alias (or name); tags: domain, username, host, transaction_name,
/// transaction_group (optional), state; fields: warning/critical thresholds (optional),
/// timeout_threshold, performance, accuracy (optional), cumulative, error_level, run_code, records
/// (optional); timestamp: the transaction epoch in ns, or now when the test case was not executed.
pub fn build_line_protocol_v1(performances: &[Map<String, Value>], now_ns: u128) -> Result<Vec<String>> {
    let current_timestamp = now_ns.to_string();
    let mut messages = Vec::with_capacity(performances.len());
    let mut cumulative: i64 = 0;

    for perf in performances {
        let mut not_executed = false;
        let group_msg = match perf.get("transaction_group") {
            None | Some(Value::Null) => String::new(),
            Some(group) => format!(",transaction_group={}", escape_tag(&py_str(group))),
        };

        let optional_field = |key: &str, name: &str| match perf.get(key) {
            None | Some(Value::Null) => String::new(),
            Some(value) => format!(",{name}={}", py_str(value)),
        };
        let msg_warning = optional_field("transaction_warning_ms", "warning_threshold");
        let msg_critical = optional_field("transaction_critical_ms", "critical_threshold");
        let timeout_ms = perf.get("transaction_timeout_ms");
        let msg_timeout = format!(",timeout_threshold={}", get_str(perf, "transaction_timeout_ms"));

        let timestamp = if is_minus_one(perf.get("timestamp_epoch")) {
            not_executed = true;
            current_timestamp.clone()
        } else {
            get_str(perf, "timestamp_epoch")
        };

        let performance_ms = perf.get("transaction_performance_ms");
        let msg_perf = if !is_minus_one(performance_ms) {
            format!(",performance={}", get_str(perf, "transaction_performance_ms"))
        } else if !not_executed {
            format!(",performance={}", get_str(perf, "transaction_timeout_ms"))
        } else {
            String::new()
        };

        let accuracy = perf.get("transaction_accuracy_ms");
        let accuracy_msg = match accuracy {
            None | Some(Value::Null) => String::new(),
            Some(_) if is_minus_one(accuracy) => String::new(),
            Some(value) => format!(",accuracy={}", py_str(value)),
        };

        let performance_is_set =
            !is_minus_one(performance_ms) && !matches!(performance_ms, None | Some(Value::Null));
        let added = if performance_is_set {
            performance_ms
        } else if !not_executed {
            timeout_ms
        } else {
            None
        };
        if performance_is_set || !not_executed {
            let number = added
                .and_then(PyNumber::of)
                .ok_or_else(|| anyhow!("unsupported operand for the cumulative time"))?;
            cumulative = number.add_to(cumulative);
        }
        let msg_cumsum = format!(",cumulative={cumulative}");

        let records_msg = match perf.get("transaction_record_extract") {
            Some(records) if truthy(records) => format!(
                ",records=\"{}\"",
                py_str(records).replace('\\', "\\\\").replace('"', "\\\"")
            ),
            _ => String::new(),
        };

        let test_name = ["test_case_alias", "test_case_name"]
            .iter()
            .filter_map(|key| perf.get(*key))
            .find(|value| truthy(value))
            .map(py_str)
            .unwrap_or_default();
        let message = format!(
            "{},domain={},username={},host={},transaction_name={}{group_msg},state={} \
             {msg_warning}{msg_critical}{msg_timeout}{msg_perf}{accuracy_msg}{msg_cumsum}\
             ,error_level={},run_code=\"{}\"",
            escape(&test_name),
            escape_tag(&get_str(perf, "domain")),
            escape_tag(&get_str(perf, "username")),
            escape_tag(&get_str(perf, "hostname")),
            escape_tag(&get_str(perf, "transaction_name")),
            get_str(perf, "transaction_exit"),
            get_str(perf, "transaction_state"),
            get_str(perf, "test_case_execution_code"),
        )
        .replace(" ,", " ");
        messages.push(format!("{message}{records_msg} {timestamp}"));
    }
    Ok(messages)
}

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0)
}

/// Open connection of a channel, with the address it was opened for.
type Slot = Arc<Mutex<Option<(String, async_nats::Client)>>>;

pub struct NatsPublisher {
    secrets: Secrets,
    slots: Mutex<HashMap<i32, Slot>>,
}

impl NatsPublisher {
    pub fn new(secrets: Secrets) -> Self {
        Self {
            secrets,
            slots: Mutex::new(HashMap::new()),
        }
    }

    async fn slot(&self, channel_id: i32) -> Slot {
        Arc::clone(self.slots.lock().await.entry(channel_id).or_default())
    }

    async fn connect(&self, channel: &NatsChannel) -> Result<async_nats::Client> {
        let read = |key: SecretKey, what: &'static str| async move {
            self.secrets.get(key).await?.with_context(|| format!("no {what} stored for NATS channel {}", channel.id))
        };
        let ca = read(SecretKey::NatsCa(channel.id), "CA certificate").await?;
        let certificate = read(SecretKey::NatsCertificate(channel.id), "client certificate").await?;
        let key = read(SecretKey::NatsKey(channel.id), "private key").await?;
        let tls = pki::client_config_from_pem(ca.expose(), Some((certificate.expose(), key.expose())))?;
        async_nats::ConnectOptions::new()
            .tls_client_config(tls)
            .require_tls(true)
            .connection_timeout(CONNECT_TIMEOUT)
            .max_reconnects(1)
            // Failures are reported by connect/publish and logged by the caller.
            .event_callback(|_| async {})
            .connect(format!("tls://{}", channel.nats_ip_port))
            .await
            .with_context(|| format!("connect to {}", channel.nats_ip_port))
    }

    async fn send(
        &self,
        slot: &mut Option<(String, async_nats::Client)>,
        channel: &NatsChannel,
        subject: &str,
        messages: Vec<String>,
    ) -> Result<()> {
        let reusable = slot.as_ref().is_some_and(|(address, client)| {
            *address == channel.nats_ip_port && client.connection_state() == State::Connected
        });
        if !reusable {
            close(slot.take()).await;
            *slot = Some((channel.nats_ip_port.clone(), self.connect(channel).await?));
        }
        let Some((_, client)) = slot.as_ref() else {
            bail!("no NATS connection");
        };
        for message in messages {
            client
                .publish(subject.to_owned(), message.into())
                .await?;
        }
        tokio::time::timeout(CONNECT_TIMEOUT, client.flush())
            .await
            .context("flush timed out")??;
        Ok(())
    }

    pub async fn publish(&self, channel: &NatsChannel, performances: &[Map<String, Value>]) {
        if channel.nats_influxdb_version != LINE_PROTOCOL_V1 {
            return;
        }
        let slot = self.slot(channel.id).await;
        let mut guard = slot.lock().await;
        let result = match build_line_protocol_v1(performances, now_ns()) {
            Ok(messages) => self.send(&mut guard, channel, &channel.nats_subject_name, messages).await,
            Err(err) => Err(err),
        };
        if let Err(err) = result {
            close(guard.take()).await;
            tracing::error!(
                "Unable to publish the measures on NATS channel {}: {err:#}",
                channel.id
            );
        }
    }

    /// Publishes the lines of version 2 of a run on [`subject_v2`], whatever version the channel
    /// names: the subject keeps them apart from version 1. A failure is logged once for the run.
    pub async fn publish_v2(&self, channel: &NatsChannel, lines: Vec<String>) {
        if lines.is_empty() {
            return;
        }
        let slot = self.slot(channel.id).await;
        let mut guard = slot.lock().await;
        let sent = tokio::time::timeout(PUBLISH_TIMEOUT, self.send(&mut guard, channel, &subject_v2(channel), lines)).await;
        let result = sent.unwrap_or_else(|_| Err(anyhow!("no answer within {} seconds", PUBLISH_TIMEOUT.as_secs())));
        if let Err(err) = result {
            close(guard.take()).await;
            tracing::error!("Unable to publish a run on NATS channel {}: {err:#}", channel.id);
        }
    }

    /// Close the connection of a channel; the next publication opens a new one.
    pub async fn invalidate(&self, channel_id: i32) {
        let slot = self.slot(channel_id).await;
        let mut guard = slot.lock().await;
        close(guard.take()).await;
    }

    pub async fn close_all(&self) {
        let ids: Vec<i32> = self.slots.lock().await.keys().copied().collect();
        for channel_id in ids {
            self.invalidate(channel_id).await;
        }
    }
}

async fn close(connection: Option<(String, async_nats::Client)>) {
    if let Some((_, client)) = connection
        && let Err(err) = client.drain().await
    {
        tracing::debug!("Error while closing a NATS connection: {err}");
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::process::{Child, Command, Stdio};

    use futures_util::StreamExt;
    use serde_json::json;

    use super::*;
    use crate::pki::InternalCa;
    use crate::secrets::SecretString;
    use crate::secrets::testing::TempStore;

    /// A NATS server of a test, ended when it is dropped.
    struct NatsServer(Child);

    impl Drop for NatsServer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Both versions of the line protocol through a real NATS server that takes only the clients
    /// with a certificate of its authority. It needs the program `nats-server` on the path, so
    /// it runs where the workflow installs it.
    #[tokio::test]
    #[ignore = "needs the program nats-server on the path"]
    async fn the_lines_of_both_versions_reach_a_nats_server_that_asks_for_a_certificate() {
        let authority = InternalCa::for_tests();
        let (server, client) = (authority.issue_server().unwrap(), authority.issue_client("alyvix-server").unwrap());
        let (folder, store) = TempStore::new();
        let file = |name: &str, text: &str| {
            std::fs::write(folder.0.join(name), text).unwrap();
            // The configuration of NATS takes a slash on Windows too.
            folder.0.join(name).display().to_string().replace('\\', "/")
        };
        // A port that is free now.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let settings = format!(
            "host: 127.0.0.1\nport: {port}\ntls {{\n  cert_file: \"{}\"\n  key_file: \"{}\"\n  ca_file: \"{}\"\n  verify: true\n}}\n",
            file("server.crt", &server.certificate_pem),
            file("server.key", server.key_pem.expose()),
            file("ca.crt", authority.certificate_pem()),
        );
        let settings = file("nats.conf", &settings);
        let _server = NatsServer(Command::new("nats-server").args(["--config", &settings]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("the program nats-server starts"));

        let secrets = Secrets::new(store);
        for (key, value) in [(SecretKey::NatsCa(1), authority.certificate_pem()), (SecretKey::NatsCertificate(1), client.certificate_pem.as_str()), (SecretKey::NatsKey(1), client.key_pem.expose())] {
            secrets.put(key, SecretString::new(value)).await.unwrap();
        }
        let address = format!("127.0.0.1:{port}");
        let connect = |certificate: Option<(&str, &str)>| {
            let tls = pki::client_config_from_pem(authority.certificate_pem(), certificate).unwrap();
            async_nats::ConnectOptions::new().tls_client_config(tls).require_tls(true).connection_timeout(CONNECT_TIMEOUT).connect(format!("tls://{address}"))
        };
        // The server needs a moment to listen.
        let mut reader = None;
        for _ in 0..50 {
            match connect(Some((&client.certificate_pem, client.key_pem.expose()))).await {
                Ok(connected) => {
                    reader = Some(connected);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
        let reader = reader.expect("a client with the certificate connects");
        assert!(connect(None).await.is_err(), "a client without a certificate must be refused");

        let channel = NatsChannel { id: 1, nats_ip_port: address, nats_subject_name: "alyvix.measures".to_owned(), nats_influxdb_version: 1 };
        let mut arrived = reader.subscribe("alyvix.measures.>".to_owned()).await.unwrap();
        let mut old = reader.subscribe("alyvix.measures".to_owned()).await.unwrap();
        reader.flush().await.unwrap();

        let performances = vec![
            perf(json!({
                "test_case_alias": "my test", "domain": "DOM", "username": "user", "hostname": "host1", "transaction_name": "step one",
                "transaction_exit": "ok", "transaction_timeout_ms": 5000, "transaction_performance_ms": 1234, "transaction_state": 0,
                "test_case_execution_code": "RC1", "timestamp_epoch": 1700000000000000000_i64
            })),
            perf(json!({
                "test_case_alias": "my test", "domain": "DOM", "username": "user", "hostname": "host1", "transaction_name": "step two",
                "transaction_exit": "fail", "transaction_timeout_ms": 5000, "transaction_performance_ms": -1, "transaction_state": 2,
                "test_case_execution_code": "RC1", "timestamp_epoch": 1700000000500000000_i64
            })),
        ];
        let publisher = NatsPublisher::new(secrets);
        publisher.publish(&channel, &performances).await;
        // The second publication goes through the connection that the first one opened.
        let new = "alyvix_measure,measure=open_login duration_us=1200i,run_id=\"r1\" 1700000000000000000".to_owned();
        publisher.publish_v2(&channel, vec![new.clone()]).await;

        /// The subject and the text of the next message.
        async fn next(subscriber: &mut async_nats::Subscriber) -> Option<(String, String)> {
            let message = tokio::time::timeout(CONNECT_TIMEOUT, subscriber.next()).await.expect("a message arrives in time");
            message.map(|message| (message.subject.to_string(), String::from_utf8(message.payload.to_vec()).unwrap()))
        }
        let expected = build_line_protocol_v1(&performances, 0).unwrap();
        for line in &expected {
            assert_eq!(next(&mut old).await, Some(("alyvix.measures".to_owned(), line.clone())));
        }
        assert_eq!(next(&mut arrived).await, Some(("alyvix.measures.v2".to_owned(), new)));
        publisher.close_all().await;
    }

    fn perf(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn a_name_cannot_add_a_tag_a_field_or_a_line() {
        assert_eq!(escape("my test"), "my\\ test");
        assert_eq!(escape("a,b=c\nd"), "a\\,b=c\\ d");
        assert_eq!(escape_tag("step one"), "step\\ one");
        assert_eq!(escape_tag("a,b=c\r\nd"), "a\\,b\\=c\\ \\ d");
    }

    /// Expected lines produced by `build_line_protocol_v1` of the previous version.
    #[test]
    fn line_protocol_matches_python() {
        let performances = vec![
            perf(json!({
                "test_case_alias": "my test", "test_case_name": "name", "domain": "DOM",
                "username": "user", "hostname": "host1", "transaction_name": "step one",
                "transaction_group": "group a", "transaction_exit": "ok",
                "transaction_warning_ms": 1000, "transaction_critical_ms": 2000,
                "transaction_timeout_ms": 5000, "transaction_performance_ms": 1234,
                "transaction_accuracy_ms": 10, "transaction_state": 0,
                "test_case_execution_code": "RC1", "timestamp_epoch": 1700000000000000000_i64,
                "transaction_record_extract": "a \"b\" \\c"
            })),
            perf(json!({
                "test_case_name": "name", "domain": "DOM", "username": "user",
                "hostname": "host1", "transaction_name": "step2", "transaction_exit": "fail",
                "transaction_timeout_ms": 5000, "transaction_performance_ms": -1,
                "transaction_accuracy_ms": -1, "transaction_state": 2,
                "test_case_execution_code": "RC1", "timestamp_epoch": 1700000000500000000_i64
            })),
            perf(json!({
                "test_case_name": "name", "domain": "DOM", "username": "user",
                "hostname": "host1", "transaction_name": "step3", "transaction_exit": "not_executed",
                "transaction_timeout_ms": 5000, "transaction_performance_ms": -1,
                "transaction_state": 3, "test_case_execution_code": "RC1", "timestamp_epoch": -1
            })),
        ];
        let lines = build_line_protocol_v1(&performances, 42).unwrap();
        assert_eq!(
            lines,
            vec![
                "my\\ test,domain=DOM,username=user,host=host1,transaction_name=step\\ one,transaction_group=group\\ a,state=ok warning_threshold=1000,critical_threshold=2000,timeout_threshold=5000,performance=1234,accuracy=10,cumulative=1234,error_level=0,run_code=\"RC1\",records=\"a \\\"b\\\" \\\\c\" 1700000000000000000",
                "name,domain=DOM,username=user,host=host1,transaction_name=step2,state=fail timeout_threshold=5000,performance=5000,cumulative=6234,error_level=2,run_code=\"RC1\" 1700000000500000000",
                "name,domain=DOM,username=user,host=host1,transaction_name=step3,state=not_executed timeout_threshold=5000,cumulative=6234,error_level=3,run_code=\"RC1\" 42",
            ]
        );
    }

    #[test]
    fn the_lines_of_version_2_have_a_subject_of_their_own() {
        let channel = NatsChannel { id: 1, nats_ip_port: "nats:4222".to_owned(), nats_subject_name: "alyvix.measures".to_owned(), nats_influxdb_version: 1 };
        assert_eq!(subject_v2(&channel), "alyvix.measures.v2");
    }
}
