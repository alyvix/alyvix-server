// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! `--configure` and `--setup`: the writer of `config.json` that the Windows installer, the Linux
//! packages and an administrator use. Editing the file by hand stays possible.
//!
//! Only the keys of [`KEYS`] are set. The file keeps every other member and the order of the
//! members, and it is written whole or not at all, only after it reads as a start of the server
//! reads it.

use std::io::{IsTerminal, Write};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use indexmap::IndexMap;
use serde::{Serialize, Serializer};
use serde_json::Value;
use serde_json::value::RawValue;

use crate::commands::require_admin;
use crate::config::Settings;
use crate::platform::detect::{self, Found};
use crate::platform::files::write_secret;
use crate::platform::{Paths, acl, identity};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    /// Text that is never printed. Written in clear, as an administrator writes it: the
    /// orchestrator encrypts it at its next start.
    Password,
    Port,
    LogLevel,
    Switch,
}

impl Kind {
    /// The value to write for `text`, or why it cannot be one.
    fn parse(self, text: &str) -> Result<Value, &'static str> {
        if text.chars().any(char::is_control) {
            return Err("holds a control character");
        }
        match self {
            Kind::Text | Kind::Password => Ok(Value::from(text)),
            Kind::Port => text.parse::<u16>().ok().filter(|port| *port != 0).map(Value::from).ok_or("must be a port number from 1 to 65535"),
            Kind::LogLevel => {
                let level = text.to_ascii_lowercase();
                if ["error", "debug", "off"].contains(&level.as_str()) { Ok(Value::from(level)) } else { Err("must be error, debug or off") }
            }
            // 1 and 0 too: the installer keeps a switch as 1 or 0.
            Kind::Switch => match text.to_ascii_lowercase().as_str() {
                "true" | "1" => Ok(Value::Bool(true)),
                "false" | "0" => Ok(Value::Bool(false)),
                _ => Err("must be true or false"),
            },
        }
    }
}

/// A member of `config.json` that the commands set.
struct Key {
    /// The dotted name of the member.
    name: &'static str,
    kind: Kind,
    /// The name of the property of the Windows installer, and of the registry value that holds it.
    #[cfg_attr(unix, allow(dead_code))]
    property: &'static str,
    /// What `--setup` asks.
    help: &'static str,
    /// `--setup` does not take an empty answer when the file has no value.
    required: bool,
    /// The value that a server started with these settings uses; `None` for the password.
    value: fn(&Settings) -> Option<String>,
}

/// In the order of the questions of `--setup` and of the pages of the Windows installer.
static KEYS: [Key; 14] = [
    Key {
        name: "system.python_home",
        kind: Kind::Text,
        property: "PYTHON_HOME",
        help: "Folder of the Python with Alyvix 4, which runs the old test cases",
        required: false,
        value: |settings| Some(settings.python_home().to_owned()),
    },
    Key {
        name: "system.test_case_path",
        kind: Kind::Text,
        property: "TEST_CASE_PATH",
        help: "Folder of the old test cases",
        required: false,
        value: |settings| Some(settings.system.test_case_path.clone()),
    },
    Key {
        name: "server.database.host",
        kind: Kind::Text,
        property: "DB_HOST",
        help: "Host name or address of the PostgreSQL server",
        required: false,
        value: |settings| Some(settings.server.database.host.clone()),
    },
    Key {
        name: "server.database.port",
        kind: Kind::Port,
        property: "DB_PORT",
        help: "Port of the PostgreSQL server",
        required: false,
        value: |settings| Some(settings.server.database.port.to_string()),
    },
    Key {
        name: "server.database.name",
        kind: Kind::Text,
        property: "DB_NAME",
        help: "Name of the database of Alyvix",
        required: false,
        value: |settings| Some(settings.server.database.name.clone()),
    },
    Key {
        name: "server.database.username",
        kind: Kind::Text,
        property: "DB_USERNAME",
        help: "PostgreSQL role of Alyvix",
        required: true,
        value: |settings| Some(settings.server.database.username.clone()),
    },
    Key {
        name: "server.database.password",
        kind: Kind::Password,
        property: "DB_PASSWORD",
        help: "Password of that role",
        required: true,
        value: |_| None,
    },
    Key {
        name: "server.database.ssl_root_cert",
        kind: Kind::Text,
        property: "DB_SSL_ROOT_CERT",
        help: "File of the certificate authority that signed the certificate of PostgreSQL",
        required: false,
        value: |settings| Some(settings.server.database.ssl_root_cert.as_ref().map(|file| file.display().to_string()).unwrap_or_default()),
    },
    Key {
        name: "alpha.enabled",
        kind: Kind::Switch,
        property: "ALPHA_ENABLED",
        help: "Turn on the new test cases (true or false)",
        required: false,
        value: |settings| Some(settings.alpha.enabled.to_string()),
    },
    Key {
        name: "alpha.runtime_home",
        kind: Kind::Text,
        property: "RUNTIME_HOME",
        help: "Folder of the Python of the runtime of the new test cases",
        required: false,
        value: |settings| Some(settings.alpha.runtime_home.clone()),
    },
    Key {
        name: "alpha.runner.listen",
        kind: Kind::Text,
        property: "RUNNER_LISTEN",
        help: "Address and port where the runners connect, for example 0.0.0.0:7444",
        required: false,
        value: |settings| Some(settings.alpha.runner.listen.clone()),
    },
    Key {
        name: "server.port",
        kind: Kind::Port,
        property: "SERVER_PORT",
        help: "HTTPS port of the web server, the public API",
        required: false,
        value: |settings| Some(settings.server.port.to_string()),
    },
    Key {
        name: "orchestrator.port",
        kind: Kind::Port,
        property: "ORCHESTRATOR_PORT",
        help: "Port of the orchestrator on 127.0.0.1, for the web server and the agents",
        required: false,
        value: |settings| Some(settings.orchestrator.port.to_string()),
    },
    Key {
        name: "server.log_level",
        kind: Kind::LogLevel,
        property: "LOG_LEVEL",
        help: "Log level (error, debug or off)",
        required: false,
        value: |settings| Some(settings.server.log_level.clone()),
    },
];

