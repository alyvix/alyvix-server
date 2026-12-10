// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What this machine can do, found once when the orchestrator starts.
//!
//! Nothing is started here: the orchestrator runs as LocalSystem / root and never starts a program
//! from a path that a configuration value chooses. The detection reads files and the environment.
//! The test page of the browser belongs to the code that starts a run with the identity of a
//! tenant.

#[cfg(unix)]
use std::path::Path;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::config::AlphaConfig;
use crate::integrations::core_version;

/// One thing the machine can or cannot do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Capability {
    pub available: bool,
    /// Why it is not available, in words for an administrator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "alpha.runtime_home is not set.")]
    pub reason: Option<String>,
}

impl Capability {
    fn yes() -> Self {
        Self { available: true, reason: None }
    }

    fn no(reason: &str) -> Self {
        Self { available: false, reason: Some(reason.to_owned()) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    /// The desktops of the agents can be kept (Alyvix 4 test cases).
    pub desktop_sessions: Capability,
    /// A test case can run on this machine, headless, as a child with the identity of its tenant.
    pub local_runs: Capability,
}

/// What the orchestrator found at its start: the web server asks for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Detected {
    /// The version of the runtime installed in `alpha.runtime_home`.
    pub runtime_version: Option<String>,
    pub capabilities: Capabilities,
}

/// The facts that the capabilities are worked out from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub in_container: bool,
    /// Windows, or Linux with xrdp installed.
    pub keeps_desktops: bool,
    /// `alpha.runtime_home` names a folder.
    pub runtime_configured: bool,
    pub runtime_version: Option<String>,
}

/// Docker, Podman and systemd-nspawn leave one of these files in their containers.
#[cfg(unix)]
const CONTAINER_MARKS: [&str; 3] = ["/.dockerenv", "/run/.containerenv", "/run/systemd/container"];
/// Kubernetes sets the first variable in every pod; Podman, LXC and the Alyvix images the second.
#[cfg(unix)]
const CONTAINER_VARIABLES: [&str; 2] = ["KUBERNETES_SERVICE_HOST", "container"];
#[cfg(unix)]
const XRDP_PROGRAMS: [&str; 2] = ["/usr/sbin/xrdp", "/usr/local/sbin/xrdp"];

/// shortcut: an engine that leaves no mark is not seen, so the Alyvix images set the variable
/// `container` themselves; read the control groups if an image of somebody else needs it.
#[cfg(unix)]
fn in_container() -> bool {
    CONTAINER_MARKS.iter().any(|mark| Path::new(mark).exists())
        || CONTAINER_VARIABLES.iter().any(|name| std::env::var_os(name).is_some())
}

/// Windows containers are not a place where the server is installed.
#[cfg(windows)]
fn in_container() -> bool {
    false
}

#[cfg(unix)]
fn keeps_desktops() -> bool {
    XRDP_PROGRAMS.iter().any(|program| Path::new(program).is_file())
}

/// Remote Desktop Services are a part of every Windows.
#[cfg(windows)]
fn keeps_desktops() -> bool {
    true
}

impl Host {
    pub async fn probe(settings: &AlphaConfig) -> Result<Self, tokio::task::JoinError> {
        let (in_container, keeps_desktops) = tokio::task::spawn_blocking(|| (in_container(), keeps_desktops())).await?;
        Ok(Self {
            in_container,
            keeps_desktops,
            runtime_configured: !settings.runtime_home.is_empty(),
            runtime_version: core_version::installed_version(&settings.runtime_home, core_version::RUNTIME).await,
        })
    }

    pub fn capabilities(&self) -> Capabilities {
        let desktop_sessions = if self.in_container {
            Capability::no("A container keeps no desktops.")
        } else if !self.keeps_desktops {
            Capability::no("xrdp is not installed.")
        } else {
            Capability::yes()
        };
        let local_runs = if self.in_container {
            Capability::no("In a container every run goes to a runner.")
        } else if !self.runtime_configured {
            Capability::no("alpha.runtime_home is not set.")
        } else if self.runtime_version.is_none() {
            Capability::no("The Alyvix runtime is not installed in the folder of alpha.runtime_home.")
        } else {
            Capability::yes()
        };
        Capabilities { desktop_sessions, local_runs }
    }
}

impl Detected {
    pub fn of(host: &Host) -> Self {
        Self { runtime_version: host.runtime_version.clone(), capabilities: host.capabilities() }
    }

    /// The lines that the orchestrator prints once at its start.
    pub fn report(&self) -> Vec<String> {
        let line = |name: &str, capability: &Capability| match &capability.reason {
            Some(reason) if !capability.available => format!("  {name}: no ({reason})"),
            _ => format!("  {name}: {}", if capability.available { "yes" } else { "no" }),
        };
        vec![
            "Capabilities of this machine:".to_owned(),
            line("desktop sessions", &self.capabilities.desktop_sessions),
            line("local runs", &self.capabilities.local_runs),
            format!("  runtime: {}", self.runtime_version.as_deref().unwrap_or("not installed")),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> Host {
        Host { in_container: false, keeps_desktops: true, runtime_configured: true, runtime_version: Some("1.0.0".to_owned()) }
    }

    #[test]
    fn a_host_with_the_runtime_does_everything() {
        let capabilities = host().capabilities();
        assert_eq!(capabilities.desktop_sessions, Capability::yes());
        assert_eq!(capabilities.local_runs, Capability::yes());
    }

    #[test]
    fn a_container_keeps_no_desktops_and_runs_nothing_itself() {
        let capabilities = Host { in_container: true, ..host() }.capabilities();
        assert!(!capabilities.desktop_sessions.available);
        assert!(!capabilities.local_runs.available);
        assert_eq!(capabilities.local_runs.reason.as_deref(), Some("In a container every run goes to a runner."));
    }

    #[test]
    fn no_local_runs_without_the_runtime() {
        let unset = Host { runtime_configured: false, runtime_version: None, ..host() }.capabilities();
        assert_eq!(unset.local_runs.reason.as_deref(), Some("alpha.runtime_home is not set."));
        let missing = Host { runtime_version: None, ..host() }.capabilities();
        assert!(!missing.local_runs.available);
        assert!(missing.local_runs.reason.is_some_and(|reason| reason.contains("not installed")));
        assert!(missing.desktop_sessions.available);
    }

    #[test]
    fn linux_without_xrdp_keeps_no_desktops() {
        let capabilities = Host { keeps_desktops: false, ..host() }.capabilities();
        assert_eq!(capabilities.desktop_sessions.reason.as_deref(), Some("xrdp is not installed."));
        assert!(capabilities.local_runs.available);
    }

    #[test]
    fn the_report_names_every_capability_and_the_reason() {
        let report = Detected::of(&Host { in_container: true, runtime_version: None, ..host() }).report();
        assert_eq!(report.len(), 4);
        assert_eq!(report[1], "  desktop sessions: no (A container keeps no desktops.)");
        assert_eq!(report[3], "  runtime: not installed");
        assert_eq!(Detected::of(&host()).report()[2], "  local runs: yes");
    }

    #[test]
    fn a_reason_is_left_out_of_the_json_when_there_is_none() {
        let json = serde_json::to_value(Detected::of(&host())).unwrap();
        assert_eq!(json["capabilities"]["local_runs"], serde_json::json!({"available": true}));
        assert_eq!(serde_json::from_value::<Detected>(json).unwrap(), Detected::of(&host()));
    }
}
