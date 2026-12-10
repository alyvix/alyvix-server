// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! License v2: request creation, license decoding and signature check.
//!
//! The format is shared with the Alyvix license server: AES-256-CBC (PKCS#7) for the payload,
//! RSA-OAEP(SHA-256) for the session key and RSA PKCS#1 v1.5 (SHA-256) for the signature.

use std::path::Path;

use aes::Aes256;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use cbc::{Decryptor, Encryptor};
use chrono::{DateTime, FixedOffset, Local, Months, TimeZone, Utc};
use pbkdf2::pbkdf2_hmac;
use pbkdf2::sha2::Sha256 as PbkdfSha256;
use rand::RngCore;
use rand::rngs::OsRng;
use rsa::pkcs1::{DecodeRsaPrivateKey, DecodeRsaPublicKey, EncodeRsaPrivateKey};
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePublicKey, LineEnding};
use rsa::sha2::Sha256;
use rsa::signature::Verifier;
use rsa::{Oaep, RsaPrivateKey, RsaPublicKey};
use serde::Serialize;
use serde_json::Value;

const PBKDF2_ITERATIONS: u32 = 112_352;
const LICENSE_VERSION: u32 = 2;
const LOCAL_KEY_BITS: usize = 2048;

type Aes256CbcEnc = Encryptor<Aes256>;
type Aes256CbcDec = Decryptor<Aes256>;

/// Key files used by the license exchange.
pub struct KeyFiles<'a> {
    pub alyvix_public_key: &'a Path,
    pub alyvix_signature_key: &'a Path,
    pub local_public_key: &'a Path,
    pub local_private_key: &'a Path,
}

#[derive(Serialize)]
struct InstanceMessage<'a> {
    instance_code: &'a str,
    fqdn: &'a str,
}

#[derive(Serialize)]
struct LicenseRequest {
    encrypted_message: String,
    session_key: String,
    public_key: String,
    request_date: String,
    iv: String,
    license_version: u32,
}

/// Content of a decrypted, signed license.
#[derive(Debug, Clone)]
pub struct LicenseDetails {
    pub expiration_date: DateTime<FixedOffset>,
    pub instance_code: String,
    pub sessions_number: i64,
    pub subscription_plan: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpirationTag {
    Active,
    Expiring,
    Expired,
    Disabled,
}

impl ExpirationTag {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "ACTIVE",
            Self::Expiring => "EXPIRING",
            Self::Expired => "EXPIRED",
            Self::Disabled => "DISABLED",
        }
    }
}

/// Instance code of a server: PBKDF2-HMAC-SHA256 of the FQDN, salted with the server id.
pub fn instance_code(fqdn: &str, server_id: &str) -> Result<String> {
    let salt = decode_hex(server_id).context("server_id is not a hex string")?;
    let mut key = [0u8; 32];
    pbkdf2_hmac::<PbkdfSha256>(fqdn.as_bytes(), &salt, PBKDF2_ITERATIONS, &mut key);
    Ok(B64.encode(key))
}

/// Return `(is_valid, tag)` for a license issued to `license_code`.
pub fn evaluate_expiration(
    license_code: &str,
    expiration_date: Option<DateTime<FixedOffset>>,
    server_code: &str,
    now: DateTime<Utc>,
) -> (bool, ExpirationTag) {
    let Some(expiration) = expiration_date else {
        return (false, ExpirationTag::Disabled);
    };
    if license_code != server_code {
        return (false, ExpirationTag::Disabled);
    }
    let expiration = expiration.with_timezone(&Utc);
    let now_plus_one_month = now.checked_add_months(Months::new(1)).unwrap_or(now);
    if now >= expiration {
        (false, ExpirationTag::Expired)
    } else if now_plus_one_month >= expiration {
        (true, ExpirationTag::Expiring)
    } else {
        (true, ExpirationTag::Active)
    }
}

