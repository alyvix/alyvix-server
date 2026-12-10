// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Internal PKI, created and used only by the orchestrator.
//!
//! - The internal CA: EC P-256, 10 years. Its key is in the secrets store, its certificate in
//!   `certs/internal/ca.crt`, readable by every local user (the agents need it).
//! - Leaf certificates, valid 1 year but created again at every start and never written to disk:
//!   the orchestrator's server certificate (127.0.0.1, localhost), its client certificate for the
//!   calls to the agents, and the web server's client certificate (handed over at registration).
//!
//! The issuer is rebuilt from the CA key and fixed parameters, so no certificate parser is
//! needed: the same name and key give the same issuer as the stored certificate.

use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, SignatureScheme};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};

use crate::platform::{acl, files::write_atomic, identity::hex};
use crate::secrets::{SecretKey, SecretStore, SecretString};

pub const CA_COMMON_NAME: &str = "Alyvix Internal CA";
/// Common name of the orchestrator's client certificate: the agents allow every route to it.
pub const ORCHESTRATOR_NAME: &str = "alyvix-orchestrator";
/// Common name of the web server's client certificate: the agents allow it stop, break and
/// screenshot only.
pub const WEB_SERVER_NAME: &str = "alyvix-web-server";

/// Common name of the client certificate of a runner, before the id of the runner. The name is
/// for people who read a certificate: a runner is known by the fingerprint of its certificate.
pub const RUNNER_NAME_PREFIX: &str = "alyvix-runner-";

const CA_YEARS: i64 = 10;
const LEAF_DAYS: i64 = 365;
/// Life of the certificate of a runner, which renews it before the end.
const RUNNER_DAYS: i64 = 30;
/// A CA that expires within this many days is replaced at the next start.
const CA_RENEW_DAYS: i64 = 90;

/// The crypto provider of every TLS configuration of this program, chosen explicitly: several
/// dependencies bring one, and rustls cannot pick by itself.
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// SHA-256 of a DER certificate, lowercase hex: what an agent registers at the handshake.
pub fn certificate_sha256(der: &[u8]) -> String {
    hex(&Sha256::digest(der))
}

/// A certificate and its private key, in memory only.
#[derive(Clone)]
pub struct Leaf {
    pub certificate_pem: String,
    pub key_pem: SecretString,
}

impl Leaf {
    fn certificate_der(&self) -> Result<CertificateDer<'static>> {
        CertificateDer::from_pem_slice(self.certificate_pem.as_bytes()).map_err(|err| anyhow!("invalid certificate: {err}"))
    }

    fn key_der(&self) -> Result<PrivateKeyDer<'static>> {
        PrivateKeyDer::from_pem_slice(self.key_pem.expose().as_bytes()).map_err(|err| anyhow!("invalid private key: {err}"))
    }
}

fn ca_params(now: OffsetDateTime) -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, CA_COMMON_NAME);
    params.distinguished_name = name;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    params.not_before = now - Duration::minutes(5);
    params.not_after = now + Duration::days(365 * CA_YEARS);
    params
}

pub struct InternalCa {
    issuer: Issuer<'static, KeyPair>,
    certificate_pem: String,
}

impl InternalCa {
    /// Load the CA, or create it when the key or the certificate is missing, damaged, or about to
    /// expire. Agents read the certificate at their start, so they follow a new CA after their
    /// desktop is restarted.
    pub fn load_or_create(store: &SecretStore, certificate_file: &Path) -> Result<Self> {
        match Self::load(store, certificate_file) {
            Ok(Some(ca)) => return Ok(ca),
            Ok(None) => {}
            Err(err) => tracing::error!("The internal CA cannot be used, a new one is created: {err:#}"),
        }
        let (ca, key_pem) = Self::generate()?;
        store.put(SecretKey::InternalCaKey, key_pem.expose())?;
        if let Some(dir) = certificate_file.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        write_atomic(certificate_file, ca.certificate_pem.as_bytes())?;
        acl::readable_by_everyone(certificate_file, crate::platform::identity::web_server_account().ok().as_ref())?;
        tracing::info!("Created the internal certificate authority");
        Ok(ca)
    }