fn key(name: &str) -> Option<&'static Key> {
    KEYS.iter().find(|key| key.name == name)
}

/// A value to write into `config.json`, already checked; `None` takes the member away.
struct Assignment {
    key: &'static Key,
    value: Option<Value>,
}

impl Assignment {
    /// What the commands print: never the password.
    fn describe(&self) -> String {
        match (self.key.kind, &self.value) {
            (Kind::Password, _) => format!("{} (not shown)", self.key.name),
            (_, None) => format!("{} removed: the server uses its default", self.key.name),
            (_, Some(Value::String(text))) => format!("{} = {text}", self.key.name),
            (_, Some(value)) => format!("{} = {value}", self.key.name),
        }
    }
}

/// The `KEY=VALUE` arguments of `--configure`. `KEY=` takes the member away, so that the server
/// uses its default; a key that is not given stays as it is.
fn parse_arguments(arguments: &[String]) -> Result<Vec<Assignment>> {
    let mut assignments = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for (index, argument) in arguments.iter().enumerate() {
        let Some((name, text)) = argument.split_once('=') else {
            bail!("entry {} of --configure has no '=': write KEY=VALUE, for example server.port=443; nothing was written", index + 1);
        };
        let Some(key) = key(name) else {
            let names: Vec<&str> = KEYS.iter().map(|key| key.name).collect();
            bail!("{name} is not a key that --configure sets (it sets {}); nothing was written", names.join(", "));
        };
        if seen.contains(&name) {
            bail!("{name} is given twice; nothing was written");
        }
        seen.push(name);
        if text.is_empty() {
            if key.kind == Kind::Password {
                bail!("{name} is empty: give the new password, or leave the key out to keep the one there is; nothing was written");
            }
            assignments.push(Assignment { key, value: None });
            continue;
        }
        let value = key.kind.parse(text).map_err(|reason| anyhow!("the value of {name} {reason}; nothing was written"))?;
        assignments.push(Assignment { key, value: Some(value) });
    }
    Ok(assignments)
}

/// `config.json` as it is read: each object with its members in the order of the file, any other
/// value as its text.
enum Node {
    Object(Object),
    Value(Box<RawValue>),
}

type Object = IndexMap<String, Node>;

impl Node {
    fn read(raw: Box<RawValue>) -> Result<Self> {
        if !raw.get().starts_with('{') {
            return Ok(Node::Value(raw));
        }
        let members: IndexMap<String, Box<RawValue>> = serde_json::from_str(raw.get())?;
        Ok(Node::Object(members.into_iter().map(|(name, raw)| Ok((name, Node::read(raw)?))).collect::<Result<_>>()?))
    }
}

impl Serialize for Node {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Node::Object(members) => members.serialize(serializer),
            Node::Value(raw) => raw.serialize(serializer),
        }
    }
}

