// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Windows: the proof that a caller of the internal endpoint is the account the system names.
//!
//! Windows names the process that created a socket as the owner of its connections, also after
//! that process ended; when another process has its number by then, the connection looks like
//! one of that process. So a caller also shows a secret that only its account can read: a file
//! named after the account in a folder of the administrators. The file stays the same from one
//! start of the orchestrator to the next, so a caller reads it once.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, ensure};
use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rand::RngCore;

use crate::internal_api::is_proof_file_name;
use crate::platform::acl;
use crate::platform::files::write_atomic;
use crate::platform::identity::AccountId;

/// The random bytes of a proof; it is written as hexadecimal digits.
const BYTES: usize = 32;

fn is_proof(text: &str) -> bool {
    text.len() == BYTES * 2 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Equal or not in the same time, whatever the place of the first difference.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |difference, (x, y)| difference | (x ^ y)) == 0
}

/// The proof that a request shows: the password of its Basic credentials.
pub fn shown(headers: &HeaderMap) -> Option<String> {
    let encoded = headers.get(AUTHORIZATION)?.to_str().ok()?.strip_prefix("Basic ")?;
    let credentials = String::from_utf8(STANDARD.decode(encoded).ok()?).ok()?;
    credentials.split_once(':').map(|(_, password)| password.to_owned())
}

/// The proofs of the accounts that called, and the folder of their files.
pub struct Proofs {
    dir: PathBuf,
    known: Mutex<HashMap<String, String>>,
}

impl Proofs {
    /// The folder is created and closed to everybody but the administrators. That also takes
    /// from every file the right of its account to read it; `check` gives it back.
    pub fn open(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        acl::private(&dir).with_context(|| format!("protect {}", dir.display()))?;
        Ok(Self { dir, known: Mutex::default() })
    }

    fn file(&self, account: &AccountId) -> Result<PathBuf> {
        ensure!(is_proof_file_name(&account.0), "{} is not the identifier of an account", account.0);
        Ok(self.dir.join(&account.0))
    }

    /// The proof of `account`: the one of its file, or a new one that is written there. A new
    /// file takes the permissions of the folder, so nobody but the administrators reads it yet.
    fn of(&self, account: &AccountId) -> Result<String> {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(proof) = known.get(&account.0) {
            return Ok(proof.clone());
        }
        let file = self.file(account)?;
        let proof = match std::fs::read_to_string(&file) {
            Ok(text) if is_proof(text.trim()) => text.trim().to_owned(),
            _ => {
                let mut random = [0u8; BYTES];
                rand::rngs::OsRng.fill_bytes(&mut random);
                let proof: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
                write_atomic(&file, proof.as_bytes())?;
                proof
            }
        };
        known.insert(account.0.clone(), proof.clone());
        Ok(proof)
    }

    /// Whether `shown` is the proof of `account`. When it is not, the account is given the
    /// right to read its file, so that the caller can read the proof and ask again.
    pub fn check(&self, account: &AccountId, shown: Option<&str>) -> Result<bool> {
        let proof = self.of(account)?;
        if shown.is_some_and(|shown| same(shown, &proof)) {
            return Ok(true);
        }
        let file = self.file(account)?;
        // The administrators, and the account to read.
        acl::readable_by_web_server(&file, Some(account)).with_context(|| format!("let the account read {}", file.display()))?;
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderMap;
    use axum::http::header::AUTHORIZATION;

    use super::{Proofs, is_proof, same, shown};
    use crate::platform::identity::{self, AccountId};

    fn proofs(dir: &std::path::Path) -> Proofs {
        Proofs { dir: dir.to_path_buf(), known: std::sync::Mutex::default() }
    }

    #[test]
    fn the_proof_is_the_password_of_the_basic_credentials() {
        let mut headers = HeaderMap::new();
        assert_eq!(shown(&headers), None);
        // "alyvix:00ff" in Base64.
        headers.insert(AUTHORIZATION, "Basic YWx5dml4OjAwZmY=".parse().unwrap());
        assert_eq!(shown(&headers).as_deref(), Some("00ff"));
        for other in ["Bearer YWx5dml4OjAwZmY=", "Basic not base64", "Basic YWx5dml4"] {
            headers.insert(AUTHORIZATION, other.parse().unwrap());
            assert_eq!(shown(&headers), None, "{other}");
        }
    }

    #[test]
    fn proofs_are_compared_whole() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "abcd"));
        assert!(!same("", "a"));
    }

    #[test]
    fn the_proof_of_an_account_stays_the_same_and_a_file_that_is_not_one_is_replaced() {
        let dir = std::env::temp_dir().join(format!("alyvix-proofs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let account = AccountId("S-1-5-21-1-2-3-1001".to_owned());
        let first = proofs(&dir).of(&account).unwrap();
        assert!(is_proof(&first));
        assert_eq!(std::fs::read_to_string(dir.join(&account.0)).unwrap(), first);
        // After a new start the file is read, not written again.
        assert_eq!(proofs(&dir).of(&account).unwrap(), first);
        std::fs::write(dir.join(&account.0), "something else").unwrap();
        let replaced = proofs(&dir).of(&account).unwrap();
        assert!(is_proof(&replaced) && replaced != first);
        // A name that is not the identifier of an account never becomes a path.
        assert!(proofs(&dir).of(&AccountId(r"..\config.json".to_owned())).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_the_proof_of_the_account_is_accepted() {
        // Setting the owner of a file needs an administrator.
        if !identity::current_process_is_admin() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("alyvix-proofs-{}", uuid::Uuid::new_v4()));
        let all = Proofs::open(dir.clone()).unwrap();
        let account = AccountId("S-1-5-32-545".to_owned());
        assert!(!all.check(&account, None).unwrap());
        assert!(!all.check(&account, Some(&"0".repeat(64))).unwrap());
        let proof = std::fs::read_to_string(dir.join(&account.0)).unwrap();
        assert!(all.check(&account, Some(&proof)).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