    /// An authority that exists in memory only.
    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self::generate().expect("a certificate authority can be made").0
    }

    /// A new CA and its private key (PEM).
    fn generate() -> Result<(Self, SecretString)> {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let key_pem = SecretString::new(key.serialize_pem());
        let params = ca_params(OffsetDateTime::now_utc());
        let certificate = params.self_signed(&key)?;
        Ok((Self { issuer: Issuer::new(params, key), certificate_pem: certificate.pem() }, key_pem))
    }

    fn load(store: &SecretStore, certificate_file: &Path) -> Result<Option<Self>> {
        let Some(key_pem) = store.get(SecretKey::InternalCaKey)? else {
            return Ok(None);
        };
        let Ok(certificate_pem) = std::fs::read_to_string(certificate_file) else {
            return Ok(None);
        };
        let key = KeyPair::from_pem(key_pem.expose())?;
        let ca = Self { issuer: Issuer::new(ca_params(OffsetDateTime::now_utc()), key), certificate_pem };
        // One check covers both cases: a leaf issued now must verify against ca.crt also in
        // CA_RENEW_DAYS, which fails when ca.crt belongs to another key or expires before then.
        if let Err(err) = ca.verify_leaf_at(OffsetDateTime::now_utc() + Duration::days(CA_RENEW_DAYS)) {
            tracing::info!("The internal CA is replaced: {err:#}");
            return Ok(None);
        }
        Ok(Some(ca))
    }

    fn verify_leaf_at(&self, at: OffsetDateTime) -> Result<()> {
        let leaf = self.issue_server()?;
        let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(self.roots()?), provider())
            .build()
            .map_err(|err| anyhow!("{err}"))?;
        let seconds = u64::try_from(at.unix_timestamp()).unwrap_or(0);
        verifier
            .verify_server_cert(
                &leaf.certificate_der()?,
                &[],
                &ServerName::IpAddress(Ipv4Addr::LOCALHOST.into()),
                &[],
                UnixTime::since_unix_epoch(std::time::Duration::from_secs(seconds)),
            )
            .map_err(|err| anyhow!("{err}"))?;
        Ok(())
    }

    fn roots(&self) -> Result<RootCertStore> {
        ca_roots(&self.certificate_pem)
    }

    fn issue(&self, common_name: &str, server: bool) -> Result<Leaf> {
        let now = OffsetDateTime::now_utc();
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let mut params = CertificateParams::default();
        let mut name = DistinguishedName::new();
        name.push(DnType::CommonName, common_name);
        params.distinguished_name = name;
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.use_authority_key_identifier_extension = true;
        params.not_before = now - Duration::minutes(5);
        params.not_after = now + Duration::days(LEAF_DAYS);
        if server {
            params.subject_alt_names = vec![
                SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                SanType::DnsName("localhost".try_into()?),
                // The name that a runner checks, whatever address it dials.
                SanType::DnsName(ORCHESTRATOR_NAME.try_into()?),
            ];
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        } else {
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        }
        let certificate = params.signed_by(&key, &self.issuer)?;
        Ok(Leaf { certificate_pem: certificate.pem(), key_pem: SecretString::new(key.serialize_pem()) })
    }

    /// The orchestrator's HTTPS certificate for 127.0.0.1 and localhost.
    pub fn issue_server(&self) -> Result<Leaf> {
        self.issue(ORCHESTRATOR_NAME, true)
    }

    /// A client certificate whose common name says the role.
    pub fn issue_client(&self, common_name: &str) -> Result<Leaf> {
        self.issue(common_name, false)
    }

    /// The certificate of the authority, which a runner is given as a file to know the
    /// orchestrator.
    #[cfg(test)]
    pub fn certificate_pem(&self) -> &str {
        &self.certificate_pem
    }

    /// The client certificate of a runner, for the public key of its request. Only the key is
    /// taken from the request, after the check that the runner holds the private half: the name,
    /// the life time and the allowed use are decided here, whatever the request says.
    pub fn sign_runner(&self, request_pem: &str, runner_id: i64) -> Result<RunnerCertificate> {
        let mut request = CertificateSigningRequestParams::from_pem(request_pem).map_err(|err| anyhow!("invalid certificate request: {err}"))?;
        let now = OffsetDateTime::now_utc();
        let mut params = CertificateParams::default();
        let mut name = DistinguishedName::new();
        name.push(DnType::CommonName, format!("{RUNNER_NAME_PREFIX}{runner_id}"));
        params.distinguished_name = name;
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params.use_authority_key_identifier_extension = true;
        params.not_before = now - Duration::minutes(5);
        params.not_after = now + Duration::days(RUNNER_DAYS);
        request.params = params;
        let certificate = request.signed_by(&self.issuer)?;
        Ok(RunnerCertificate {
            sha256: Sha256::digest(certificate.der()).into(),
            certificate_pem: certificate.pem(),
            not_after: now + Duration::days(RUNNER_DAYS),
        })
    }
}

