// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! JWT verification, role mapping and the authorization policies of the public API.

pub mod issuer;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use axum::http::StatusCode;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::{Value, json};
use serde_json_path::JsonPath;

use crate::error::{AppError, AppResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Admin,
    Editor,
    Viewer,
    /// May only upload the runs of the new test cases that were made outside the server.
    Uploader,
}

impl Role {
    fn key(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Editor => "editor",
            Self::Viewer => "viewer",
            Self::Uploader => "uploader",
        }
    }
}

/// The rules of `mapping.json`, and of the mapping of a second issuer in `config.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct MappingRules {
    role: BTreeMap<String, Vec<Vec<String>>>,
    tenants: String,
}

/// Roles and tenants extracted from the JWT claims through the JSONPath rules of `mapping.json`.
///
/// A role is granted when every expression of at least one of its AND-groups matches the claims.
#[derive(Debug)]
pub struct RoleMapping {
    roles: BTreeMap<String, Vec<Vec<JsonPath>>>,
    tenants: JsonPath,
}

impl RoleMapping {
    pub fn parse(content: &str) -> Result<Self> {
        Self::from_rules(&serde_json::from_str(content).context("invalid mapping")?)
    }

    pub fn from_rules(rules: &MappingRules) -> Result<Self> {
        let parse = |expression: &str| {
            JsonPath::parse(expression)
                .map_err(|err| anyhow!("invalid JSONPath {expression:?}: {err}"))
        };
        let mut roles = BTreeMap::new();
        for (role, groups) in &rules.role {
            let groups = groups
                .iter()
                .map(|group| group.iter().map(|expr| parse(expr)).collect::<Result<Vec<_>>>())
                .collect::<Result<Vec<_>>>()?;
            roles.insert(role.clone(), groups);
        }
        Ok(Self {
            roles,
            tenants: parse(&rules.tenants)?,
        })
    }

    /// Load the mapping; a missing or invalid file is logged and disables the role checks.
    pub fn load(path: &Path) -> Option<Self> {
        let loaded = std::fs::read_to_string(path)
            .with_context(|| format!("read {}", path.display()))
            .and_then(|content| Self::parse(&content));
        match loaded {
            Ok(mapping) => Some(mapping),
            Err(err) => {
                tracing::error!(
                    "Unable to load the role mapping from {}: {err:#}",
                    path.display()
                );
                None
            }
        }
    }

    pub fn has_role(&self, role: Role, claims: &Value) -> bool {
        self.roles.get(role.key()).is_some_and(|groups| {
            groups.iter().any(|group| {
                group
                    .iter()
                    .all(|expression| !expression.query(claims).is_empty())
            })
        })
    }

    pub fn tenants(&self, claims: &Value) -> Vec<String> {
        let Some(first) = self.tenants.query(claims).first() else {
            return Vec::new();
        };
        match first {
            Value::Array(items) => items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect(),
            Value::String(name) => vec![name.clone()],
            _ => Vec::new(),
        }
    }
}

pub struct JwtVerifier {
    key: Option<DecodingKey>,
    validation: Validation,
}

impl JwtVerifier {
    pub fn load(path: &Path) -> Self {
        let key = match std::fs::read(path) {
            Ok(pem) => match DecodingKey::from_rsa_pem(&pem) {
                Ok(key) => Some(key),
                Err(err) => {
                    tracing::error!("Invalid JWT public key at {}: {err}", path.display());
                    None
                }
            },
            Err(_) => {
                tracing::error!("JWT public key not found at {}", path.display());
                None
            }
        };
        let mut validation = Validation::new(Algorithm::RS512);
        // `exp` is mandatory: a token without it would never expire.
        validation.required_spec_claims = HashSet::from(["exp".to_owned()]);
        validation.validate_aud = false;
        validation.leeway = 0;
        Self { key, validation }
    }

