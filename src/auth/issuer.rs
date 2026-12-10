// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A second issuer of signed tokens: an identity provider that speaks OpenID Connect, where the
//! users of the new test cases sign in. The first issuer is the key file of NetEye.
//!
//! The provider signs with keys that it changes over time. Its public keys are read from the
//! address of its key set and kept in memory: they are read again when they are old, and when a
//! token names a key that is not among them, which is how a new key of the provider arrives.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use jsonwebtoken::jwk::{Jwk, JwkSet};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::RwLock;

use super::RoleMapping;
use crate::config::IdentityProviderConfig;

/// The signatures that are taken: the ones made with a private key. Never a shared secret.
const ALGORITHMS: [Algorithm; 8] =
    [Algorithm::RS256, Algorithm::RS384, Algorithm::RS512, Algorithm::PS256, Algorithm::PS384, Algorithm::PS512, Algorithm::ES256, Algorithm::ES384];
/// The keys are read again after this time, so a key that the provider removed stops being
/// trusted.
const KEYS_LIFE: Duration = Duration::from_secs(60 * 60);
/// The shortest time between two reads of the keys: a token that names an unknown key does not
/// make the server ask the provider at every request.
const KEYS_PAUSE: Duration = Duration::from_secs(60);
const TIMEOUT: Duration = Duration::from_secs(10);
/// The largest key set that is read.
const KEYS_MAX_BYTES: usize = 1024 * 1024;
/// The clocks of the provider and of the server may differ by this much.
const LEEWAY_SECONDS: u64 = 60;

/// A key set as the provider sends it. A key of a kind that is not known is left out, so that it
/// does not hide the others.
#[derive(Deserialize)]
struct SentKeys {
    keys: Vec<Value>,
}

struct Keys {
    set: JwkSet,
    /// When the provider was asked last, with or without an answer.
    asked_at: Option<Instant>,
    /// When the provider answered last.
    read_at: Option<Instant>,
}

pub struct Issuer {
    issuer: String,
    audience: String,
    keys_url: Url,
    client: reqwest::Client,
    pause: Duration,
    keys: RwLock<Keys>,
    /// The roles and the tenants in the claims of the tokens of this issuer.
    pub mapping: Arc<RoleMapping>,
}

impl Issuer {
    pub fn new(config: &IdentityProviderConfig) -> Result<Self> {
        Self::with_pause(config, KEYS_PAUSE)
    }

    fn with_pause(config: &IdentityProviderConfig, pause: Duration) -> Result<Self> {
        if config.issuer.is_empty() || config.audience.is_empty() {
            bail!("alpha.identity_provider needs an issuer and an audience");
        }
        let keys_url = Url::parse(&config.jwks_url).context("alpha.identity_provider.jwks_url is not an address")?;
        // Plain HTTP only for a provider on this machine.
        let local = matches!(keys_url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        if keys_url.scheme() != "https" && !(keys_url.scheme() == "http" && local) {
            bail!("alpha.identity_provider.jwks_url must start with https://");
        }
        let mapping = RoleMapping::from_rules(&config.mapping).context("alpha.identity_provider.mapping")?;
        // The address of the keys is the one of the configuration, and no other.
        let client = reqwest::Client::builder().timeout(TIMEOUT).redirect(reqwest::redirect::Policy::none()).build()?;
        let keys = RwLock::new(Keys { set: JwkSet { keys: Vec::new() }, asked_at: None, read_at: None });
        Ok(Self { issuer: config.issuer.clone(), audience: config.audience.clone(), keys_url, client, pause, keys, mapping: Arc::new(mapping) })
    }

    async fn read_keys(&self) -> Result<JwkSet> {
        let mut response = self.client.get(self.keys_url.clone()).send().await?.error_for_status()?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > KEYS_MAX_BYTES {
                bail!("the key set is larger than {KEYS_MAX_BYTES} bytes");
            }
            body.extend_from_slice(&chunk);
        }
        let sent: SentKeys = serde_json::from_slice(&body).context("the key set is not valid JSON")?;
        Ok(JwkSet { keys: sent.keys.into_iter().filter_map(|key| serde_json::from_value::<Jwk>(key).ok()).collect() })
    }