pub fn create_request(instance_code: &str, fqdn: &str, keys: &KeyFiles<'_>) -> Result<String> {
    let plaintext = serde_json::to_vec(&InstanceMessage { instance_code, fqdn })
        .context("encode license request payload")?;

    let mut rng = OsRng;
    let mut aes_key = [0u8; 32];
    let mut iv = [0u8; 16];
    rng.fill_bytes(&mut aes_key);
    rng.fill_bytes(&mut iv);

    let ciphertext = Aes256CbcEnc::new_from_slices(&aes_key, &iv)
        .map_err(|err| anyhow!("invalid AES key or IV: {err}"))?
        .encrypt_padded_vec::<Pkcs7>(&plaintext);

    let alyvix_public = load_rsa_public(&read_pem(keys.alyvix_public_key)?)
        .with_context(|| format!("import {}", keys.alyvix_public_key.display()))?;
    let encrypted_key = alyvix_public
        .encrypt(&mut rng, Oaep::new::<Sha256>(), &aes_key)
        .context("encrypt the AES session key with the Alyvix public key")?;

    let request = LicenseRequest {
        encrypted_message: B64.encode(ciphertext),
        session_key: B64.encode(encrypted_key),
        public_key: read_pem(keys.local_public_key)?,
        request_date: Local::now().format("%Y/%m/%d %H:%M UTC%z").to_string(),
        iv: B64.encode(iv),
        license_version: LICENSE_VERSION,
    };
    let request_json = serde_json::to_vec(&request).context("encode license request")?;
    Ok(B64.encode(request_json))
}

/// Decrypt a v2 license and check its signature.
pub fn decode_license(license_text: &str, keys: &KeyFiles<'_>) -> Result<LicenseDetails> {
    let license_text = license_text.trim().trim_start_matches('\u{feff}');
    if license_text.is_empty() {
        bail!("the license is empty");
    }
    let decoded = decode_base64(license_text).context("the license is not valid base64")?;
    let envelope: Value = serde_json::from_slice(&decoded)
        .context("the license does not contain a JSON object after base64 decoding")?;
    match envelope.get("license_version").and_then(Value::as_i64) {
        Some(2) => {}
        Some(other) => bail!("license_version {other} is not supported; only version 2 is"),
        None => bail!("license_version is missing; only version 2 is supported"),
    }

    let encrypted_message = decode_base64(require_str(&envelope, "encrypted_message")?)
        .context("decode encrypted_message")?;
    let session_key_encrypted =
        decode_base64(require_str(&envelope, "session_key")?).context("decode session_key")?;
    let signature =
        decode_base64(require_str(&envelope, "signature")?).context("decode signature")?;
    let iv = decode_base64(require_str(&envelope, "iv")?).context("decode iv")?;
    if iv.len() != 16 {
        bail!("iv must be 16 bytes, found {}", iv.len());
    }

    let private_key = load_rsa_private(&read_pem(keys.local_private_key)?)
        .with_context(|| format!("import {}", keys.local_private_key.display()))?;
    let aes_key = private_key
        .decrypt(Oaep::new::<Sha256>(), &session_key_encrypted)
        .context("decrypt the session key with the local private key")?;
    if aes_key.len() != 32 {
        bail!("session key must be 32 bytes, found {}", aes_key.len());
    }

    let plaintext = Aes256CbcDec::new_from_slices(&aes_key, &iv)
        .map_err(|err| anyhow!("invalid AES key or IV: {err}"))?
        .decrypt_padded_vec::<Pkcs7>(&encrypted_message)
        .map_err(|_| anyhow!("decrypt the license payload"))?;

    let signature_key = load_rsa_public(&read_pem(keys.alyvix_signature_key)?)
        .with_context(|| format!("import {}", keys.alyvix_signature_key.display()))?;
    verify_signature(signature_key, &plaintext, &signature)?;

    let details: Value =
        serde_json::from_slice(&plaintext).context("the license payload is not JSON")?;
    let sessions_number = details
        .get("sessions_number")
        .and_then(Value::as_i64)
        .context("sessions_number must be an integer")?;
    // The start date is not used, but a license without a valid one is malformed.
    parse_license_datetime(require_str(&details, "start_date")?)?;
    Ok(LicenseDetails {
        expiration_date: parse_license_datetime(require_str(&details, "expiration_date")?)?,
        instance_code: require_str(&details, "instance_code")?.to_owned(),
        sessions_number,
        subscription_plan: require_str(&details, "subscription_plan")?.to_owned(),
    })
}