    /// Return the claims of the bearer token in the `Authorization` header.
    pub fn verify(&self, authorization: Option<&str>) -> AppResult<Value> {
        let Some(authorization) = authorization.filter(|value| !value.is_empty()) else {
            return Err(AppError::api(
                StatusCode::UNAUTHORIZED,
                json!({"message": "a valid token is missing"}),
            ));
        };
        let Some(key) = &self.key else {
            return Err(AppError::api(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"message": "the jwt public key was not found"}),
            ));
        };
        let invalid = || {
            AppError::api(
                StatusCode::UNAUTHORIZED,
                json!({"message": "token is invalid"}),
            )
        };
        let token = authorization.split(' ').nth(1).ok_or_else(invalid)?;
        jsonwebtoken::decode::<Value>(token, key, &self.validation)
            .map(|data| data.claims)
            .map_err(|_| invalid())
    }
}

/// What a personal access token of the new API allows: one role, for one tenant or for all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenGrant {
    pub role: Role,
    /// `None`: every tenant.
    pub tenant: Option<String>,
}

/// The caller of a request, known by its verified token. There is no trusted address and no
/// other way in.
#[derive(Debug, Clone)]
pub enum Principal {
    /// The claims of a signed token, read through the rules of `mapping.json`.
    Claims {
        claims: Value,
        mapping: Option<Arc<RoleMapping>>,
    },
    /// A personal access token, taken only by the routes of the new API.
    Token(TokenGrant),
}

/// The claims that name the user of a signed token: the one of NetEye first, then the ones of an
/// identity provider.
const USER_CLAIMS: [&str; 3] = ["user", "preferred_username", "sub"];

impl Principal {
    pub fn has_role(&self, role: Role) -> AppResult<bool> {
        match self {
            Self::Claims { claims, mapping } => Ok(loaded(mapping)?.has_role(role, claims)),
            // An administrator acts on every tenant, so a token of one tenant is never one.
            Self::Token(grant) => Ok(grant.role == role && (role != Role::Admin || grant.tenant.is_none())),
        }
    }

    pub fn has_tenant(&self, tenant_name: &str) -> AppResult<bool> {
        match self {
            Self::Claims { claims, mapping } => Ok(loaded(mapping)?.tenants(claims).iter().any(|name| name == tenant_name)),
            Self::Token(grant) => Ok(grant.tenant.as_deref().is_none_or(|name| name == tenant_name)),
        }
    }

    /// The name of the user of a signed token. A personal access token has none: it is not a
    /// person who signed in.
    pub fn user(&self) -> Option<&str> {
        match self {
            Self::Claims { claims, .. } => USER_CLAIMS.iter().find_map(|name| claims.get(name)?.as_str()).filter(|user| !user.is_empty()),
            Self::Token(_) => None,
        }
    }
}