/// The text of `file`; a file that is not there is an empty object.
fn read_config(file: &Path) -> Result<String> {
    match std::fs::read_to_string(file) {
        Ok(text) => Ok(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok("{}".to_owned()),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", file.display())),
    }
}

fn parse(text: &str, file: &Path) -> Result<Object> {
    let raw: Box<RawValue> = serde_json::from_str(text).with_context(|| format!("{} is not valid JSON: correct it, then run the command again", file.display()))?;
    match Node::read(raw)? {
        Node::Object(root) => Ok(root),
        Node::Value(_) => bail!("{} does not hold a JSON object: correct it, then run the command again", file.display()),
    }
}

/// The member at a dotted name, when every object on the way is there.
fn member<'a>(root: &'a Object, name: &str) -> Option<&'a Node> {
    let mut parts = name.split('.');
    let mut node = root.get(parts.next()?)?;
    for part in parts {
        let Node::Object(members) = node else {
            return None;
        };
        node = members.get(part)?;
    }
    Some(node)
}

/// The value at a dotted name, as text: what `--setup` shows as the current value.
fn current_text(root: &Object, name: &str) -> Option<String> {
    let Node::Value(raw) = member(root, name)? else {
        return None;
    };
    match serde_json::from_str::<Value>(raw.get()).ok()? {
        Value::String(text) => Some(text),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

/// Set or take away one member, creating the objects on the way. Returns whether the file
/// changes.
fn set(root: &mut Object, assignment: &Assignment) -> Result<bool> {
    let name = assignment.key.name;
    let Some((parents, last)) = name.rsplit_once('.') else {
        bail!("{name} is not inside an object");
    };
    let Some(value) = &assignment.value else {
        return Ok(remove(root, parents, last));
    };
    let mut object = root;
    for (depth, part) in parents.split('.').enumerate() {
        match object.entry(part.to_owned()).or_insert_with(|| Node::Object(Object::new())) {
            Node::Object(members) => object = members,
            Node::Value(_) => {
                let path: Vec<&str> = parents.split('.').take(depth + 1).collect();
                bail!("{} in config.json is not an object: correct it, then run the command again", path.join("."));
            }
        }
    }
    let mut changed = false;
    if assignment.key.kind == Kind::Password {
        // The password comes from one place only.
        changed |= object.shift_remove("encrypted_password").is_some();
        changed |= object.shift_remove("password_file").is_some();
    }
    let same = matches!(object.get(last), Some(Node::Value(raw)) if serde_json::from_str::<Value>(raw.get()).ok().as_ref() == Some(value));
    if !same {
        object.insert(last.to_owned(), Node::Value(RawValue::from_string(value.to_string())?));
        changed = true;
    }
    Ok(changed)
}

/// Take away the member `last` of the object at the dotted name `parents`. Returns whether it was
/// there.
fn remove(root: &mut Object, parents: &str, last: &str) -> bool {
    let mut object = root;
    for part in parents.split('.') {
        match object.get_mut(part) {
            Some(Node::Object(members)) => object = members,
            _ => return false,
        }
    }
    object.shift_remove(last).is_some()
}

/// The new content of `file` with `assignments`, and the assignments that change it. Nothing is
/// written here. A content that would not start the server is an error.
fn prepare<'a>(file: &Path, assignments: &'a [Assignment]) -> Result<(String, Vec<&'a Assignment>)> {
    let text = read_config(file)?;
    let mut root = parse(&text, file)?;
    let mut changed = Vec::new();
    for assignment in assignments {
        if set(&mut root, assignment)? {
            changed.push(assignment);
        }
    }
    if changed.is_empty() {
        return Ok((text, changed));
    }
    let text = serde_json::to_string_pretty(&root)? + "\n";
    Settings::from_text(&text, file).context("with these values the server would not start, so nothing was written")?;
    Ok((text, changed))
}

#[cfg(windows)]
fn next_steps() -> String {
    use crate::platform::identity::{ORCHESTRATOR_SERVICE_NAME, WEB_SERVICE_NAME};
    format!(
        "Start the services again to use the new values (PowerShell): Restart-Service {ORCHESTRATOR_SERVICE_NAME} -Force; \
         Start-Service {WEB_SERVICE_NAME}. The first time, install them with alyvix-server --install-service, then: \
         Start-Service {WEB_SERVICE_NAME}"
    )
}

#[cfg(unix)]
fn next_steps() -> String {
    "Start the services again to use the new values: systemctl restart alyvix-orchestrator alyvix-web-server. \
     The first time: systemctl enable --now alyvix-orchestrator alyvix-web-server"
        .to_owned()
}

/// Write the new content with the permissions of the configuration, and say what changed.
fn write_and_report(file: &Path, text: &str, changed: &[&Assignment]) -> Result<()> {
    if changed.is_empty() {
        println!("Nothing to change in {}.", file.display());
        leave_for_installer(text, file);
        return Ok(());
    }
    if let Some(folder) = file.parent()
        && !folder.exists()
    {
        std::fs::create_dir_all(folder).with_context(|| format!("create {}", folder.display()))?;
        acl::data_root(folder).with_context(|| format!("protect {}", folder.display()))?;
    }
    // The password is in clear until the next start of the orchestrator.
    write_secret(file, text.as_bytes())?;
    let web_server = identity::web_server_account().ok();
    acl::readable_by_web_server(file, web_server.as_ref())
        .with_context(|| format!("{} is written, but its permissions are not: run alyvix-server --fix-permissions", file.display()))?;
    leave_for_installer(text, file);
    for assignment in changed {
        println!("Changed {}", assignment.describe());
    }
    println!("Written {}.", file.display());
    println!("{}", next_steps());
    Ok(())
}

/// Windows: the installer proposes the values of `text`, the content of `file`, when it runs
/// again, also when the orchestrator has not started with them yet. A content that would not
/// start the server (a file that is still empty) leaves nothing.
fn leave_for_installer(text: &str, file: &Path) {
    #[cfg(windows)]
    if let Ok(settings) = Settings::from_text(text, file)
        && let Err(err) = write_installer_values(&settings)
    {
        eprintln!("warning: {err:#}");
    }
    #[cfg(unix)]
    let _ = (text, file);
}

/// The `KEY=VALUE` lines of `input`, one per line; empty lines are skipped. `--configure -` reads
/// them from the standard input, so that the password is not on a command line.
fn read_lines(input: impl std::io::BufRead) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    for line in input.lines() {
        let line = line.context("cannot read the KEY=VALUE lines of the input; nothing was written")?;
        if !line.is_empty() {
            lines.push(line);
        }
    }
    Ok(lines)
}

