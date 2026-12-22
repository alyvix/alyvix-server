// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The runners that the administrator declares in `runners.json`, next to `config.json`.
//!
//! Only an administrator or root writes the file. It holds no secret: for each runner its name,
//! the name of its tenant, its location, its slots and the SHA-256 of its token. The orchestrator
//! reads it at its start and then every [`PERIOD`], and makes the registry of the runners match it
//! ([`Declarations::pass`]). The runner endpoint trusts what the last pass resolved
//! ([`Accepted`]), not the registry: the web server can write the registry, never the file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rand::RngCore;
use sea_orm::{DatabaseConnection, DbErr, EntityTrait};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tracing::Level;

use super::endpoint::Endpoint;
use crate::alpha::repositories::runners::{self, Change, NewRunner, token_sha256};
use crate::alpha::schemas::{Location, RunnerName, Slots};
use crate::entities::tenants;
use crate::platform::identity::hex;
use crate::secrets::SecretString;

/// How often the orchestrator reads the file again: adding a runner needs no restart.
pub const PERIOD: Duration = Duration::from_secs(15);

/// The whole file. A key that is not known is refused: a typo must not pass in silence.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    runners: Vec<Value>,
}

/// One runner of the file, with the rules that the API had for a new runner.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: RunnerName,
    /// The name of the tenant: a new installation knows it before the tenant exists.
    tenant: String,
    #[serde(default)]
    location: Location,
    #[serde(default)]
    slots: Slots,
    token_sha256: TokenSha256,
}

/// The SHA-256 of a token, as 64 hexadecimal characters.
#[derive(Deserialize)]
#[serde(try_from = "String")]
struct TokenSha256([u8; 32]);

impl TryFrom<String> for TokenSha256 {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        const WRONG: &str = "token_sha256 must be 64 hexadecimal characters: the value that alyvix-server --new-runner-token prints.";
        let digits = value.as_bytes();
        if digits.len() != 64 {
            return Err(WRONG);
        }
        let mut sha256 = [0_u8; 32];
        for (byte, pair) in sha256.iter_mut().zip(digits.as_chunks::<2>().0) {
            let pair = std::str::from_utf8(pair).map_err(|_| WRONG)?;
            *byte = u8::from_str_radix(pair, 16).map_err(|_| WRONG)?;
        }
        Ok(Self(sha256))
    }
}

/// A runner of the file, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declared {
    pub name: String,
    pub tenant: String,
    pub location: String,
    pub slots: i32,
    pub token_sha256: [u8; 32],
}

/// A new token for a runner, 32 random bytes in hex, and its SHA-256 in hex for `runners.json`.
pub fn new_token() -> (SecretString, String) {
    let mut random = [0_u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut random);
    let token = SecretString::new(hex(&random));
    let sha256 = hex(&token_sha256(token.expose()));
    (token, sha256)
}

/// Reads `runners.json`. A missing file declares no runner.
pub async fn read(file: &Path) -> Result<Vec<Declared>> {
    match tokio::fs::read(file).await {
        Ok(bytes) => parse(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("read {}", file.display())),
    }
}

fn parse(bytes: &[u8]) -> Result<Vec<Declared>> {
    let file: File = serde_json::from_slice(bytes).context("it must be a JSON object with one key, \"runners\", which lists the runners")?;
    let mut declared: Vec<Declared> = Vec::with_capacity(file.runners.len());
    for (index, value) in file.runners.into_iter().enumerate() {
        let number = index + 1;
        // The name, when there is one, helps to find the entry; it is quoted as it is written.
        let label = match value.get("name").and_then(Value::as_str) {
            Some(name) => format!("runner {number} ({name:?})"),
            None => format!("runner {number}"),
        };
        let entry: Entry = serde_json::from_value(value).with_context(|| label.clone())?;
        ensure!(!entry.tenant.is_empty(), "{label}: \"tenant\" is empty: write the name of the tenant that the runner serves");
        if let Some(first) = declared.iter().position(|runner| runner.name == entry.name.as_str()) {
            bail!("{label}: runner {} has the same name: each runner needs a name of its own", first + 1);
        }
        // With one token for two runners, the runner of one tenant could enrol as the other.
        if let Some(first) = declared.iter().position(|runner| runner.token_sha256 == entry.token_sha256.0) {
            bail!("{label}: runner {} has the same token_sha256: each runner needs a token of its own (alyvix-server --new-runner-token)", first + 1);
        }
        declared.push(Declared {
            name: entry.name.as_str().to_owned(),
            tenant: entry.tenant,
            location: entry.location.as_str().to_owned(),
            slots: entry.slots.get(),
            token_sha256: entry.token_sha256.0,
        });
    }
    Ok(declared)
}

