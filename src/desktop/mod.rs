// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Desktop sessions of the operating system: who is logged on, logoff, the headless RDP client
//! that keeps a session connected, and the logon task that starts the agent.
//!
//! Windows sessions come from the WTS API, Linux sessions from xrdp. Every function here is
//! blocking: async callers use `spawn_blocking`.

pub mod logon_task;
pub mod rdp;
pub mod viewer;

#[cfg(target_os = "linux")]
mod xrdp;
#[cfg(windows)]
mod wts;

#[cfg(target_os = "linux")]
pub use xrdp::{list_sessions, logoff};
#[cfg(windows)]
pub use wts::{list_sessions, logoff};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// A user is logged on and a client is attached.
    Active,
    /// The user is logged on but no client is attached.
    Disconnected,
    /// Any other state (connecting, listening, resetting, ...).
    Other,
}

/// One desktop session of the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsSession {
    /// WTS session id on Windows, pid of `xrdp-sesexec` on Linux (0 when unknown).
    pub id: u32,
    pub domain: String,
    pub username: String,
    pub state: SessionState,
}

impl OsSession {
    /// Whether the session belongs to `domain\username` of an Alyvix session (case-insensitive).
    /// An empty or `.` domain means a local account. Linux accounts have no domain.
    pub fn is_account(&self, domain: &str, username: &str) -> bool {
        if !self.username.eq_ignore_ascii_case(username) {
            return false;
        }
        cfg!(not(windows)) || domain.is_empty() || domain == "." || self.domain.eq_ignore_ascii_case(domain)
    }
}

/// The desktop sessions seen by the last poll.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DesktopSnapshot {
    pub sessions: Vec<OsSession>,
}

impl DesktopSnapshot {
    /// The best state among the sessions of the account, `None` when it has no session.
    pub fn state_of(&self, domain: &str, username: &str) -> Option<SessionState> {
        let mut states = self.sessions.iter().filter(|s| s.is_account(domain, username)).map(|s| s.state);
        let first = states.next()?;
        Some(states.fold(first, |best, state| match (best, state) {
            (SessionState::Active, _) | (_, SessionState::Active) => SessionState::Active,
            (SessionState::Disconnected, _) | (_, SessionState::Disconnected) => SessionState::Disconnected,
            _ => SessionState::Other,
        }))
    }

    pub fn is_active(&self, domain: &str, username: &str) -> bool {
        self.state_of(domain, username) == Some(SessionState::Active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(domain: &str, username: &str, state: SessionState) -> OsSession {
        OsSession {
            id: 2,
            domain: domain.to_owned(),
            username: username.to_owned(),
            state,
        }
    }

    #[test]
    fn active_wins_over_disconnected() {
        let snapshot = DesktopSnapshot {
            sessions: vec![
                session("HOST", "Bot", SessionState::Disconnected),
                session("HOST", "bot", SessionState::Active),
                session("HOST", "other", SessionState::Active),
            ],
        };
        assert_eq!(snapshot.state_of("host", "BOT"), Some(SessionState::Active));
        assert_eq!(snapshot.state_of("host", "nobody"), None);
    }

    #[cfg(windows)]
    #[test]
    fn domain_must_match_unless_local() {
        let bot = session("HOST", "bot", SessionState::Active);
        assert!(bot.is_account("", "bot"));
        assert!(bot.is_account(".", "bot"));
        assert!(!bot.is_account("CONTOSO", "bot"));
    }
}