/// `--configure KEY=VALUE …`, or `--configure -` with the same lines on the standard input.
pub fn configure(arguments: &[String]) -> Result<()> {
    require_admin("--configure")?;
    let assignments = if arguments == ["-"] { parse_arguments(&read_lines(std::io::stdin().lock())?)? } else { parse_arguments(arguments)? };
    let paths = Paths::resolve()?;
    #[cfg(windows)]
    crate::orchestrator::permissions::refuse_foreign_items(&paths)?;
    let file = paths.config_file();
    let (text, changed) = prepare(&file, &assignments)?;
    write_and_report(&file, &text, &changed)
}

/// What Enter answers to a question of `--setup`.
#[derive(Debug, PartialEq, Eq)]
enum Proposal {
    Nothing,
    /// The value in the file; for the password, that the file has one.
    Current(String),
    /// Found on the machine: Enter writes it.
    Found(String),
    /// What the server uses when the file has no value.
    Default(String),
}

struct Question {
    key: &'static Key,
    proposal: Proposal,
    /// Everything found on the machine, when it is more than one value.
    found: Vec<String>,
}

impl Question {
    fn prompt(&self) -> String {
        let shown = match (&self.proposal, self.key.kind) {
            (Proposal::Nothing, _) => String::new(),
            (Proposal::Current(_), Kind::Password) => " [Enter keeps the one there is]".to_owned(),
            (Proposal::Current(value) | Proposal::Found(value) | Proposal::Default(value), _) => format!(" [{value}]"),
        };
        format!("{} ({}){shown}: ", self.key.help, self.key.name)
    }

    /// The value to write for `answer`, `None` when nothing is to be written, or what is wrong.
    fn take(&self, answer: &str) -> Result<Option<Value>, String> {
        let answer = if self.key.kind == Kind::Password { answer } else { answer.trim() };
        let text = match &self.proposal {
            _ if !answer.is_empty() => answer,
            Proposal::Found(found) => found,
            Proposal::Nothing if self.key.required => return Err("The server needs this value: type it.".to_owned()),
            _ => return Ok(None),
        };
        self.key.kind.parse(text).map(Some).map_err(|reason| format!("The value {reason}: type it again."))
    }
}

/// What `detect` found for a key.
fn found_for(found: &Found, name: &str) -> Vec<String> {
    match name {
        "system.python_home" => found.python_homes.clone(),
        "system.test_case_path" => found.test_case_path.iter().cloned().collect(),
        "server.database.ssl_root_cert" => found.ssl_root_cert.iter().cloned().collect(),
        "server.database.port" => found.database_port.iter().map(u16::to_string).collect(),
        _ => Vec::new(),
    }
}