/// Create the local key pair (PKCS#1 private key, SPKI public key) when it is missing.
pub fn ensure_local_keys(private_key_file: &Path, public_key_file: &Path) -> Result<bool> {
    if private_key_file.is_file() && public_key_file.is_file() {
        return Ok(false);
    }
    if let Some(parent) = private_key_file.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let private = RsaPrivateKey::new(&mut OsRng, LOCAL_KEY_BITS).context("generate RSA key")?;
    let public = RsaPublicKey::from(&private);
    let private_pem = private
        .to_pkcs1_pem(LineEnding::LF)
        .context("encode the private key")?;
    let public_pem = public
        .to_public_key_pem(LineEnding::LF)
        .context("encode the public key")?;
    std::fs::write(private_key_file, private_pem.as_bytes())
        .with_context(|| format!("write {}", private_key_file.display()))?;
    std::fs::write(public_key_file, public_pem.as_bytes())
        .with_context(|| format!("write {}", public_key_file.display()))?;
    Ok(true)
}

fn verify_signature(public_key: RsaPublicKey, message: &[u8], signature: &[u8]) -> Result<()> {
    let verifying_key = VerifyingKey::<Sha256>::new(public_key);
    let signature =
        Signature::try_from(signature).map_err(|_| anyhow!("The signature is not valid."))?;
    verifying_key
        .verify(message, &signature)
        .map_err(|_| anyhow!("The signature is not valid."))
}

fn parse_license_datetime(value: &str) -> Result<DateTime<FixedOffset>> {
    let invalid = || format!("date {value:?} is not in the form YYYY/MM/DD HH:MM UTC±HHMM");
    let (wall, offset) = value.rsplit_once(" UTC").with_context(invalid)?;
    let naive =
        chrono::NaiveDateTime::parse_from_str(wall, "%Y/%m/%d %H:%M").with_context(invalid)?;
    let offset = parse_offset(offset)
        .with_context(|| format!("date {value:?} has an invalid timezone offset"))?;
    offset
        .from_local_datetime(&naive)
        .single()
        .context("date is not a valid local time")
}

fn parse_offset(value: &str) -> Result<FixedOffset> {
    let value = value.trim();
    let (sign, rest) = match value.as_bytes().first() {
        Some(b'+') => (1, &value[1..]),
        Some(b'-') => (-1, &value[1..]),
        _ => bail!("offset must start with + or -"),
    };
    let (hours, minutes) = if rest.len() == 4 && rest.chars().all(|c| c.is_ascii_digit()) {
        (&rest[..2], &rest[2..])
    } else if rest.len() == 5 && rest.as_bytes().get(2) == Some(&b':') {
        (&rest[..2], &rest[3..])
    } else {
        bail!("offset must be ±HHMM");
    };
    let hours: i32 = hours.parse().context("invalid offset hours")?;
    let minutes: i32 = minutes.parse().context("invalid offset minutes")?;
    if !(0..24).contains(&hours) || !(0..60).contains(&minutes) {
        bail!("offset is out of range");
    }
    FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60)).context("offset is out of range")
}

fn read_pem(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

fn load_rsa_public(pem: &str) -> Result<RsaPublicKey> {
    if pem.contains("BEGIN RSA PUBLIC KEY") {
        RsaPublicKey::from_pkcs1_pem(pem).context("parse PKCS#1 public key")
    } else {
        RsaPublicKey::from_public_key_pem(pem).context("parse public key")
    }
}

fn load_rsa_private(pem: &str) -> Result<RsaPrivateKey> {
    if pem.contains("BEGIN RSA PRIVATE KEY") {
        RsaPrivateKey::from_pkcs1_pem(pem).context("parse PKCS#1 private key")
    } else {
        RsaPrivateKey::from_pkcs8_pem(pem).context("parse private key")
    }
}

fn require_str<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing string field {key}"))
}

fn decode_base64(value: &str) -> Result<Vec<u8>> {
    let compact: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    B64.decode(compact).context("invalid base64")
}