fn loaded(mapping: &Option<Arc<RoleMapping>>) -> AppResult<&RoleMapping> {
    mapping.as_deref().ok_or_else(|| AppError::Internal(anyhow!("role mapping not loaded")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TenantAccess {
    Read,
    Write,
    TagsRead,
    SessionUpdate,
    /// Sending the report of a run of the new test cases.
    Upload,
}

/// Fail with [`AppError::NotAllowed`] unless `principal` may perform `access` on `tenant_name`.
///
/// Only an admin may act on a tenant that is not listed in its token.
pub fn authorize_tenant(
    principal: &Principal,
    tenant_name: &str,
    access: TenantAccess,
) -> AppResult<()> {
    let in_tenant = principal.has_tenant(tenant_name)?;
    let admin = principal.has_role(Role::Admin)?;
    if !in_tenant && !admin {
        return Err(AppError::NotAllowed);
    }
    let denied = match access {
        TenantAccess::Read => {
            !admin && !principal.has_role(Role::Editor)? && !principal.has_role(Role::Viewer)?
        }
        TenantAccess::TagsRead => !admin && !principal.has_role(Role::Editor)?,
        TenantAccess::Write => in_tenant && !admin && !principal.has_role(Role::Editor)?,
        // As `Write`: a viewer, an uploader and a caller without a role change no session.
        TenantAccess::SessionUpdate => in_tenant && !admin && !principal.has_role(Role::Editor)?,
        TenantAccess::Upload => !admin && !principal.has_role(Role::Editor)? && !principal.has_role(Role::Uploader)?,
    };
    if denied {
        return Err(AppError::NotAllowed);
    }
    Ok(())
}

pub fn authorize_admin(principal: &Principal) -> AppResult<()> {
    if !principal.has_role(Role::Admin)? {
        return Err(AppError::NotAllowed);
    }
    Ok(())
}

pub fn authorize_any_role(principal: &Principal) -> AppResult<()> {
    for role in [Role::Admin, Role::Editor, Role::Viewer] {
        if principal.has_role(role)? {
            return Ok(());
        }
    }
    Err(AppError::NotAllowed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_must_carry_a_future_exp() {
        use jsonwebtoken::{EncodingKey, Header};
        use rand::rngs::OsRng;
        use rsa::RsaPrivateKey;
        use rsa::pkcs1::EncodeRsaPrivateKey;
        use rsa::pkcs8::{EncodePublicKey, LineEnding};

        let signer = RsaPrivateKey::new(&mut OsRng, 2048).unwrap();
        let public_file = std::env::temp_dir().join(format!("alyvix-jwt-{}.pem", uuid::Uuid::new_v4()));
        std::fs::write(&public_file, signer.to_public_key().to_public_key_pem(LineEnding::LF).unwrap()).unwrap();
        let verifier = JwtVerifier::load(&public_file);
        std::fs::remove_file(&public_file).unwrap();

        let encoding = EncodingKey::from_rsa_pem(signer.to_pkcs1_pem(LineEnding::LF).unwrap().as_bytes()).unwrap();
        let bearer = |claims: Value| {
            let token = jsonwebtoken::encode(&Header::new(Algorithm::RS512), &claims, &encoding).unwrap();
            format!("Bearer {token}")
        };
        let now = jsonwebtoken::get_current_timestamp();

        assert!(verifier.verify(Some(&bearer(json!({"exp": now + 600})))).is_ok());
        assert!(verifier.verify(Some(&bearer(json!({"exp": now - 1})))).is_err());
        assert!(verifier.verify(Some(&bearer(json!({"sub": "no-exp"})))).is_err());
    }

    const MAPPING: &str = r#"{
        "role": {
            "admin": [["$.permissions[?(@ == '*')]"],
                      ["$.permissions[?(@ == 'module/alyvix/*')]", "$.restrictions.neteye_tenants[?(@ == 'master')]"]],
            "editor": [["$.permissions[?(@ == 'module/alyvix/edit')]", "$.restrictions.neteye_tenants[?(@ == 'master')]"]],
            "viewer": [["$.permissions[?(@ == 'module/alyvix')]", "$.restrictions.neteye_tenants[?(@ == 'master')]"]]
        },
        "tenants": "$.restrictions.neteye_tenants"
    }"#;

    /// A refusal of a policy: the caller is known, so it is never told to sign in again.
    fn not_allowed(result: AppResult<()>) -> bool {
        matches!(result, Err(AppError::NotAllowed))
    }

    fn principal(claims: Value) -> Principal {
        Principal::Claims {
            claims,
            mapping: Some(Arc::new(RoleMapping::parse(MAPPING).unwrap())),
        }
    }

    #[test]
    fn roles_are_and_groups_in_or() {
        let mapping = RoleMapping::parse(MAPPING).unwrap();
        let star = json!({"permissions": ["*"]});
        assert!(mapping.has_role(Role::Admin, &star));
        let partial = json!({"permissions": ["module/alyvix/*"], "restrictions": {"neteye_tenants": ["other"]}});
        assert!(!mapping.has_role(Role::Admin, &partial));
        let full = json!({"permissions": ["module/alyvix/*"], "restrictions": {"neteye_tenants": ["master", "t1"]}});
        assert!(mapping.has_role(Role::Admin, &full));
        assert_eq!(mapping.tenants(&full), vec!["master", "t1"]);
        assert!(mapping.tenants(&star).is_empty());
    }

    #[test]
    fn tenant_policies() {
        let viewer = principal(json!({
            "permissions": ["module/alyvix"],
            "restrictions": {"neteye_tenants": ["master"]}
        }));
        assert!(authorize_tenant(&viewer, "master", TenantAccess::Read).is_ok());
        assert!(not_allowed(authorize_tenant(&viewer, "master", TenantAccess::TagsRead)));
        assert!(not_allowed(authorize_tenant(&viewer, "master", TenantAccess::Write)));
        assert!(not_allowed(authorize_tenant(&viewer, "master", TenantAccess::SessionUpdate)));
        assert!(not_allowed(authorize_tenant(&viewer, "other", TenantAccess::Read)));
        assert!(not_allowed(authorize_admin(&viewer)));
        assert!(authorize_any_role(&viewer).is_ok());

        let admin = principal(json!({"permissions": ["*"]}));
        assert!(authorize_tenant(&admin, "any", TenantAccess::Write).is_ok());
        assert!(authorize_admin(&admin).is_ok());
        assert!(not_allowed(authorize_tenant(&viewer, "master", TenantAccess::Upload)));
        assert!(authorize_tenant(&admin, "any", TenantAccess::Upload).is_ok());

        // A session is changed by an editor or an administrator, not by who only has the tenant.
        let no_role = principal(json!({"restrictions": {"neteye_tenants": ["master"]}}));
        assert!(not_allowed(authorize_tenant(&no_role, "master", TenantAccess::SessionUpdate)));
        let editor = principal(json!({
            "permissions": ["module/alyvix/edit"],
            "restrictions": {"neteye_tenants": ["master"]}
        }));
        assert!(authorize_tenant(&editor, "master", TenantAccess::SessionUpdate).is_ok());
        assert!(not_allowed(authorize_tenant(&editor, "other", TenantAccess::SessionUpdate)));
        assert!(authorize_tenant(&admin, "any", TenantAccess::SessionUpdate).is_ok());
        let uploader = Principal::Token(TokenGrant { role: Role::Uploader, tenant: Some("master".to_owned()) });
        assert!(not_allowed(authorize_tenant(&uploader, "master", TenantAccess::SessionUpdate)));
    }

    #[test]
    fn a_personal_access_token_has_one_role_in_its_tenant_only() {
        let token = |role: Role, tenant: Option<&str>| Principal::Token(TokenGrant { role, tenant: tenant.map(str::to_owned) });
        let allowed = |principal: &Principal, tenant: &str| {
            [TenantAccess::Read, TenantAccess::Write, TenantAccess::Upload, TenantAccess::TagsRead].map(|access| authorize_tenant(principal, tenant, access).is_ok())
        };

        // An uploader uploads and does nothing else, also where a role is enough.
        let uploader = token(Role::Uploader, Some("master"));
        assert_eq!(allowed(&uploader, "master"), [false, false, true, false]);
        assert_eq!(allowed(&uploader, "other"), [false; 4]);
        assert!(not_allowed(authorize_any_role(&uploader)) && not_allowed(authorize_admin(&uploader)));

        let viewer = token(Role::Viewer, Some("master"));
        assert_eq!(allowed(&viewer, "master"), [true, false, false, false]);
        assert_eq!(allowed(&viewer, "other"), [false; 4]);
        let editor = token(Role::Editor, Some("master"));
        assert_eq!(allowed(&editor, "master"), [true; 4]);
        assert_eq!(allowed(&editor, "other"), [false; 4]);
        assert!(not_allowed(authorize_admin(&editor)));
        // A token of every tenant.
        assert_eq!(allowed(&token(Role::Viewer, None), "other"), [true, false, false, false]);

        let admin = token(Role::Admin, None);
        assert_eq!(allowed(&admin, "any"), [true; 4]);
        assert!(authorize_admin(&admin).is_ok());
        // An administrator of one tenant does not exist: such a token has no role at all.
        let bound = token(Role::Admin, Some("master"));
        assert!(not_allowed(authorize_admin(&bound)) && not_allowed(authorize_any_role(&bound)));
        assert_eq!(allowed(&bound, "master"), [false; 4]);
        assert_eq!(allowed(&bound, "other"), [false; 4]);
    }

    #[test]
    fn the_user_of_a_signed_token_is_named_by_its_claims() {
        assert_eq!(principal(json!({"user": "anna", "sub": "42"})).user(), Some("anna"));
        assert_eq!(principal(json!({"preferred_username": "bruno", "sub": "42"})).user(), Some("bruno"));
        assert_eq!(principal(json!({"sub": "42"})).user(), Some("42"));
        assert_eq!(principal(json!({"user": "", "permissions": ["*"]})).user(), None);
        assert_eq!(principal(json!({"user": 7})).user(), None);
        assert_eq!(Principal::Token(TokenGrant { role: Role::Admin, tenant: None }).user(), None);
    }
}