/// A declared runner as the last pass resolved it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Standing {
    pub token_sha256: [u8; 32],
    /// The tenant that the name of its tenant gave. `None`: no tenant has that name yet.
    pub tenant_id: Option<i32>,
}

/// What the last pass made of the declared runners, by name. A runner whose name the registry
/// has for another tenant is not here: it is not accepted.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Accepted(HashMap<String, Standing>);

impl Accepted {
    /// The declared runner of a token.
    pub fn by_token(&self, sha256: &[u8; 32]) -> Option<(&str, Standing)> {
        self.0.iter().find(|(_, standing)| &standing.token_sha256 == sha256).map(|(name, standing)| (name.as_str(), *standing))
    }

    /// Whether a runner of the registry is declared, for its tenant.
    pub fn accepts(&self, name: &str, tenant_id: i32) -> bool {
        self.0.get(name).is_some_and(|standing| standing.tenant_id == Some(tenant_id))
    }
}

/// The job that reads `runners.json` and makes the registry match it.
pub struct Declarations {
    file: PathBuf,
    db: DatabaseConnection,
    endpoint: Arc<Endpoint>,
    /// The last list that was valid. `None` until one was read: then no runner is accepted, and
    /// the registry is not changed.
    valid: Option<Vec<Declared>>,
    /// The last line of the log about each runner: a state that lasts is said once.
    said: HashMap<String, String>,
    /// The trouble with the file or the database that the last pass had.
    said_of_the_file: Option<String>,
}

impl Declarations {
    pub fn new(file: PathBuf, db: DatabaseConnection, endpoint: Arc<Endpoint>) -> Self {
        Self { file, db, endpoint, valid: None, said: HashMap::new(), said_of_the_file: None }
    }