/// One question per key: Enter takes the current value, else the first value found on the
/// machine, else the default of the server.
fn questions(root: &Object, found: &Found) -> Result<Vec<Question>> {
    let defaults: Settings = serde_json::from_value(serde_json::json!({"server": {"database": {"username": ""}}}))?;
    let has_password = ["password", "encrypted_password", "password_file"].iter().any(|name| member(root, &format!("server.database.{name}")).is_some());
    Ok(KEYS
        .iter()
        .map(|key| {
            let found = found_for(found, key.name);
            let proposal = if key.kind == Kind::Password {
                if has_password { Proposal::Current(String::new()) } else { Proposal::Nothing }
            } else if let Some(current) = current_text(root, key.name).filter(|text| !text.is_empty()) {
                Proposal::Current(current)
            } else if let Some(first) = found.first() {
                Proposal::Found(first.clone())
            } else if let Some(default) = (key.value)(&defaults).filter(|text| !text.is_empty()) {
                Proposal::Default(default)
            } else {
                Proposal::Nothing
            };
            Question { key, proposal, found: if found.len() > 1 { found } else { Vec::new() } }
        })
        .collect())
}

/// Ask every question on `out`. `answer` gives the line typed for a question, without showing it
/// when its argument is true. A wrong answer is explained and the question asked again.
fn interview(questions: &[Question], out: &mut impl Write, mut answer: impl FnMut(bool) -> Result<String>) -> Result<Vec<Assignment>> {
    let mut assignments = Vec::new();
    for question in questions {
        writeln!(out)?;
        if !question.found.is_empty() {
            writeln!(out, "Found on this machine: {}", question.found.join(", "))?;
        }
        loop {
            write!(out, "{}", question.prompt())?;
            out.flush()?;
            match question.take(&answer(question.key.kind == Kind::Password)?) {
                Ok(value) => {
                    assignments.extend(value.map(|value| Assignment { key: question.key, value: Some(value) }));
                    break;
                }
                Err(reason) => writeln!(out, "{reason}")?,
            }
        }
    }
    Ok(assignments)
}