/// A new key pair of a runner (the private key, which never leaves the runner) and the
/// certificate request for it.
#[cfg_attr(all(not(any(windows, target_os = "linux")), not(test)), expect(dead_code, reason = "only a runner uses it, and the runner is written for Windows and for Linux"))]
pub fn runner_request() -> Result<(SecretString, String)> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
    let request = CertificateParams::default().serialize_request(&key)?;
    Ok((SecretString::new(key.serialize_pem()), request.pem()?))
}

/// The certificate that the orchestrator signed for a runner.
pub struct RunnerCertificate {
    pub certificate_pem: String,
    /// What the registry of the runners keeps: a connection is accepted by this value.
    pub sha256: [u8; 32],
    pub not_after: OffsetDateTime,
}

fn ca_roots(ca_pem: &str) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(ca_pem.as_bytes()).map_err(|err| anyhow!("invalid CA certificate: {err}"))?)
        .map_err(|err| anyhow!("invalid CA certificate: {err}"))?;
    Ok(roots)
}

/// TLS server configuration with one certificate and no client authentication (the orchestrator's
/// internal endpoint identifies its callers through the OS).
pub fn server_config(leaf: &Leaf) -> Result<ServerConfig> {
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![leaf.certificate_der()?], leaf.key_der()?)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// TLS server configuration of the runner endpoint: TLS 1.3 only. A caller may come without a
/// certificate, and then it can only enrol; a certificate that is not of the internal authority
/// fails the handshake.
pub fn runner_endpoint_config(leaf: &Leaf, ca: &InternalCa) -> Result<ServerConfig> {
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(ca.roots()?), provider())
        .allow_unauthenticated()
        .build()
        .map_err(|err| anyhow!("{err}"))?;
    Ok(ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![leaf.certificate_der()?], leaf.key_der()?)?)
}

/// TLS client configuration that trusts the certificates of `ca_bundle_pem` and, when given,
/// presents a client certificate: the NATS channels of a tenant, whose files stay in memory.
pub fn client_config_from_pem(ca_bundle_pem: &str, client: Option<(&str, &str)>) -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(ca_bundle_pem.as_bytes()) {
        roots
            .add(certificate.map_err(|err| anyhow!("invalid CA certificate: {err}"))?)
            .map_err(|err| anyhow!("invalid CA certificate: {err}"))?;
    }
    if roots.is_empty() {
        anyhow::bail!("the CA certificate contains no certificate");
    }
    let builder = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots);
    Ok(match client {
        Some((certificate_pem, key_pem)) => {
            let chain = CertificateDer::pem_slice_iter(certificate_pem.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| anyhow!("invalid client certificate: {err}"))?;
            let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).map_err(|err| anyhow!("invalid client key: {err}"))?;
            builder.with_client_auth_cert(chain, key)?
        }
        None => builder.with_no_client_auth(),
    })
}

/// TLS client configuration that trusts only the internal CA (web server -> orchestrator).
pub fn internal_client_config(ca_pem: &str) -> Result<ClientConfig> {
    Ok(ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(ca_roots(ca_pem)?)
        .with_no_client_auth())
}

/// TLS client configuration for calls to one agent: it presents `identity` (the role) and accepts
/// only the certificate registered by that agent at its handshake.
pub fn agent_client_config(identity: &Leaf, pinned_sha256: &str) -> Result<ClientConfig> {
    let verifier = Arc::new(PinnedCertificate { sha256: pinned_sha256.to_ascii_lowercase(), provider: provider() });
    Ok(ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![identity.certificate_der()?], identity.key_der()?)?)
}