    /// The key that a token names. The provider is asked when the keys are old or the key is not
    /// among them, with a pause between two reads. When it does not answer, the keys it gave
    /// before are still used.
    async fn key(&self, kid: &str) -> Option<DecodingKey> {
        {
            let keys = self.keys.read().await;
            let fresh = keys.read_at.is_some_and(|at| at.elapsed() < KEYS_LIFE);
            if fresh && let Some(key) = keys.set.find(kid) {
                return DecodingKey::from_jwk(key).ok();
            }
        }
        // One request at a time asks the provider; the others wait and find its answer.
        let mut keys = self.keys.write().await;
        if keys.asked_at.is_none_or(|at| at.elapsed() >= self.pause) {
            match self.read_keys().await {
                Ok(set) => {
                    keys.set = set;
                    keys.read_at = Some(Instant::now());
                }
                Err(error) => tracing::error!("The keys of the identity provider cannot be read from {}: {error:#}", self.keys_url),
            }
            keys.asked_at = Some(Instant::now());
        }
        keys.set.find(kid).and_then(|key| DecodingKey::from_jwk(key).ok())
    }

    /// The claims of a token of this issuer. `None`: the token is not a valid token of it.
    pub async fn verify(&self, token: &str) -> Option<Value> {
        let header = jsonwebtoken::decode_header(token).ok()?;
        if !ALGORITHMS.contains(&header.alg) {
            return None;
        }
        let key = self.key(header.kid.as_deref()?).await?;
        let mut validation = Validation::new(header.alg);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[&self.audience]);
        validation.leeway = LEEWAY_SECONDS;
        match jsonwebtoken::decode::<Value>(token, &key, &validation) {
            Ok(token) => Some(token.claims),
            Err(error) => {
                tracing::debug!("A token of the identity provider was refused: {error}");
                None
            }
        }
    }
}

/// An identity provider for tests, on the loopback address.
#[cfg(test)]
pub mod testing {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::routing::get;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use jsonwebtoken::{Algorithm, EncodingKey, Header};
    use rand::rngs::OsRng;
    use rsa::RsaPrivateKey;
    use rsa::pkcs1::EncodeRsaPrivateKey;
    use rsa::pkcs8::LineEnding;
    use rsa::traits::PublicKeyParts;
    use serde_json::{Value, json};

    /// The key set that the provider sends now, and how many times it was read.
    pub struct Provider {
        pub keys: Mutex<String>,
        pub reads: AtomicUsize,
    }

    impl Provider {
        pub fn with(keys: &[&Value]) -> Arc<Self> {
            Arc::new(Self { keys: Mutex::new(json!({"keys": keys}).to_string()), reads: AtomicUsize::new(0) })
        }
    }

