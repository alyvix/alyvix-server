// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The master key of the secrets store and the file that holds it.
//!
//! File content, one line: `alyvix-master-key:v1:<scheme>:<base64>`.
//! - Windows, scheme `dpapi`: the key wrapped with DPAPI, machine scope. Any process of the machine
//!   could unwrap the blob, but only one that can read the file, and the ACL allows only SYSTEM and
//!   Administrators. What DPAPI adds: a copy of the file is useless on another machine.
//! - Linux, scheme `raw`: the key itself, in a `root:root 0600` file (no DPAPI on Linux).

use std::fmt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rand::RngCore;
use sha2::{Digest, Sha256};

use crate::platform::files::write_atomic;
use crate::platform::identity::hex;

const PREFIX: &str = "alyvix-master-key:v1:";
/// Not a secret: it only ties the blob to this use, so another program's DPAPI blob of the
/// machine cannot be passed off as the master key.
#[cfg(windows)]
const ENTROPY: &[u8] = b"Alyvix Server master key v1";
pub const KEY_LEN: usize = 32;

/// 32 random bytes and their id (first 8 hex digits of their SHA-256).
pub struct MasterKey {
    pub id: String,
    pub bytes: [u8; KEY_LEN],
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MasterKey({})", self.id)
    }
}

impl MasterKey {
    pub fn generate() -> Self {
        let mut bytes = [0u8; KEY_LEN];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        Self::from_bytes(bytes)
    }

    fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        let id = hex(&Sha256::digest(bytes)[..4]);
        Self { id, bytes }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let rest = text.trim().strip_prefix(PREFIX).context("not a master key file")?;
        let (scheme, encoded) = rest.split_once(':').context("not a master key file")?;
        let blob = BASE64.decode(encoded).context("the master key file is damaged")?;
        let bytes = match scheme {
            #[cfg(windows)]
            "dpapi" => dpapi::unprotect(&blob, ENTROPY).context("DPAPI cannot unwrap the master key: was the file copied from another machine?")?,
            // On Windows the key is always wrapped: a file in clear there was not written by
            // this program.
            #[cfg(unix)]
            "raw" => blob,
            other => bail!("unsupported master key scheme {other}"),
        };
        let bytes: [u8; KEY_LEN] = bytes.try_into().map_err(|_| anyhow::anyhow!("the master key has the wrong length"))?;
        Ok(Self::from_bytes(bytes))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        #[cfg(windows)]
        let line = format!("{PREFIX}dpapi:{}\n", BASE64.encode(dpapi::protect(&self.bytes, ENTROPY)?));
        #[cfg(unix)]
        let line = format!("{PREFIX}raw:{}\n", BASE64.encode(self.bytes));
        write_atomic(path, line.as_bytes())
    }
}

/// DPAPI in machine scope. The `entropy` is not a secret: it ties a blob to one use.
#[cfg(windows)]
pub(crate) mod dpapi {
    use anyhow::{Context, Result};
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };
    use windows::core::PCWSTR;

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr().cast_mut() }
    }

    /// Copy the output blob and free it.
    ///
    /// # Safety
    /// `output` must have been filled by CryptProtectData / CryptUnprotectData.
    unsafe fn take(output: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // SAFETY: guaranteed by the caller.
        unsafe {
            let data = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
            data
        }
    }

    pub fn protect(data: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
        let (input, entropy) = (blob(data), blob(entropy));
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: the input blobs point to live slices; the output is freed by `take`.
        unsafe {
            CryptProtectData(
                &raw const input,
                PCWSTR::null(),
                Some(&raw const entropy),
                None,
                None,
                CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN,
                &raw mut output,
            )
            .context("CryptProtectData failed")?;
            Ok(take(output))
        }
    }

    pub fn unprotect(data: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
        let (input, entropy) = (blob(data), blob(entropy));
        let mut output = CRYPT_INTEGER_BLOB::default();
        // SAFETY: as in `protect`.
        unsafe {
            CryptUnprotectData(
                &raw const input,
                None,
                Some(&raw const entropy),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &raw mut output,
            )
            .context("CryptUnprotectData failed")?;
            Ok(take(output))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::MasterKey;

    #[test]
    fn saved_key_loads_back() {
        let dir = std::env::temp_dir().join(format!("alyvix-master-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("master.key");
        let key = MasterKey::generate();
        key.save(&file).unwrap();
        let loaded = MasterKey::load(&file).unwrap();
        assert_eq!(loaded.bytes, key.bytes);
        assert_eq!(loaded.id, key.id);
        assert_eq!(key.id.len(), 8);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