/// A line typed in the console.
fn read_answer(hidden: bool) -> Result<String> {
    if hidden {
        return rpassword::read_password().context("cannot read the password");
    }
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).context("cannot read the answer")? == 0 {
        bail!("the input ended before the last answer; nothing was written");
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// `--setup`: the keys of `--configure`, asked one by one in the console.
pub fn setup() -> Result<()> {
    require_admin("--setup")?;
    if !std::io::stdin().is_terminal() {
        bail!("--setup asks its questions in a console, and its input is not one: give the values with alyvix-server --configure KEY=VALUE … instead");
    }
    let paths = Paths::resolve()?;
    #[cfg(windows)]
    crate::orchestrator::permissions::refuse_foreign_items(&paths)?;
    let file = paths.config_file();
    let questions = questions(&parse(&read_config(&file)?, &file)?, &detect::found())?;
    println!("The answers go into {}. Enter takes the answer in brackets; nothing is written before you confirm.", file.display());
    let assignments = interview(&questions, &mut std::io::stdout(), read_answer)?;
    let (text, changed) = prepare(&file, &assignments)?;
    if !changed.is_empty() {
        println!("\nThese values change:");
        for assignment in &changed {
            println!("  {}", assignment.describe());
        }
        print!("Write them? [y/N] ");
        std::io::stdout().flush()?;
        if !matches!(read_answer(false)?.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Nothing was written.");
            return Ok(());
        }
    }
    write_and_report(&file, &text, &changed)
}

/// The values of `settings` that are not secret, named as the properties of the Windows
/// installer. A switch is 1 or 0.
#[cfg(windows)]
fn installer_values(settings: &Settings) -> Vec<(&'static str, String)> {
    KEYS.iter()
        .filter_map(|key| {
            let value = (key.value)(settings)?;
            Some((key.property, if key.kind == Kind::Switch { if value == "true" { "1" } else { "0" }.to_owned() } else { value }))
        })
        .collect()
}

/// Windows: what the installer proposes when it runs again, under
/// `HKLM\SOFTWARE\Alyvix\Server\Setup`. Its windows run without administrator rights and cannot
/// read `config.json`.
#[cfg(windows)]
pub fn write_installer_values(settings: &Settings) -> Result<()> {
    crate::platform::write_installer_values(&installer_values(settings))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn arguments(list: &[&str]) -> Vec<String> {
        list.iter().map(|argument| (*argument).to_owned()).collect()
    }

    fn refusal(list: &[&str]) -> String {
        format!("{:#}", parse_arguments(&arguments(list)).err().expect("the arguments were taken"))
    }

    /// A new folder in the temporary folder, with `config.json` when `content` is given.
    fn config(content: Option<&str>) -> (PathBuf, PathBuf) {
        let folder = std::env::temp_dir().join(format!("alyvix-setup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("config.json");
        if let Some(content) = content {
            std::fs::write(&file, content).unwrap();
        }
        (folder, file)
    }

    /// What `--configure` writes, without the permissions, which need an administrator.
    fn configure_file(file: &Path, list: &[&str]) -> Result<Vec<&'static str>> {
        let assignments = parse_arguments(&arguments(list))?;
        let (text, changed) = prepare(file, &assignments)?;
        if !changed.is_empty() {
            crate::platform::files::write_atomic(file, text.as_bytes())?;
        }
        Ok(changed.iter().map(|assignment| assignment.key.name).collect())
    }

    #[test]
    fn every_key_is_inside_an_object_and_named_once() {
        for (index, key) in KEYS.iter().enumerate() {
            assert!(key.name.contains('.'), "{}", key.name);
            assert!(KEYS[index + 1..].iter().all(|other| other.name != key.name && other.property != key.property), "{}", key.name);
        }
    }

    #[test]
    fn each_type_takes_its_values_and_refuses_the_others() {
        let taken = parse_arguments(&arguments(&[
            "server.port=8443",
            "server.log_level=DEBUG",
            "alpha.enabled=true",
            "system.python_home=C:\\Program Files\\Python314",
            "server.database.password= with blanks ",
        ]))
        .unwrap();
        let values: Vec<&Value> = taken.iter().filter_map(|assignment| assignment.value.as_ref()).collect();
        assert_eq!(values, [&Value::from(8443), &Value::from("debug"), &Value::Bool(true), &Value::from("C:\\Program Files\\Python314"), &Value::from(" with blanks ")]);
        assert_eq!(parse_arguments(&arguments(&["alpha.enabled=0"])).unwrap()[0].value, Some(Value::Bool(false)));

        assert!(refusal(&["server.port=0"]).contains("server.port must be a port number"));
        assert!(refusal(&["orchestrator.port=65536"]).contains("orchestrator.port must be a port number"));
        assert!(refusal(&["server.database.port=x"]).contains("server.database.port must be a port number"));
        assert!(refusal(&["server.log_level=info"]).contains("server.log_level must be error, debug or off"));
        assert!(refusal(&["alpha.enabled=yes"]).contains("alpha.enabled must be true or false"));
        assert!(refusal(&["alpha.runner.listen=0.0.0.0:7444\n"]).contains("alpha.runner.listen holds a control character"));
        let password = refusal(&["server.database.password=a\tsecret"]);
        assert!(password.contains("server.database.password holds a control character"));
        assert!(!password.contains("secret"));
    }

    #[test]
    fn unknown_keys_repeated_keys_and_arguments_without_a_value_are_refused() {
        assert!(refusal(&["server.port=443", "server.web_api.timeout_ext_to_int=5"]).contains("server.web_api.timeout_ext_to_int is not a key that --configure sets"));
        assert!(refusal(&["server.port=443", "server.port=444"]).contains("server.port is given twice"));
        assert!(refusal(&["server.port"]).contains("entry 1 of --configure has no '='"));
    }

    #[test]
    fn the_input_gives_one_key_per_line_with_the_same_rules() {
        let lines = read_lines("server.port=8443\r\n\nserver.database.password=a = b \nsystem.python_home=\n".as_bytes()).unwrap();
        assert_eq!(lines, ["server.port=8443", "server.database.password=a = b ", "system.python_home="]);
        let assignments = parse_arguments(&lines).unwrap();
        assert_eq!(assignments.len(), 3);
        assert_eq!(assignments[1].value, Some(Value::from("a = b ")));
        assert_eq!(assignments[2].value, None);
        let lines = read_lines("server.port=8443\nserver.port\n".as_bytes()).unwrap();
        assert!(format!("{:#}", parse_arguments(&lines).err().unwrap()).contains("entry 2 of --configure has no '='"));
    }

    #[test]
    fn an_empty_value_takes_the_member_away() {
        let (folder, file) = config(Some(r#"{"server": {"port": 8443, "database": {"username": "alyvix"}}, "other": 1}"#));
        let before = std::fs::read_to_string(&file).unwrap();
        // A member that is not there, and a key that is not given: nothing changes.
        assert_eq!(configure_file(&file, &["system.python_home=", "server.database.username=alyvix"]).unwrap(), Vec::<&str>::new());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        assert_eq!(configure_file(&file, &["server.port="]).unwrap(), ["server.port"]);
        let written: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(written, serde_json::json!({"server": {"database": {"username": "alyvix"}}, "other": 1}));
        // The server does not start without the role, and the password is given or left out.
        assert!(format!("{:#}", configure_file(&file, &["server.database.username="]).err().unwrap()).contains("nothing was written"));
        assert!(refusal(&["server.database.password="]).contains("give the new password"));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_password_replaces_the_encrypted_one_and_the_password_file() {
        for other in ["encrypted_password", "password_file"] {
            let (folder, file) = config(Some(&format!(r#"{{"server": {{"database": {{"username": "alyvix", "{other}": "x", "host": "db"}}}}}}"#)));
            assert_eq!(configure_file(&file, &["server.database.password=example"]).unwrap(), ["server.database.password"]);
            let written: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
            assert_eq!(written["server"]["database"], serde_json::json!({"username": "alyvix", "host": "db", "password": "example"}), "{other}");
            std::fs::remove_dir_all(&folder).unwrap();
        }
    }

    #[test]
    fn unknown_members_and_the_order_are_kept() {
        let original = r#"{
  "zeta": {"kept": [1, 2]},
  "server": {
    "webapi_payload_MB": 10,
    "database": {"username": "alyvix", "pool_size": 4},
    "port": 443
  },
  "agents": {"delay_start": 5}
}"#;
        let (folder, file) = config(Some(original));
        let changed = configure_file(&file, &["server.port=8443", "server.database.host=db.example", "alpha.runner.listen=0.0.0.0:7444"]).unwrap();
        assert_eq!(changed, ["server.port", "server.database.host", "alpha.runner.listen"]);
        let text = std::fs::read_to_string(&file).unwrap();
        let order: Vec<usize> = ["\"zeta\"", "\"kept\"", "\"server\"", "\"webapi_payload_MB\"", "\"username\"", "\"pool_size\"", "\"host\"", "\"port\": 8443", "\"agents\"", "\"alpha\"", "\"listen\""]
            .iter()
            .map(|member| text.find(member).unwrap_or_else(|| panic!("{member} is missing in {text}")))
            .collect();
        assert!(order.is_sorted(), "{text}");
        assert!(text.contains("[1, 2]"), "{text}");
        let settings = Settings::from_text(&text, &file).unwrap();
        assert_eq!(settings.server.port, 8443);
        assert_eq!(settings.agents.delay_start, 5);
        // The same values again change nothing.
        assert_eq!(configure_file(&file, &["server.port=8443"]).unwrap(), Vec::<&str>::new());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_missing_file_becomes_a_new_one() {
        let (folder, file) = config(None);
        configure_file(&file, &["server.database.username=alyvix", "server.database.password=example", "server.database.port=5433"]).unwrap();
        let settings = Settings::from_text(&std::fs::read_to_string(&file).unwrap(), &file).unwrap();
        assert_eq!(settings.server.database.port, 5433);
        assert_eq!(settings.server.database.password.as_deref(), Some("example"));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_result_that_is_not_a_valid_configuration_writes_nothing() {
        // No role of the database: the server would not start.
        let (folder, file) = config(None);
        let error = format!("{:#}", configure_file(&file, &["server.port=8443"]).unwrap_err());
        assert!(error.contains("nothing was written"), "{error}");
        assert!(!file.exists());
        std::fs::remove_dir_all(&folder).unwrap();

        for original in [r#"{"server": "text"}"#, r#"{"server": {"database": {"username": "alyvix"}}, "orchestrator": {"port": "x"}}"#, "{ broken"] {
            let (folder, file) = config(Some(original));
            assert!(configure_file(&file, &["server.port=8443"]).is_err(), "{original}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
            std::fs::remove_dir_all(&folder).unwrap();
        }
    }

    #[test]
    fn the_password_is_never_described() {
        let assignments = parse_arguments(&arguments(&["server.database.password=example", "server.port=443"])).unwrap();
        assert_eq!(assignments[0].describe(), "server.database.password (not shown)");
        assert_eq!(assignments[1].describe(), "server.port = 443");
    }

    fn found() -> Found {
        Found {
            python_homes: vec![r"C:\Python314".to_owned(), r"C:\Python312".to_owned()],
            test_case_path: Some(r"C:\alyvix_testcases".to_owned()),
            ssl_root_cert: Some(r"C:\pg\data\root.crt".to_owned()),
            database_port: Some(5433),
        }
    }

    /// The answers of `--setup`, one line after the other.
    fn interview_with(root: &Object, found: &Found, lines: &[&str]) -> (Vec<Assignment>, String) {
        let questions = questions(root, found).unwrap();
        let mut lines = lines.iter();
        let mut out = Vec::new();
        let assignments = interview(&questions, &mut out, |_| lines.next().map(|line| (*line).to_owned()).context("no more answers")).unwrap();
        assert!(lines.next().is_none(), "answers left");
        (assignments, String::from_utf8(out).unwrap())
    }

    #[test]
    fn setup_proposes_the_current_value_then_what_it_found_then_the_default() {
        let root = parse(r#"{"system": {"python_home": "D:\\Python"}, "server": {"database": {"username": "alyvix", "encrypted_password": "x"}}}"#, Path::new("config.json")).unwrap();
        let questions = questions(&root, &found()).unwrap();
        let proposal = |name: &str| &questions.iter().find(|question| question.key.name == name).unwrap().proposal;
        assert_eq!(proposal("system.python_home"), &Proposal::Current(r"D:\Python".to_owned()));
        assert_eq!(proposal("system.test_case_path"), &Proposal::Found(r"C:\alyvix_testcases".to_owned()));
        assert_eq!(proposal("server.database.ssl_root_cert"), &Proposal::Found(r"C:\pg\data\root.crt".to_owned()));
        assert_eq!(proposal("server.database.port"), &Proposal::Found("5433".to_owned()));
        assert_eq!(proposal("server.database.username"), &Proposal::Current("alyvix".to_owned()));
        assert_eq!(proposal("server.database.password"), &Proposal::Current(String::new()));
        assert_eq!(proposal("server.port"), &Proposal::Default("443".to_owned()));
        assert_eq!(proposal("alpha.enabled"), &Proposal::Default("false".to_owned()));
        assert_eq!(proposal("alpha.runner.listen"), &Proposal::Nothing);
    }

    #[test]
    fn setup_takes_enter_as_the_proposal_and_asks_again_after_a_wrong_answer() {
        let root = Object::new();
        let lines = [
            "",                  // python_home: the first Python found
            r"E:\tests ",        // test_case_path, trimmed
            "",                  // host: the default, nothing written
            "70000",             // database port: refused...
            "5432",              // ...then taken
            "",                  // database name: the default
            "",                  // role: refused, the server needs one...
            "alyvix",            // ...then taken
            "",                  // password: refused, there is none yet...
            " example ",         // ...then taken as typed
            "",                  // ssl_root_cert: the file found
            "1",                 // alpha.enabled
            "",                  // runtime_home: nothing
            "",                  // runner listen: nothing
            "",                  // server.port: the default
            "",                  // orchestrator.port: the default
            "debug",             // log level
        ];
        let (assignments, out) = interview_with(&root, &found(), &lines);
        let written: Vec<String> = assignments.iter().map(Assignment::describe).collect();
        assert_eq!(
            written,
            [
                r"system.python_home = C:\Python314",
                r"system.test_case_path = E:\tests",
                "server.database.port = 5432",
                "server.database.username = alyvix",
                "server.database.password (not shown)",
                r"server.database.ssl_root_cert = C:\pg\data\root.crt",
                "alpha.enabled = true",
                "server.log_level = debug",
            ]
        );
        assert_eq!(assignments[4].value, Some(Value::from(" example ")));
        assert!(out.contains(r"Found on this machine: C:\Python314, C:\Python312"), "{out}");
        assert!(out.contains("The value must be a port number from 1 to 65535: type it again."), "{out}");
        assert!(out.contains("The server needs this value"), "{out}");
        assert!(out.contains("Password of that role (server.database.password): "), "{out}");

        // The answers make a configuration that a server starts with.
        let (folder, file) = config(None);
        let (text, changed) = prepare(&file, &assignments).unwrap();
        assert_eq!(changed.len(), assignments.len());
        let settings = Settings::from_text(&text, &file).unwrap();
        assert!(settings.alpha.enabled);
        assert_eq!(settings.server.database.port, 5432);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn the_installer_values_hold_no_password() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "system": {"python_home": r"C:\Python314"},
            "server": {"database": {"username": "alyvix", "password": "example", "ssl_root_cert": r"C:\pg\root.crt"}},
            "alpha": {"enabled": true},
        }))
        .unwrap();
        let values = installer_values(&settings);
        let names: Vec<&str> = values.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            ["PYTHON_HOME", "TEST_CASE_PATH", "DB_HOST", "DB_PORT", "DB_NAME", "DB_USERNAME", "DB_SSL_ROOT_CERT", "ALPHA_ENABLED", "RUNTIME_HOME", "RUNNER_LISTEN", "SERVER_PORT", "ORCHESTRATOR_PORT", "LOG_LEVEL"]
        );
        assert!(values.iter().all(|(_, value)| !value.contains("example")));
        let value = |name: &str| values.iter().find(|(found, _)| *found == name).map(|(_, value)| value.as_str());
        assert_eq!(value("ALPHA_ENABLED"), Some("1"));
        assert_eq!(value("DB_PORT"), Some("5432"));
        assert_eq!(value("DB_SSL_ROOT_CERT"), Some(r"C:\pg\root.crt"));
    }
}