    /// Starts the provider and gives the address of its key set.
    pub async fn serve(provider: Arc<Provider>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}/keys", listener.local_addr().unwrap().port());
        let app = Router::new().route(
            "/keys",
            get(move || {
                let provider = provider.clone();
                async move {
                    provider.reads.fetch_add(1, Ordering::SeqCst);
                    provider.keys.lock().unwrap().clone()
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    /// A signing key with its name, and its public half as the provider sends it.
    pub fn signing_key(kid: &str) -> (EncodingKey, Value) {
        let private = RsaPrivateKey::new(&mut OsRng, 2048).unwrap();
        let (n, e) = (URL_SAFE_NO_PAD.encode(private.n().to_bytes_be()), URL_SAFE_NO_PAD.encode(private.e().to_bytes_be()));
        let encoding = EncodingKey::from_rsa_pem(private.to_pkcs1_pem(LineEnding::LF).unwrap().as_bytes()).unwrap();
        (encoding, json!({"kty": "RSA", "kid": kid, "use": "sig", "alg": "RS256", "n": n, "e": e}))
    }

    pub fn signed(key: &EncodingKey, kid: Option<&str>, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = kid.map(str::to_owned);
        jsonwebtoken::encode(&header, claims, key).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::json;

    use super::testing::{Provider, serve, signed, signing_key};
    use super::*;
    use crate::auth::Role;

    const ISSUER: &str = "https://login.example.com/realms/alyvix";
    const AUDIENCE: &str = "alyvix-studio";

    fn config(jwks_url: &str) -> IdentityProviderConfig {
        serde_json::from_value(json!({
            "issuer": ISSUER,
            "jwks_url": jwks_url,
            "audience": AUDIENCE,
            "mapping": {"role": {"editor": [["$.groups[?(@ == 'alyvix-editors')]"]]}, "tenants": "$.tenants"}
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn a_token_of_the_provider_is_verified_with_its_keys_which_are_read_again_when_they_change() {
        let (first, first_public) = signing_key("k1");
        // A key of a kind that is not known does not hide the good one.
        let provider = Provider::with(&[&json!({"kty": "unknown", "kid": "x"}), &first_public]);
        let url = serve(provider.clone()).await;
        let reads = || provider.reads.load(Ordering::SeqCst);

        let now = jsonwebtoken::get_current_timestamp();
        let claims = json!({"iss": ISSUER, "aud": AUDIENCE, "exp": now + 600, "preferred_username": "anna", "groups": ["alyvix-editors"], "tenants": ["master"]});
        let with = |name: &str, value: Value| {
            let mut changed = claims.clone();
            changed[name] = value;
            changed
        };

        let issuer = Issuer::new(&config(&url)).unwrap();
        // A good token; its claims are read with the mapping of the issuer. The keys are read once.
        let verified = issuer.verify(&signed(&first, Some("k1"), &claims)).await.unwrap();
        assert!(issuer.mapping.has_role(Role::Editor, &verified) && !issuer.mapping.has_role(Role::Admin, &verified));
        assert_eq!(issuer.mapping.tenants(&verified), ["master"]);
        assert!(issuer.verify(&signed(&first, Some("k1"), &claims)).await.is_some());
        assert_eq!(reads(), 1);

        // Another issuer, another audience, an expired token, no expiry, no key name.
        for wrong in [with("iss", json!("https://evil.example.com")), with("aud", json!("another-client")), with("exp", json!(now - 600)), with("exp", Value::Null)] {
            assert!(issuer.verify(&signed(&first, Some("k1"), &wrong)).await.is_none(), "{wrong}");
        }
        assert!(issuer.verify(&signed(&first, None, &claims)).await.is_none());
        // A shared secret is never a signature, and a key of somebody else is not the key `k1`.
        let mut shared = Header::new(Algorithm::HS256);
        shared.kid = Some("k1".to_owned());
        let secret = jsonwebtoken::encode(&shared, &claims, &EncodingKey::from_secret(b"secret")).unwrap();
        assert!(issuer.verify(&secret).await.is_none());
        let (second, second_public) = signing_key("k2");
        assert!(issuer.verify(&signed(&second, Some("k1"), &claims)).await.is_none());
        assert!(issuer.verify("not a token").await.is_none());
        assert_eq!(reads(), 1);

        // The provider changes its key. A token that names the new key does not make the server
        // read the keys again during the pause; after it, the new key is found and the old one
        // is gone.
        *provider.keys.lock().unwrap() = json!({"keys": [second_public]}).to_string();
        assert!(issuer.verify(&signed(&second, Some("k2"), &claims)).await.is_none());
        assert_eq!(reads(), 1);
        let patient = Issuer::with_pause(&config(&url), Duration::ZERO).unwrap();
        assert!(patient.verify(&signed(&second, Some("k2"), &claims)).await.is_some());
        assert!(patient.verify(&signed(&first, Some("k1"), &claims)).await.is_none());
        assert_eq!(reads(), 3);

        // A provider that does not answer: the keys it gave before are still used.
        *provider.keys.lock().unwrap() = "not a key set".to_owned();
        assert!(patient.verify(&signed(&first, Some("k1"), &claims)).await.is_none());
        assert!(patient.verify(&signed(&second, Some("k2"), &claims)).await.is_some());
    }

    #[test]
    fn the_keys_are_read_over_https_or_from_this_machine() {
        for good in ["https://login.example.com/keys", "http://127.0.0.1:8080/keys", "http://localhost/keys"] {
            assert!(Issuer::new(&config(good)).is_ok(), "{good}");
        }
        for bad in ["http://login.example.com/keys", "ftp://login.example.com/keys", "login.example.com/keys", ""] {
            assert!(Issuer::new(&config(bad)).is_err(), "{bad}");
        }
        let mut unnamed = config("https://login.example.com/keys");
        unnamed.audience = String::new();
        assert!(Issuer::new(&unnamed).is_err());
    }
}
