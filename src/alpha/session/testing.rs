// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the tests with the real runtime share: where the runtime is, and test case files made by
//! the runtime itself.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::BufReader;
use tokio::process::Command;

use super::client::Session;
use super::messages::{Initialize, Initialized};

/// The folder of the Python of the runtime, from `ALYVIX_TEST_RUNTIME_HOME`.
pub fn runtime_home() -> PathBuf {
    PathBuf::from(std::env::var("ALYVIX_TEST_RUNTIME_HOME").expect("the folder of the Python of the runtime"))
}

/// The Python of the runtime.
pub fn python() -> PathBuf {
    runtime_home().join(if cfg!(windows) { "python.exe" } else { "python" })
}

/// The folder of the browsers of the runtime of the account that runs the tests.
#[cfg_attr(not(any(windows, target_os = "linux")), expect(dead_code, reason = "only the tests that start a run use it, and a run starts on Windows and on Linux"))]
pub fn browsers() -> PathBuf {
    let data = if cfg!(windows) {
        PathBuf::from(std::env::var("LOCALAPPDATA").expect("the data folder of the account"))
    } else {
        std::env::var("XDG_DATA_HOME").map_or_else(|_| PathBuf::from(std::env::var("HOME").expect("the home of the account")).join(".local/share"), PathBuf::from)
    };
    data.join("alyvix-alpha").join("browsers")
}

/// A test case and its layout: the main graph has the start node `n1` and the given nodes after
/// it, one after the other.
fn testcase(nodes: Vec<Value>) -> (Value, Value) {
    let start = |id: &str| json!({"id": id, "type": "flow.start"});
    let place = |ids: &[&str]| {
        let nodes: serde_json::Map<String, Value> = ids.iter().zip(0..).map(|(id, row)| ((*id).to_owned(), json!({"x": 0, "y": row * 120}))).collect();
        json!({"orientation": "vertical", "nodes": nodes})
    };
    let mut main = vec![start("n1")];
    main.extend(nodes);
    let ids: Vec<&str> = main.iter().filter_map(|node| node["id"].as_str()).collect();
    let edges: Vec<Value> = ids.windows(2).map(|pair| json!({"kind": "exec", "from": [pair[0], "then"], "to": [pair[1], "in"]})).collect();
    let layout = json!({
        "format": 1,
        "graphs": {"main": place(&ids), "fail": place(&["f1"]), "exit": place(&["e1"])},
        "functions": {},
    });
    let testcase = json!({
        "format": 1,
        "settings": {
            "browser": {"engine": "chromium", "viewport": {"width": 1280, "height": 800}, "device_scale_factor": 1, "locale": "en-US"},
            "screenshots": {"on_success": false, "on_failure": true, "definition": true},
            "artifacts": {"video": "on_failure", "network_log": "on_failure", "diagnostic_trace": "off"},
            "measures": {"default_detail": "basic", "timing_source": "browser", "declared_from_code": true},
        },
        "parameters": [], "variables": [],
        "graphs": {
            "main": {"nodes": main, "edges": edges},
            "fail": {"nodes": [start("f1")], "edges": []},
            "exit": {"nodes": [start("e1")], "edges": []},
        },
        "functions": {},
    });
    (testcase, layout)
}

/// The smallest test case: three graphs with a start node each.
pub fn minimal() -> (Value, Value) {
    testcase(Vec::new())
}

/// A test case that opens a page in the browser.
#[cfg_attr(not(any(windows, target_os = "linux")), expect(dead_code, reason = "only the tests that start a run use it, and a run starts on Windows and on Linux"))]
pub fn page(url: &str) -> (Value, Value) {
    testcase(vec![json!({"id": "n2", "type": "web.goto", "inputs": {"url": {"value": url}}})])
}

/// A test case with the file parameter `data`: it gives the file to a page, which shows the name
/// and the text of the file, and checks that they are `expected`.
#[cfg_attr(not(any(windows, target_os = "linux")), expect(dead_code, reason = "only the tests that start a run use it, and a run starts on Windows and on Linux"))]
pub fn giving_file(expected: &str) -> (Value, Value) {
    let page = "data:text/html,<input type=file aria-label=Data><p></p><script>document.querySelector('input').addEventListener('change', async (event) => { \
                const file = event.target.files[0]; document.querySelector('p').textContent = file.name + ': ' + await file.text(); });</script>";
    let (mut testcase, layout) = testcase(vec![
        json!({"id": "n2", "type": "web.goto", "inputs": {"url": {"value": page}}}),
        json!({"id": "n3", "type": "web.upload_file", "inputs": {"locator": {"value": {"strategy": "label", "name": "Data"}}, "file": {"param": "data"}}}),
        json!({"id": "n4", "type": "web.assert_text", "inputs": {"locator": {"value": {"strategy": "css", "value": "p"}}, "expected": {"value": expected}}}),
    ]);
    testcase["parameters"] = json!([{"name": "data", "type": "file"}]);
    (testcase, layout)
}

/// The bytes of the file of a test case. The runtime writes the file, started as the user of the
/// test: only the runtime knows the format.
#[cfg_attr(not(any(windows, target_os = "linux")), expect(dead_code, reason = "only the tests that start a run use it, and a run starts on Windows and on Linux"))]
pub async fn archive(definition: (Value, Value)) -> Vec<u8> {
    archive_requiring(definition, "").await
}

/// The bytes of the file of a test case with this `requirements.txt`; an empty text is no file.
#[cfg_attr(not(any(windows, target_os = "linux")), expect(dead_code, reason = "only the tests that start a run use it, and a run starts on Windows and on Linux"))]
pub async fn archive_requiring((testcase, layout): (Value, Value), requirements: &str) -> Vec<u8> {
    let folder = std::env::temp_dir().join(format!("alyvix-archive-test-{}", uuid::Uuid::new_v4().simple()));
    tokio::fs::create_dir(&folder).await.unwrap();
    let mut child = Command::new(python())
        .args(["-m", "alyvix", "session", "--stdio"])
        .current_dir(&folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut session = Session::new(BufReader::new(child.stdout.take().unwrap()), child.stdin.take().unwrap());
    let file = folder.join("testcase.alyvix");
    tokio::time::timeout(Duration::from_secs(60), async {
        session.call::<Initialized>("initialize", Initialize::default()).await.unwrap();
        let save = json!({"path": file.to_str().unwrap(), "testcase": testcase, "layout": layout, "code": {}, "requirements": requirements, "fresh": true});
        session.call::<Value>("save", save).await.unwrap();
        session.call::<Value>("shutdown", json!({})).await.unwrap();
        child.wait().await.unwrap();
    })
    .await
    .expect("the runtime writes the file in time");
    let bytes = tokio::fs::read(&file).await.unwrap();
    tokio::fs::remove_dir_all(&folder).await.unwrap();
    bytes
}
