// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The session protocol of the runtime, from the side of the server: the server is the host of
//! the process of a run. The protocol goes over a reader and a writer, whatever they are: the
//! pipe of a child on this machine, or the connection of a runner.

// The compiler says when the code that starts a run uses the session: this line goes away then.
#![cfg_attr(not(test), expect(dead_code, reason = "the code that starts a run is not written yet"))]

pub mod client;
pub mod framing;
pub mod messages;
#[cfg(test)]
pub mod testing;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::time::Duration;

    use serde_json::{Map, Value, json};
    use tokio::io::BufReader;
    use tokio::process::Command;

    use super::client::Session;
    use super::messages::{Initialize, Initialized, Load, PROTOCOL_VERSION, RUN_FINISHED, RunFinished, RunOptions, Started, Trigger};
    use super::testing::{minimal, python};
    use crate::alpha::entities::enums::{Platform, RunExit};

    #[tokio::test]
    #[ignore = "needs ALYVIX_TEST_RUNTIME_HOME"]
    async fn the_real_runtime_runs_a_test_case_and_writes_its_report() {
        let folder = std::env::temp_dir().join(format!("alyvix-session-test-{}", uuid::Uuid::new_v4().simple()));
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

        let finished = tokio::time::timeout(Duration::from_secs(120), async {
            let runtime: Initialized = session.call("initialize", Initialize::default()).await.unwrap();
            assert_eq!(runtime.protocol_version, PROTOCOL_VERSION);
            assert!(!runtime.runtime_version.is_empty());
            let here = if cfg!(windows) {
                Platform::Windows
            } else if cfg!(target_os = "macos") {
                Platform::Macos
            } else {
                Platform::Linux
            };
            assert_eq!(runtime.platform, here);
            assert!(runtime.capabilities.iter().any(|capability| capability == "browser"));

            let (testcase, layout) = minimal();
            let file = folder.join("minimal.alyvix");
            let path = file.to_str().unwrap();
            let save = json!({"path": path, "testcase": testcase, "layout": layout, "code": {}, "fresh": true});
            session.call::<Value>("save", save).await.unwrap();
            session.call::<Value>("load", Load { path }).await.unwrap();

            let options = RunOptions {
                trigger: Trigger::Schedule,
                testcase_name: "minimal".to_owned(),
                arguments: Map::new(),
                secrets: BTreeMap::new(),
                files: BTreeMap::new(),
                report_dir: folder.join("report").to_str().unwrap().to_owned(),
                store_screenshots: false,
            };
            let started: Started = session.call("run", options).await.unwrap();
            let finished: RunFinished = loop {
                let event = session.next_event().await.unwrap();
                if event.method == RUN_FINISHED {
                    break event.read().unwrap();
                }
            };
            assert_eq!(finished.run_id, started.run_id);
            session.call::<Value>("shutdown", json!({})).await.unwrap();
            finished
        })
        .await
        .expect("the runtime answers in time");

        assert_eq!((finished.exit, finished.state, finished.error_code), (RunExit::Ok, 0, None));
        let report = PathBuf::from(finished.report_path.expect("a run with a report folder writes a report"));
        assert!(report.starts_with(folder.join("report")) && report.is_file());
        let status = tokio::time::timeout(Duration::from_secs(60), child.wait()).await.expect("the runtime ends after shutdown").unwrap();
        assert!(status.success());
        tokio::fs::remove_dir_all(&folder).await.unwrap();
    }
}