fn decode_hex(value: &str) -> Result<Vec<u8>> {
    let hex: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        bail!("expected an even number of hex digits");
    }
    (0..hex.len())
        .step_by(2)
        .map(|index| {
            hex.get(index..index + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .context("invalid hex digit")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use rsa::pkcs1v15::SigningKey;
    use rsa::signature::{SignatureEncoding, Signer};

    use super::*;

    fn utc(y: i32, m: u32, d: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, 0, 0, 0).unwrap()
    }

    #[test]
    fn expiration_tags() {
        let expiration = Some(utc(2026, 6, 1).fixed_offset());
        assert_eq!(
            evaluate_expiration("a", expiration, "a", utc(2026, 1, 1)),
            (true, ExpirationTag::Active)
        );
        assert_eq!(
            evaluate_expiration("a", expiration, "a", utc(2026, 5, 15)),
            (true, ExpirationTag::Expiring)
        );
        assert_eq!(
            evaluate_expiration("a", expiration, "a", utc(2026, 6, 1)),
            (false, ExpirationTag::Expired)
        );
        assert_eq!(
            evaluate_expiration("a", expiration, "b", utc(2026, 1, 1)),
            (false, ExpirationTag::Disabled)
        );
        assert_eq!(
            evaluate_expiration("a", None, "a", utc(2026, 1, 1)),
            (false, ExpirationTag::Disabled)
        );
    }

    #[test]
    fn parses_license_dates() {
        let date = parse_license_datetime("2027/03/04 10:20 UTC+0100").unwrap();
        assert_eq!(
            date.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
            "2027-03-04T10:20:00+01:00"
        );
        assert!(parse_license_datetime("2027-03-04").is_err());
    }

    #[test]
    fn instance_code_is_stable() {
        let first = instance_code("host.example.com", "00ff10").unwrap();
        assert_eq!(first, instance_code("host.example.com", "00FF10").unwrap());
        assert!(instance_code("host", "xyz").is_err());
    }

    /// Build a license as the license server does and import it.
    #[test]
    fn decodes_a_signed_license() {
        let dir = std::env::temp_dir().join(format!("alyvix-license-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let local_private = dir.join("private.key");
        let local_public = dir.join("public.pem");
        ensure_local_keys(&local_private, &local_public).unwrap();

        let signer = RsaPrivateKey::new(&mut OsRng, 2048).unwrap();
        let signature_key = dir.join("signature.pem");
        std::fs::write(
            &signature_key,
            RsaPublicKey::from(&signer)
                .to_public_key_pem(LineEnding::LF)
                .unwrap(),
        )
        .unwrap();

        let payload = serde_json::json!({
            "start_date": "2026/01/01 00:00 UTC+0000",
            "expiration_date": "2027/01/01 00:00 UTC+0000",
            "instance_code": "code",
            "sessions_number": 3,
            "subscription_plan": "Enterprise",
        })
        .to_string();
        let mut aes_key = [0u8; 32];
        let mut iv = [0u8; 16];
        OsRng.fill_bytes(&mut aes_key);
        OsRng.fill_bytes(&mut iv);
        let encrypted = Aes256CbcEnc::new_from_slices(&aes_key, &iv)
            .unwrap()
            .encrypt_padded_vec::<Pkcs7>(payload.as_bytes());
        let local_key = load_rsa_public(&read_pem(&local_public).unwrap()).unwrap();
        let session_key = local_key
            .encrypt(&mut OsRng, Oaep::new::<Sha256>(), &aes_key)
            .unwrap();
        let signature = SigningKey::<Sha256>::new(signer).sign(payload.as_bytes());
        let license = B64.encode(
            serde_json::json!({
                "encrypted_message": B64.encode(encrypted),
                "session_key": B64.encode(session_key),
                "signature": B64.encode(signature.to_vec()),
                "iv": B64.encode(iv),
                "license_version": 2,
            })
            .to_string(),
        );

        let keys = KeyFiles {
            alyvix_public_key: &local_public,
            alyvix_signature_key: &signature_key,
            local_public_key: &local_public,
            local_private_key: &local_private,
        };
        let details = decode_license(&license, &keys).unwrap();
        assert_eq!(details.instance_code, "code");
        assert_eq!(details.sessions_number, 3);
        assert_eq!(details.subscription_plan, "Enterprise");

        let request = create_request("code", "host.example", &keys).unwrap();
        let envelope: Value = serde_json::from_slice(&B64.decode(request).unwrap()).unwrap();
        assert_eq!(envelope["license_version"], 2);

        let tampered_keys = KeyFiles {
            alyvix_signature_key: &local_public,
            ..keys
        };
        assert!(decode_license(&license, &tampered_keys).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