    /// Passes again every [`PERIOD`] until `shutdown`. The first pass is the caller's, before the
    /// endpoint takes runners.
    pub async fn run(mut self, shutdown: CancellationToken) {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(PERIOD) => self.pass().await,
            }
        }
    }

    /// Reads the file, makes the registry match the last valid list, gives the endpoint what it
    /// accepts now, and closes the connections of the runners that changed or are not accepted.
    pub async fn pass(&mut self) {
        let mut trouble = None;
        match read(&self.file).await {
            Ok(declared) => self.valid = Some(declared),
            Err(error) => {
                let kept = if self.valid.is_some() { "The runners declared before stay as they were" } else { "No runner is accepted" };
                trouble = Some(format!("{} is not valid: {error:#}. {kept} until the file is corrected.", self.file.display()));
            }
        }
        if let Some(declared) = self.valid.take() {
            let matched = self.match_registry(&declared).await;
            self.valid = Some(declared);
            match matched {
                Ok((accepted, to_close)) => {
                    self.endpoint.accept(accepted);
                    for runner_id in to_close {
                        self.endpoint.disconnect(runner_id);
                    }
                }
                Err(error) => {
                    trouble.get_or_insert_with(|| format!("The registry of the runners could not be matched to {}, and the runners accepted before stay as they were: {error}", self.file.display()));
                }
            }
        }
        self.say_of_the_file(trouble);
    }

    /// One pass over the registry. What is accepted now, and the runners whose connections are
    /// closed: the ones that are not accepted, and the ones whose location or slots changed.
    async fn match_registry(&mut self, declared: &[Declared]) -> Result<(Accepted, Vec<i64>), DbErr> {
        let tenants: HashMap<String, i32> = tenants::Entity::find().all(&self.db).await?.into_iter().map(|tenant| (tenant.name, tenant.id)).collect();
        let rows = runners::list(&self.db).await?;
        let mut accepted = Accepted::default();
        let mut to_close = Vec::new();
        for runner in declared {
            let name = runner.name.as_str();
            let Some(&tenant_id) = tenants.get(&runner.tenant) else {
                self.say(name, Level::WARN, format!("The runner \"{name}\" waits for a tenant named \"{}\": create the tenant, or correct \"tenant\" in runners.json. The runner enrols by itself once the tenant exists.", runner.tenant));
                accepted.0.insert(runner.name.clone(), Standing { token_sha256: runner.token_sha256, tenant_id: None });
                continue;
            };
            let Some(row) = rows.iter().find(|row| row.name == runner.name) else {
                let new = NewRunner { name, tenant_id, location: &runner.location, slots: runner.slots, token_sha256: &runner.token_sha256 };
                runners::declare(&self.db, new).await?;
                self.said.remove(name);
                tracing::info!("The runner \"{name}\" of runners.json is registered for the tenant \"{}\": it may enrol with its token", runner.tenant);
                accepted.0.insert(runner.name.clone(), Standing { token_sha256: runner.token_sha256, tenant_id: Some(tenant_id) });
                continue;
            };
            if row.tenant_id != tenant_id {
                self.say(name, Level::ERROR, format!("The runner \"{name}\" is declared for the tenant \"{}\", but the registry has a runner with this name for another tenant: the key of a runner never passes from one tenant to another, so it is not accepted. Declare it under a new name in runners.json, with a new token.", runner.tenant));
                continue;
            }
            if row.enrolment_token_sha256.as_deref() != Some(runner.token_sha256.as_slice()) {
                runners::new_token(&self.db, row.id, &runner.token_sha256).await?;
                self.said.remove(name);
                tracing::info!("The runner \"{name}\" has a new token in runners.json: it may enrol again with it");
            } else if row.revoked_at.is_some() {
                if runners::restore(&self.db, row.id).await? {
                    self.said.remove(name);
                    tracing::info!("The runner \"{name}\" is declared again in runners.json: it connects again with its certificate");
                } else {
                    self.say(name, Level::WARN, format!("The runner \"{name}\" was revoked and has no certificate: to use it again, make a new token for it (alyvix-server --new-runner-token) and put its token_sha256 into runners.json."));
                }
            } else {
                self.said.remove(name);
            }
            if row.location != runner.location || row.slots != runner.slots {
                runners::change(&self.db, row.id, Change { location: &runner.location, slots: runner.slots }).await?;
                to_close.push(row.id);
            }
            accepted.0.insert(runner.name.clone(), Standing { token_sha256: runner.token_sha256, tenant_id: Some(tenant_id) });
        }
        for row in &rows {
            if !declared.iter().any(|runner| runner.name == row.name) && runners::revoke(&self.db, row.id).await? {
                tracing::warn!("The runner \"{}\" is not in runners.json, and is revoked. It keeps its certificate: declare it again with the same name and tenant to bring it back.", row.name);
            }
            if !accepted.accepts(&row.name, row.tenant_id) {
                to_close.push(row.id);
            }
        }
        // A name that is no longer declared is forgotten, so that it is said again if it comes back.
        self.said.retain(|name, _| declared.iter().any(|runner| &runner.name == name));
        Ok((accepted, to_close))
    }

    fn say(&mut self, name: &str, level: Level, line: String) {
        if self.said.get(name) == Some(&line) {
            return;
        }
        if level == Level::ERROR {
            tracing::error!("{line}");
        } else {
            tracing::warn!("{line}");
        }
        self.said.insert(name.to_owned(), line);
    }

    /// The trouble of this pass with the file or the database, written when it is new.
    fn say_of_the_file(&mut self, trouble: Option<String>) {
        if self.said_of_the_file != trouble {
            if let Some(line) = &trouble {
                tracing::error!("{line}");
            }
            self.said_of_the_file = trouble;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use sea_orm::{ActiveModelTrait, ActiveValue};
    use serde_json::json;

    use super::*;
    use crate::alpha::db::testing::TestDatabase;
    use crate::alpha::entities::runners::{ActiveModel, Model};
    use crate::alpha::repositories::runners::tests::declared;
    use crate::alpha::runs::pool::RunnerPool;
    use crate::alpha::runs::run::REPORT_MAX_BYTES;
    use crate::pki::InternalCa;

    const HASH: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    const OTHER_HASH: &str = "abababababababababababababababababababababababababababababababab";

    fn checked(file: Value) -> Result<Vec<Declared>, String> {
        parse(file.to_string().as_bytes()).map_err(|error| format!("{error:#}"))
    }

    #[test]
    fn a_valid_file_gives_the_runners_with_their_defaults() {
        let declared = checked(json!({"runners": [
            {"name": "rome-1", "tenant": "acme", "location": "rome", "slots": 2, "token_sha256": HASH},
            {"name": "oslo.eu_1", "tenant": "Acme Inc.", "token_sha256": OTHER_HASH.to_uppercase()},
        ]}))
        .unwrap();
        assert_eq!(declared[0], Declared { name: "rome-1".to_owned(), tenant: "acme".to_owned(), location: "rome".to_owned(), slots: 2, token_sha256: token_sha256("test") });
        assert_eq!((declared[1].tenant.as_str(), declared[1].location.as_str(), declared[1].slots, declared[1].token_sha256), ("Acme Inc.", "default", 1, [0xab; 32]));
        assert_eq!(checked(json!({"runners": []})).unwrap(), Vec::new());
    }

    #[test]
    fn each_wrong_entry_is_named_with_what_is_wrong() {
        let entry = |changes: Value| {
            let mut entry = json!({"name": "rome-1", "tenant": "acme", "token_sha256": HASH});
            entry.as_object_mut().unwrap().extend(changes.as_object().unwrap().clone());
            checked(json!({"runners": [{"name": "fine", "tenant": "acme", "token_sha256": OTHER_HASH}, entry]})).unwrap_err()
        };
        let cases = [
            (json!({"name": "rome 1"}), "runner 2 (\"rome 1\"): A name has 1 to 64 letters"),
            (json!({"name": "x".repeat(65)}), "A name has 1 to 64 letters"),
            (json!({"location": "a/b"}), "runner 2 (\"rome-1\"): A location has 1 to 64"),
            (json!({"slots": 0}), "A runner has 1 to 64 slots."),
            (json!({"slots": 65}), "A runner has 1 to 64 slots."),
            (json!({"slots": "2"}), "runner 2 (\"rome-1\")"),
            (json!({"tenant": ""}), "runner 2 (\"rome-1\"): \"tenant\" is empty"),
            (json!({"tenant": 3}), "invalid type"),
            (json!({"token_sha256": "abc"}), "token_sha256 must be 64 hexadecimal characters"),
            (json!({"token_sha256": "g".repeat(64)}), "token_sha256 must be 64 hexadecimal characters"),
            (json!({"token_sha256": "é".repeat(32)}), "token_sha256 must be 64 hexadecimal characters"),
            (json!({"tenant_id": 1}), "runner 2 (\"rome-1\"): unknown field `tenant_id`"),
            (json!({"name": "fine"}), "runner 2 (\"fine\"): runner 1 has the same name"),
            (json!({"token_sha256": OTHER_HASH}), "runner 2 (\"rome-1\"): runner 1 has the same token_sha256"),
        ];
        for (changes, said) in cases {
            let error = entry(changes.clone());
            assert!(error.contains(said), "{changes}: {error}");
        }
        for (missing, said) in [("name", "runner 2: missing field `name`"), ("tenant", "missing field `tenant`"), ("token_sha256", "missing field `token_sha256`")] {
            let mut entry = json!({"name": "rome-1", "tenant": "acme", "token_sha256": HASH});
            entry.as_object_mut().unwrap().remove(missing);
            let error = checked(json!({"runners": [{"name": "fine", "tenant": "acme", "token_sha256": OTHER_HASH}, entry]})).unwrap_err();
            assert!(error.contains(said), "{error}");
        }
    }

    #[test]
    fn a_file_that_is_not_the_list_of_runners_is_refused() {
        for (file, said) in [
            (json!({"runners": [], "runner": []}), "unknown field `runner`"),
            (json!({}), "missing field `runners`"),
            (json!([]), "one key, \"runners\""),
            (json!({"runners": {}}), "invalid type"),
        ] {
            let error = checked(file.clone()).unwrap_err();
            assert!(error.contains(said), "{file}: {error}");
        }
        assert!(parse(b"{\"runners\": [").is_err());
    }

    #[tokio::test]
    async fn a_missing_file_declares_no_runner_and_a_folder_is_an_error() {
        let folder = std::env::temp_dir().join(format!("alyvix-declared-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(read(&folder.join("runners.json")).await.unwrap(), Vec::new());
        assert!(read(&folder).await.is_err());
        std::fs::remove_dir(&folder).unwrap();
    }

    #[test]
    fn a_new_token_is_32_random_bytes_and_its_hash_is_the_one_of_the_file() {
        let (token, sha256) = new_token();
        assert!(token.expose().len() == 64 && token.expose().bytes().all(|digit| digit.is_ascii_hexdigit()));
        assert_eq!(sha256, hex(&token_sha256(token.expose())));
        assert_ne!(new_token().0.expose(), token.expose());
    }

    #[test]
    fn a_runner_is_accepted_only_by_its_name_and_the_tenant_that_its_declaration_resolved() {
        let mut accepted = Accepted::default();
        accepted.0.insert("rome-1".to_owned(), Standing { token_sha256: [1; 32], tenant_id: Some(7) });
        accepted.0.insert("later".to_owned(), Standing { token_sha256: [2; 32], tenant_id: None });
        assert!(accepted.accepts("rome-1", 7));
        assert!(!accepted.accepts("rome-1", 8) && !accepted.accepts("later", 7) && !accepted.accepts("other", 7));
        assert_eq!(accepted.by_token(&[2; 32]), Some(("later", Standing { token_sha256: [2; 32], tenant_id: None })));
        assert_eq!(accepted.by_token(&[3; 32]), None);
    }

    /// The lines of the log, to count how often a state is said.
    #[derive(Clone, Default)]
    struct Logged(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Logged {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Logged {
        fn count(&self, words: &str) -> usize {
            String::from_utf8_lossy(&self.0.lock().unwrap()).matches(words).count()
        }
    }

    /// The pass of a server whose `runners.json` is in a folder of its own.
    struct Fixture {
        database: TestDatabase,
        folder: PathBuf,
        endpoint: Arc<Endpoint>,
        declarations: Declarations,
    }

    impl Fixture {
        async fn new() -> Self {
            let database = TestDatabase::with_alpha().await;
            let folder = std::env::temp_dir().join(format!("alyvix-declared-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir(&folder).unwrap();
            let endpoint = Endpoint::new(database.db.clone(), Arc::new(InternalCa::for_tests()), RunnerPool::default(), folder.join("spool"), REPORT_MAX_BYTES);
            let declarations = Declarations::new(folder.join("runners.json"), database.db.clone(), Arc::clone(&endpoint));
            Self { database, folder, endpoint, declarations }
        }

        async fn pass_with(&mut self, file: &str) {
            std::fs::write(self.folder.join("runners.json"), file).unwrap();
            self.declarations.pass().await;
        }

        async fn tenant(&self, name: &str) -> i32 {
            tenants::ActiveModel { name: ActiveValue::Set(name.to_owned()), ..Default::default() }.insert(&self.database.db).await.unwrap().id
        }

        async fn row(&self, name: &str) -> Option<Model> {
            runners::list(&self.database.db).await.unwrap().into_iter().find(|row| row.name == name)
        }

        fn accepted(&self) -> Option<Accepted> {
            self.endpoint.declared().map(|accepted| (*accepted).clone())
        }

        async fn stop(self) {
            std::fs::remove_dir_all(&self.folder).unwrap();
            self.database.drop().await;
        }
    }

    fn entry(name: &str, tenant: &str, token: &str) -> Value {
        json!({"name": name, "tenant": tenant, "token_sha256": hex(&token_sha256(token))})
    }

    fn file(entries: &[Value]) -> String {
        json!({"runners": entries}).to_string()
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn each_pass_makes_the_registry_match_the_file_as_the_table_says() {
        let logged = Logged::default();
        let writer = logged.clone();
        let subscriber = tracing_subscriber::fmt().with_max_level(Level::INFO).with_ansi(false).with_writer(move || writer.clone()).finish();
        let _logging = tracing::subscriber::set_default(subscriber);
        let mut fixture = Fixture::new().await;
        let db = &fixture.database.db.clone();
        let (acme, beta) = (fixture.tenant("acme").await, fixture.tenant("beta").await);
        let certificate = |row: &Model| ActiveModel { id: ActiveValue::Unchanged(row.id), certificate_sha256: ActiveValue::Set(Some(vec![7; 32])), ..Default::default() };
        // Rows that an earlier list or the API made. The token of each is its name.
        let moved = declared(db, "moved", beta, "default", 1).await;
        let rekeyed = declared(db, "rekeyed", acme, "default", 1).await;
        certificate(&rekeyed).update(db).await.unwrap();
        runners::revoke(db, rekeyed.id).await.unwrap();
        let back = declared(db, "back", acme, "default", 1).await;
        certificate(&back).update(db).await.unwrap();
        runners::revoke(db, back.id).await.unwrap();
        let retired = declared(db, "retired", acme, "default", 1).await;
        runners::retire(db, retired.id).await.unwrap();
        declared(db, "resized", acme, "default", 1).await;
        let stray = declared(db, "stray", acme, "default", 1).await;
        certificate(&stray).update(db).await.unwrap();

        let mut resized_entry = entry("resized", "acme", "resized");
        resized_entry.as_object_mut().unwrap().extend([("location".to_owned(), json!("rome")), ("slots".to_owned(), json!(3))]);
        let entries = vec![
            entry("waiting", "gamma", "waiting"),
            entry("fresh", "acme", "fresh"),
            entry("moved", "acme", "moved"),
            entry("rekeyed", "acme", "new key"),
            entry("back", "acme", "back"),
            entry("retired", "acme", "retired"),
            resized_entry,
        ];
        fixture.pass_with(&file(&entries)).await;

        // The tenant does not exist yet: nothing in the database, and the runner waits.
        assert!(fixture.row("waiting").await.is_none());
        // No row with its name: a new one, with its hash, not used.
        let fresh = fixture.row("fresh").await.unwrap();
        assert_eq!((fresh.tenant_id, fresh.enrolment_token_sha256.as_deref(), fresh.enrolment_used_at, fresh.revoked_at), (acme, Some(token_sha256("fresh").as_slice()), None, None));
        // A row of another tenant is not touched.
        assert_eq!(fixture.row("moved").await.unwrap(), moved);
        // A new hash: stored, not used, not revoked, and the certificate stays.
        let rekeyed = fixture.row("rekeyed").await.unwrap();
        assert_eq!((rekeyed.enrolment_token_sha256.as_deref(), rekeyed.enrolment_used_at, rekeyed.revoked_at, rekeyed.certificate_sha256), (Some(token_sha256("new key").as_slice()), None, None, Some(vec![7; 32])));
        // Revoked, same hash, with a certificate: back. Without one: it stays revoked.
        assert_eq!(fixture.row("back").await.unwrap().revoked_at, None);
        assert!(fixture.row("retired").await.unwrap().revoked_at.is_some());
        // The location and the slots of the file.
        let resized = fixture.row("resized").await.unwrap();
        assert_eq!((resized.location.as_str(), resized.slots, resized.revoked_at), ("rome", 3, None));
        // Not declared: revoked, with its certificate.
        let stray = fixture.row("stray").await.unwrap();
        assert!(stray.revoked_at.is_some() && stray.certificate_sha256.is_some());

        let accepted = fixture.accepted().unwrap();
        assert_eq!(accepted.by_token(&token_sha256("waiting")), Some(("waiting", Standing { token_sha256: token_sha256("waiting"), tenant_id: None })));
        assert!(accepted.by_token(&token_sha256("moved")).is_none() && !accepted.accepts("moved", beta) && !accepted.accepts("moved", acme));
        for name in ["fresh", "rekeyed", "back", "retired", "resized"] {
            assert!(accepted.accepts(name, acme), "{name}");
        }
        assert!(!accepted.accepts("stray", acme));

        // A state that lasts is said once; a change is said when it happens.
        fixture.declarations.pass().await;
        assert_eq!(logged.count("The runner \"waiting\" waits for a tenant named \"gamma\""), 1);
        assert_eq!(logged.count("registry has a runner with this name for another tenant"), 1);
        assert_eq!(logged.count("The runner \"retired\" was revoked and has no certificate"), 1);
        assert_eq!(logged.count("The runner \"stray\" is not in runners.json, and is revoked"), 1);
        assert_eq!((logged.count("The runner \"fresh\" of runners.json is registered"), logged.count("The runner \"rekeyed\" has a new token"), logged.count("The runner \"back\" is declared again")), (1, 1, 1));
        assert_eq!(fixture.row("stray").await.unwrap().revoked_at, stray.revoked_at);

        // The tenant comes: the next pass registers the runner, and the endpoint takes it.
        let gamma = fixture.tenant("gamma").await;
        fixture.declarations.pass().await;
        assert_eq!(fixture.row("waiting").await.unwrap().tenant_id, gamma);
        assert!(fixture.accepted().unwrap().accepts("waiting", gamma));
        fixture.stop().await;
    }

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
    async fn a_file_that_is_not_valid_changes_nothing_and_the_last_valid_list_stays() {
        let mut fixture = Fixture::new().await;
        let db = &fixture.database.db.clone();
        let acme = fixture.tenant("acme").await;
        let stray = declared(db, "stray", acme, "default", 1).await;

        // At the start: no list, no runner accepted, nothing changed in the database.
        fixture.pass_with("{\"runners\": [{\"name\": \"kept\"}]}").await;
        assert_eq!((fixture.accepted(), fixture.row("stray").await.unwrap()), (None, stray));

        fixture.pass_with(&file(&[entry("kept", "acme", "kept")])).await;
        let accepted = fixture.accepted().unwrap();
        assert!(accepted.accepts("kept", acme) && fixture.row("stray").await.unwrap().revoked_at.is_some());

        // A mistake later: the list read before stays, and nothing is revoked.
        fixture.pass_with(&file(&[entry("kept", "acme", "kept"), json!({"name": "typo", "tenant": "acme", "token": "x"})])).await;
        assert_eq!(fixture.accepted(), Some(accepted));
        assert!(fixture.row("kept").await.unwrap().revoked_at.is_none());

        // A missing file declares no runner.
        std::fs::remove_file(fixture.folder.join("runners.json")).unwrap();
        fixture.declarations.pass().await;
        assert!(!fixture.accepted().unwrap().accepts("kept", acme) && fixture.row("kept").await.unwrap().revoked_at.is_some());
        fixture.stop().await;
    }
}