/// Accepts exactly one certificate, by SHA-256; the TLS signatures are still checked.
#[derive(Debug)]
struct PinnedCertificate {
    sha256: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertificate {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if certificate_sha256(end_entity.as_ref()) == self.sha256 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("the agent certificate is not the one registered at its handshake".to_owned()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_verify_against_the_ca_and_not_after_it_expires() {
        let (ca, _) = InternalCa::generate().unwrap();
        ca.verify_leaf_at(OffsetDateTime::now_utc()).unwrap();
        assert!(ca.verify_leaf_at(OffsetDateTime::now_utc() + Duration::days(365 * CA_YEARS + 1)).is_err());
        let (other, _) = InternalCa::generate().unwrap();
        let mixed = InternalCa { issuer: other.issuer, certificate_pem: ca.certificate_pem.clone() };
        assert!(mixed.verify_leaf_at(OffsetDateTime::now_utc()).is_err());
    }

    #[test]
    fn client_certificates_carry_the_role_and_verify() {
        let (ca, _) = InternalCa::generate().unwrap();
        let client = ca.issue_client(WEB_SERVER_NAME).unwrap();
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(ca.roots().unwrap()), provider())
            .build()
            .unwrap();
        verifier.verify_client_cert(&client.certificate_der().unwrap(), &[], UnixTime::now()).unwrap();
        server_config(&ca.issue_server().unwrap()).unwrap();
        internal_client_config(&ca.certificate_pem).unwrap();
    }

    #[test]
    fn a_runner_gets_a_client_certificate_for_its_key_and_nothing_else_of_its_request() {
        let (ca, _) = InternalCa::generate().unwrap();
        // A request that asks to be an authority with another name.
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut asked = CertificateParams::default();
        asked.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        asked.distinguished_name.push(DnType::CommonName, ORCHESTRATOR_NAME);
        let request_pem = asked.serialize_request(&key).unwrap().pem().unwrap();

        let signed = ca.sign_runner(&request_pem, 7).unwrap();
        let der = CertificateDer::from_pem_slice(signed.certificate_pem.as_bytes()).unwrap();
        assert_eq!(signed.sha256.as_slice(), Sha256::digest(&der).as_slice());
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(ca.roots().unwrap()), provider())
            .build()
            .unwrap();
        verifier.verify_client_cert(&der, &[], UnixTime::now()).unwrap();
        // It is not a server certificate, so a runner cannot stand in for the orchestrator.
        let name = ServerName::try_from(ORCHESTRATOR_NAME).unwrap();
        let servers = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(ca.roots().unwrap()), provider()).build().unwrap();
        assert!(servers.verify_server_cert(&der, &[], &name, &[], UnixTime::now()).is_err());
        // The certificate of the endpoint is one, under the name that runners check.
        let endpoint = ca.issue_server().unwrap();
        servers.verify_server_cert(&endpoint.certificate_der().unwrap(), &[], &name, &[], UnixTime::now()).unwrap();
        runner_endpoint_config(&endpoint, &ca).unwrap();

        // The key of the runner works with the certificate it got.
        let (runner_key, own_request) = runner_request().unwrap();
        let own = ca.sign_runner(&own_request, 8).unwrap();
        client_config_from_pem(ca.certificate_pem(), Some((&own.certificate_pem, runner_key.expose()))).unwrap();
        assert!(client_config_from_pem(ca.certificate_pem(), Some((&signed.certificate_pem, runner_key.expose()))).is_err());

        // A request that was changed after it was signed is refused.
        assert!(ca.sign_runner(&request_pem.replacen("MI", "MJ", 1), 7).is_err());
        assert!(ca.sign_runner("not a request", 7).is_err());
    }

    #[test]
    fn the_pin_accepts_only_the_registered_certificate() {
        let (ca, _) = InternalCa::generate().unwrap();
        let agent = ca.issue_server().unwrap();
        let other = ca.issue_server().unwrap();
        let der = agent.certificate_der().unwrap();
        let verifier = PinnedCertificate { sha256: certificate_sha256(der.as_ref()), provider: provider() };
        let name = ServerName::IpAddress(Ipv4Addr::LOCALHOST.into());
        assert!(verifier.verify_server_cert(&der, &[], &name, &[], UnixTime::now()).is_ok());
        assert!(verifier.verify_server_cert(&other.certificate_der().unwrap(), &[], &name, &[], UnixTime::now()).is_err());
        agent_client_config(&ca.issue_client(ORCHESTRATOR_NAME).unwrap(), &verifier.sha256).unwrap();
    }
}
