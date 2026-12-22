// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The routes of `/alpha/v1` asked over HTTP, as a client asks them: the whole router of the web
//! server on a port of the loopback address, with a real database. The orchestrator is not
//! there, so the few routes that need it answer 500.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use alyvix_format::{Archive, Limits};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rand::rngs::OsRng;
use reqwest::{Method, RequestBuilder, Response, StatusCode, header};
use rsa::RsaPrivateKey;
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::pkcs8::{EncodePublicKey, LineEnding};
use sea_orm::{ActiveModelTrait, ActiveValue, ConnectionTrait};
use serde_json::{Value, json};
use utoipa::OpenApi;
use uuid::Uuid;

use super::AlphaApi;
use crate::alpha::db::testing::TestDatabase;
use crate::api;
use crate::auth::issuer::Issuer;
use crate::auth::issuer::testing::{Provider, serve, signed, signing_key};
use crate::auth::{JwtVerifier, RoleMapping};
use crate::config::Settings;
use crate::db::statement;
use crate::entities::tenants;
use crate::integrations::agent::AgentClient;
use crate::pki::InternalCa;
use crate::platform::Paths;
use crate::state::{AppContext, AppState};
use crate::webserver::orchestrator::OrchestratorClient;

/// The roles and the tenants in the tokens of the key file of this test.
const MAPPING: &str = r#"{
    "role": {"admin": [["$.roles[?(@ == 'admin')]"]], "editor": [["$.roles[?(@ == 'editor')]"]], "viewer": [["$.roles[?(@ == 'viewer')]"]]},
    "tenants": "$.tenants"
}"#;
const ISSUER: &str = "https://login.example.com/realms/alyvix";
const AUDIENCE: &str = "alyvix-studio";

struct Server {
    base: String,
    client: reqwest::Client,
    /// Signs the tokens of the key file.
    signer: EncodingKey,
    database: TestDatabase,
    folder: PathBuf,
    /// The id of the tenant `ours`.
    ours: i32,
}

impl Server {
    /// The web server with the switch on, an identity provider whose keys are at `jwks_url`, and
    /// the tenants `ours` and `others`.
    async fn start(jwks_url: &str) -> Self {
        let database = TestDatabase::with_alpha().await;
        let ours = tenants::ActiveModel { name: ActiveValue::Set("ours".to_owned()), ..Default::default() }.insert(&database.db).await.unwrap().id;
        tenants::ActiveModel { name: ActiveValue::Set("others".to_owned()), ..Default::default() }.insert(&database.db).await.unwrap();
        let folder = std::env::temp_dir().join(format!("alyvix-http-test-{}", Uuid::new_v4().simple()));
        std::fs::create_dir(&folder).unwrap();
        let private = RsaPrivateKey::new(&mut OsRng, 2048).unwrap();
        let key_file = folder.join("public.pem");
        std::fs::write(&key_file, private.to_public_key().to_public_key_pem(LineEnding::LF).unwrap()).unwrap();
        let signer = EncodingKey::from_rsa_pem(private.to_pkcs1_pem(LineEnding::LF).unwrap().as_bytes()).unwrap();

        let settings: Settings = serde_json::from_value(json!({
            "server": {"database": {"username": "alyvix"}},
            "alpha": {"enabled": true, "identity_provider": {
                "issuer": ISSUER, "jwks_url": jwks_url, "audience": AUDIENCE,
                "mapping": {"role": {"editor": [["$.groups[?(@ == 'alyvix-editors')]"]]}, "tenants": "$.alyvix_tenants"}
            }}
        }))
        .unwrap();
        let ca = InternalCa::for_tests();
        let identity_provider = settings.alpha.identity_provider.as_ref().map(|config| Issuer::new(config).unwrap());
        let state = AppState::new(AppContext {
            settings,
            paths: Paths { config_dir: folder.clone(), state_dir: folder.clone(), log_dir: folder.clone(), service_home: folder.clone() },
            db: database.db.clone(),
            jwt: JwtVerifier::load(&key_file),
            role_mapping: Some(Arc::new(RoleMapping::parse(MAPPING).unwrap())),
            // Nothing listens on this port.
            orchestrator: OrchestratorClient::new(ca.certificate_pem(), 1).unwrap(),
            agents: AgentClient::new(ca.issue_client("webserver").unwrap(), Duration::from_secs(1)),
            server_id: Some("server-1".to_owned()),
            identity_provider,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move { axum::serve(listener, api::app(state)).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(60)).build().unwrap();
        Self { base, client, signer, database, folder, ours }
    }

    /// A token of the key file for a user with one role in some tenants.
    fn token(&self, user: &str, role: &str, tenants: &[&str]) -> String {
        let claims = json!({"user": user, "roles": [role], "tenants": tenants, "exp": jsonwebtoken::get_current_timestamp() + 600});
        jsonwebtoken::encode(&Header::new(Algorithm::RS512), &claims, &self.signer).unwrap()
    }

    fn request(&self, method: Method, path: &str, token: Option<&str>) -> RequestBuilder {
        let request = self.client.request(method, format!("{}{path}", self.base));
        match token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    async fn get(&self, path: &str, token: &str) -> (StatusCode, Value) {
        answer(self.request(Method::GET, path, Some(token))).await
    }

    async fn stop(self) {
        std::fs::remove_dir_all(&self.folder).unwrap();
        self.database.drop().await;
    }
}

/// The status of an answer and its JSON body, `null` when it has another body or none.
async fn answer(request: RequestBuilder) -> (StatusCode, Value) {
    let response = request.send().await.unwrap();
    let status = response.status();
    (status, serde_json::from_slice(&response.bytes().await.unwrap()).unwrap_or(Value::Null))
}

/// An error of `/alpha/v1`: its status and its code. The body always has a message and the id of
/// the request.
fn refused((status, body): (StatusCode, Value)) -> (StatusCode, String) {
    assert!(body["message"].as_str().is_some_and(|message| !message.is_empty()) && body["request_id"].as_str().is_some_and(|id| id.len() == 32), "{status} {body}");
    (status, body["code"].as_str().unwrap_or_default().to_owned())
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../alyvix-alpha/alyvix/spec/fixtures/archives").join(name)).unwrap()
}

/// The report of the fixtures as another run, with a small video.
fn report_file(run_id: Uuid) -> Vec<u8> {
    let mut archive = Archive::read(&fixture("portal_login_timeout.report.alyvix"), &Limits::default()).unwrap();
    let mut manifest = archive.report_manifest().unwrap();
    manifest.run_id = run_id;
    archive.set_report_manifest(&manifest).unwrap();
    archive.insert("artifacts/video.webm", (0_u8..100).collect()).unwrap();
    archive.to_bytes().unwrap()
}

/// Every route of a tenant: the method and the path after the name of the tenant.
fn tenant_routes(testcase: &str, revision: &str, run: &str) -> Vec<(Method, String)> {
    let (get, post, put, patch, delete) = (Method::GET, Method::POST, Method::PUT, Method::PATCH, Method::DELETE);
    vec![
        (get.clone(), "/testcases".to_owned()),
        (post.clone(), "/testcases?name=taken_over".to_owned()),
        (get.clone(), format!("/testcases/{testcase}")),
        (patch, format!("/testcases/{testcase}")),
        (delete.clone(), format!("/testcases/{testcase}")),
        (get.clone(), format!("/testcases/{testcase}/revisions")),
        (get.clone(), format!("/testcases/{testcase}/revisions/{revision}")),
        (get.clone(), format!("/testcases/{testcase}/revisions/{revision}/archive")),
        (get.clone(), format!("/testcases/{testcase}/revisions/{revision}/graph")),
        (put.clone(), format!("/testcases/{testcase}/head")),
        (put.clone(), format!("/testcases/{testcase}/lease")),
        (delete.clone(), format!("/testcases/{testcase}/lease?client_id=studio-a")),
        (get.clone(), format!("/testcases/{testcase}/measures?item=main/node/n2")),
        (get.clone(), format!("/testcases/{testcase}/measures/summary")),
        (post.clone(), format!("/testcases/{testcase}/run-now")),
        (get.clone(), "/schedules".to_owned()),
        (post.clone(), "/schedules".to_owned()),
        (get.clone(), "/schedules/1".to_owned()),
        (put.clone(), "/schedules/1".to_owned()),
        (delete.clone(), "/schedules/1".to_owned()),
        (post.clone(), "/schedules/1/run-now".to_owned()),
        (get.clone(), format!("/run-requests/{}", Uuid::nil())),
        (get.clone(), "/locations".to_owned()),
        (get.clone(), "/parameters".to_owned()),
        (put.clone(), "/parameters".to_owned()),
        (get.clone(), "/secrets".to_owned()),
        (put.clone(), "/secrets/password".to_owned()),
        (delete.clone(), "/secrets/password".to_owned()),
        (get.clone(), "/files".to_owned()),
        (put, "/files/data?file_name=data.csv".to_owned()),
        (delete.clone(), "/files/data".to_owned()),
        (get.clone(), "/runs".to_owned()),
        (post.clone(), "/runs".to_owned()),
        (get.clone(), format!("/runs/{run}")),
        (get.clone(), format!("/runs/{run}/report")),
        (get.clone(), format!("/runs/{run}/values")),
        (get.clone(), format!("/runs/{run}/screenshots/4/failure")),
        (get.clone(), format!("/runs/{run}/artifacts/video")),
        (get, "/tokens".to_owned()),
        (post, "/tokens".to_owned()),
        (delete, "/tokens/1".to_owned()),
    ]
}

#[tokio::test]
#[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
async fn the_routes_answer_over_http_only_to_who_may_ask() {
    let (provider_key, provider_public) = signing_key("k1");
    let server = Server::start(&serve(Provider::with(&[&provider_public])).await).await;
    let db = &server.database.db;
    // The report of the fixtures is older than the retention of a new database.
    db.execute_raw(statement("UPDATE settings SET failed_retention_period = 1000000", [])).await.unwrap();
    let (admin, editor, viewer) = (server.token("root", "admin", &[]), server.token("anna", "editor", &["ours"]), server.token("vera", "viewer", &["ours"]));
    let stranger = server.token("eve", "editor", &["others"]);

    // How to sign in is the one thing said without a token.
    let sign_in = answer(server.request(Method::GET, "/alpha/v1/sign-in", None)).await;
    assert_eq!(sign_in, (StatusCode::OK, json!({"identity_provider": {"issuer": ISSUER, "client_id": AUDIENCE}})));

    // Before any route: no token, a token that is not one, an address and a method that are not there.
    assert_eq!(refused(answer(server.request(Method::GET, "/alpha/v1/server", None)).await), (StatusCode::UNAUTHORIZED, "unauthorized".to_owned()));
    assert_eq!(refused(server.get("/alpha/v1/server", "not-a-token").await), (StatusCode::UNAUTHORIZED, "unauthorized".to_owned()));
    assert_eq!(refused(server.get("/alpha/v1/ours/nothing-here", &admin).await), (StatusCode::NOT_FOUND, "not_found".to_owned()));
    // A tenant that does not exist is one that nobody may use, an administrator neither.
    assert_eq!(refused(server.get("/alpha/v1/nowhere/testcases", &admin).await), (StatusCode::FORBIDDEN, "forbidden".to_owned()));
    assert_eq!(refused(answer(server.request(Method::DELETE, "/alpha/v1/ours/runs", Some(&admin))).await), (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed".to_owned()));
    // The runners are declared in runners.json of the server: the API creates and changes none.
    for (method, path) in [(Method::POST, "/alpha/v1/super-admin/runners"), (Method::PUT, "/alpha/v1/super-admin/runners/1")] {
        assert_eq!(refused(answer(server.request(method, path, Some(&admin))).await), (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed".to_owned()));
    }
    assert_eq!(refused(answer(server.request(Method::POST, "/alpha/v1/super-admin/runners/1/enrolment-token", Some(&admin))).await), (StatusCode::NOT_FOUND, "not_found".to_owned()));
    // The other versions keep their own errors.
    let (status, body) = server.get("/v6/nothing-here", &admin).await;
    assert!(status == StatusCode::NOT_FOUND && body.get("request_id").is_none(), "{body}");

    // An editor creates a test case from its file; a viewer reads it and does not change it.
    let created = answer(server.request(Method::POST, "/alpha/v1/ours/testcases?name=portal_login", Some(&editor)).body(fixture("portal_login.alyvix"))).await;
    assert_eq!(created.0, StatusCode::CREATED, "{}", created.1);
    let (testcase, revision) = (created.1["id"].as_str().unwrap().to_owned(), created.1["head"]["id"].as_str().unwrap().to_owned());
    let (status, listed) = server.get("/alpha/v1/ours/testcases", &viewer).await;
    assert_eq!((status, listed["testcases"][0]["name"].as_str()), (StatusCode::OK, Some("portal_login")));
    // Each item of the list is the test case as its own address gives it: with its head and its lease.
    let (_, one) = server.get(&format!("/alpha/v1/ours/testcases/{testcase}"), &viewer).await;
    assert!(one["head"]["id"] == revision.as_str() && one["lease"].is_null(), "{one}");
    assert_eq!(listed["testcases"], json!([one]));
    // A viewer is known: it is not told to sign in again, but that its role does not allow it.
    assert_eq!(refused(answer(server.request(Method::DELETE, &format!("/alpha/v1/ours/testcases/{testcase}"), Some(&viewer))).await), (StatusCode::FORBIDDEN, "forbidden".to_owned()));
    // A request that is not valid says where.
    let (status, body) = server.get("/alpha/v1/ours/testcases?limit=0", &viewer).await;
    assert!(status == StatusCode::UNPROCESSABLE_ENTITY && body["code"] == "invalid_request" && body["details"].is_array(), "{body}");
    assert_eq!(refused(server.get("/alpha/v1/ours/testcases/not-an-id", &viewer).await), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request".to_owned()));

    // An administrator makes the token of a pipeline: it uploads a report and does nothing else.
    let made = answer(server.request(Method::POST, "/alpha/v1/super-admin/tokens", Some(&admin)).json(&json!({"name": "pipeline", "role": "uploader", "tenant_id": server.ours}))).await;
    assert_eq!(made.0, StatusCode::CREATED, "{}", made.1);
    let (pipeline, pipeline_id) = (made.1["token"].as_str().unwrap().to_owned(), made.1["id"].as_i64().unwrap());
    let run = Uuid::new_v4();
    let uploaded = answer(server.request(Method::POST, "/alpha/v1/ours/runs", Some(&pipeline)).body(report_file(run))).await;
    assert_eq!((uploaded.0, uploaded.1["run_id"].as_str()), (StatusCode::CREATED, Some(run.to_string().as_str())), "{}", uploaded.1);
    assert_eq!(answer(server.request(Method::POST, "/alpha/v1/ours/runs", Some(&pipeline)).body(report_file(run))).await.0, StatusCode::OK);
    assert_eq!(refused(answer(server.request(Method::POST, "/alpha/v1/others/runs", Some(&pipeline)).body(report_file(Uuid::new_v4()))).await).0, StatusCode::FORBIDDEN);
    assert_eq!(refused(answer(server.request(Method::POST, "/alpha/v1/ours/runs", Some(&editor)).body("not a report")).await), (StatusCode::UNPROCESSABLE_ENTITY, "report_invalid".to_owned()));

    // Every route of the tenant refuses who has no token (401), an editor of another tenant and
    // the token of the pipeline, which only uploads (403). The list is the one of the OpenAPI
    // document.
    let routes = tenant_routes(&testcase, &revision, &run.to_string());
    let document = serde_json::to_value(AlphaApi::openapi()).unwrap();
    let documented: usize = document["paths"].as_object().unwrap().iter().filter(|(path, _)| path.starts_with("/{tenant_name}/")).map(|(_, methods)| methods.as_object().unwrap().len()).sum();
    assert_eq!(routes.len(), documented);
    for (method, path) in &routes {
        let path = format!("/alpha/v1/ours{path}");
        for (token, expected) in [(None, (StatusCode::UNAUTHORIZED, "unauthorized")), (Some(stranger.as_str()), (StatusCode::FORBIDDEN, "forbidden")), (Some(pipeline.as_str()), (StatusCode::FORBIDDEN, "forbidden"))] {
            if token == Some(pipeline.as_str()) && (method, path.as_str()) == (&Method::POST, "/alpha/v1/ours/runs") {
                continue;
            }
            let refusal = refused(answer(server.request(method.clone(), &path, token)).await);
            assert_eq!(refusal, (expected.0, expected.1.to_owned()), "{method} {path} with {token:?}");
        }
    }
    // A viewer changes nothing.
    for (method, path) in routes.iter().filter(|(method, path)| *method != Method::GET && !path.starts_with("/tokens")) {
        let refusal = refused(answer(server.request(method.clone(), &format!("/alpha/v1/ours{path}"), Some(&viewer))).await);
        assert_eq!(refusal, (StatusCode::FORBIDDEN, "forbidden".to_owned()), "{method} {path} with a viewer");
    }
    // The other versions answer the same callers as before, byte for byte.
    for token in [&stranger, &viewer] {
        let old = server.request(Method::POST, "/v6/ours/testcases", Some(token)).json(&json!({"name": "x", "filename": "x.alyvix"})).send().await.unwrap();
        assert_eq!((old.status(), old.text().await.unwrap()), (StatusCode::UNAUTHORIZED, r#"{"result":"unauthorized"}"#.to_owned()));
    }

    // The run of the pipeline, as a viewer reads it.
    let (status, read) = server.get(&format!("/alpha/v1/ours/runs/{run}"), &viewer).await;
    assert_eq!((status, read["trigger"].as_str(), read["spans"].as_array().map(Vec::len), read["artifacts"][1]["kind"].as_str()), (StatusCode::OK, Some("upload"), Some(7), Some("video")));
    let (status, runs) = server.get("/alpha/v1/ours/runs?exit=failed&from=2026-12-03T09:00:00%2B01:00", &viewer).await;
    assert_eq!((status, runs["runs"].as_array().map(Vec::len)), (StatusCode::OK, Some(1)));
    let (status, trend) = server.get(&format!("/alpha/v1/ours/testcases/{testcase}/measures?item=main/node/n2&from=2026-12-01T00:00:00Z&to=2026-12-31T00:00:00Z"), &viewer).await;
    assert_eq!((status, trend["points"].as_array().map(Vec::len)), (StatusCode::OK, Some(1)), "{trend}");

    // The run as one report file, which the reader of the format takes.
    let report = server.request(Method::GET, &format!("/alpha/v1/ours/runs/{run}/report"), Some(&viewer)).send().await.unwrap();
    let disposition = report.headers()[header::CONTENT_DISPOSITION].to_str().unwrap().to_owned();
    assert_eq!((report.status(), report.headers()[header::CONTENT_TYPE].to_str().unwrap()), (StatusCode::OK, "application/vnd.alyvix.report+zip"));
    assert!(disposition.starts_with("attachment; filename=\"portal_login_20261203_092000_000_UTC+0100") && disposition.ends_with(".report.alyvix\""), "{disposition}");
    let file = Archive::read(&report.bytes().await.unwrap(), &Limits::default()).unwrap();
    assert_eq!(file.report_manifest().unwrap().run_id, run);
    assert_eq!(refused(server.get(&format!("/alpha/v1/ours/runs/{}/report", Uuid::new_v4()), &viewer).await), (StatusCode::NOT_FOUND, "not_found".to_owned()));

    // A screenshot with its tag, and the same again; a role of a screenshot that does not exist.
    let picture_path = format!("/alpha/v1/ours/runs/{run}/screenshots/4/failure");
    let picture: Response = server.request(Method::GET, &picture_path, Some(&viewer)).send().await.unwrap();
    assert_eq!((picture.status(), picture.headers()[header::CONTENT_TYPE].to_str().unwrap()), (StatusCode::OK, "image/webp"));
    let tag = picture.headers()[header::ETAG].to_str().unwrap().to_owned();
    assert!(picture.bytes().await.unwrap().starts_with(b"RIFF"));
    let again = server.request(Method::GET, &picture_path, Some(&viewer)).header(header::IF_NONE_MATCH, &tag).send().await.unwrap();
    assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(refused(server.get(&format!("/alpha/v1/ours/runs/{run}/screenshots/4/nothing"), &viewer).await), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request".to_owned()));

    // An artifact whole, a range of it, a range outside it, and only its headers.
    let video_path = format!("/alpha/v1/ours/runs/{run}/artifacts/video");
    let video = server.request(Method::GET, &video_path, Some(&viewer)).send().await.unwrap();
    assert_eq!((video.status(), video.headers()[header::CONTENT_TYPE].to_str().unwrap(), video.headers()[header::CONTENT_LENGTH].to_str().unwrap()), (StatusCode::OK, "video/webm", "100"));
    assert_eq!(video.bytes().await.unwrap().to_vec(), (0_u8..100).collect::<Vec<u8>>());
    let part = server.request(Method::GET, &video_path, Some(&viewer)).header(header::RANGE, "bytes=10-19").send().await.unwrap();
    assert_eq!((part.status(), part.headers()[header::CONTENT_RANGE].to_str().unwrap()), (StatusCode::PARTIAL_CONTENT, "bytes 10-19/100"));
    assert_eq!(part.bytes().await.unwrap().to_vec(), (10_u8..20).collect::<Vec<u8>>());
    let outside = server.request(Method::GET, &video_path, Some(&viewer)).header(header::RANGE, "bytes=100-");
    assert_eq!(refused(answer(outside).await), (StatusCode::RANGE_NOT_SATISFIABLE, "range_not_satisfiable".to_owned()));
    let head = server.request(Method::HEAD, &video_path, Some(&viewer)).send().await.unwrap();
    assert_eq!((head.status(), head.headers()[header::CONTENT_LENGTH].to_str().unwrap()), (StatusCode::OK, "100"));

    // Only `/alpha/v1` takes a personal access token, and a token does not manage tokens.
    let made = answer(server.request(Method::POST, "/alpha/v1/super-admin/tokens", Some(&admin)).json(&json!({"name": "robot", "role": "admin", "tenant_id": null}))).await;
    let robot = made.1["token"].as_str().unwrap().to_owned();
    assert_eq!(server.get("/alpha/v1/ours/testcases", &robot).await.0, StatusCode::OK);
    assert_eq!(server.get("/api_versions", &viewer).await.0, StatusCode::OK);
    assert_eq!(server.get("/api_versions", &robot).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(refused(server.get("/alpha/v1/super-admin/tokens", &robot).await), (StatusCode::FORBIDDEN, "user_required".to_owned()));
    assert_eq!(refused(server.get("/alpha/v1/super-admin/tokens", &editor).await), (StatusCode::FORBIDDEN, "forbidden".to_owned()));
    // A user makes and sees the own tokens; a revoked token is refused at once.
    let own = answer(server.request(Method::POST, "/alpha/v1/ours/tokens", Some(&viewer)).json(&json!({"name": "my laptop", "role": "viewer"}))).await;
    assert_eq!((own.0, own.1["created_by"].as_str()), (StatusCode::CREATED, Some("vera")));
    assert_eq!(refused(answer(server.request(Method::POST, "/alpha/v1/ours/tokens", Some(&viewer)).json(&json!({"name": "too much", "role": "editor"}))).await).1, "role_not_allowed");
    assert_eq!(server.get("/alpha/v1/ours/tokens", &editor).await.1["tokens"].as_array().map(Vec::len), Some(0));
    assert_eq!(answer(server.request(Method::DELETE, &format!("/alpha/v1/super-admin/tokens/{pipeline_id}"), Some(&admin))).await.0, StatusCode::NO_CONTENT);
    assert_eq!(refused(answer(server.request(Method::POST, "/alpha/v1/ours/runs", Some(&pipeline)).body(report_file(Uuid::new_v4()))).await).0, StatusCode::UNAUTHORIZED);

    // A token of the identity provider, read with the mapping of the provider; not for the
    // other versions, and not with another audience.
    let claims = |audience: &str| json!({"iss": ISSUER, "aud": audience, "exp": jsonwebtoken::get_current_timestamp() + 600, "preferred_username": "paolo", "groups": ["alyvix-editors"], "alyvix_tenants": ["ours"]});
    let signed_in = signed(&provider_key, Some("k1"), &claims(AUDIENCE));
    assert_eq!(server.get("/alpha/v1/ours/testcases", &signed_in).await.0, StatusCode::OK);
    assert_eq!(refused(server.get("/alpha/v1/others/testcases", &signed_in).await).0, StatusCode::FORBIDDEN);
    assert_eq!(server.get("/api_versions", &signed_in).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(refused(server.get("/alpha/v1/ours/testcases", &signed(&provider_key, Some("k1"), &claims("another-client"))).await).0, StatusCode::UNAUTHORIZED);

    // A route that needs the orchestrator: the error says nothing of the inside of the server.
    let (status, body) = server.get("/alpha/v1/server", &editor).await;
    assert!(status == StatusCode::INTERNAL_SERVER_ERROR && body["code"] == "internal_error" && body.get("details").is_none() && !body["message"].as_str().unwrap().contains("127.0.0.1"), "{body}");
    server.stop().await;
}

/// The test case of the fixtures as another test case, with a `requirements.txt`.
fn requiring(requirements: &str) -> Vec<u8> {
    let mut archive = Archive::read(&fixture("portal_login.alyvix"), &Limits::default()).unwrap();
    archive.insert("requirements.txt", requirements.as_bytes().to_vec()).unwrap();
    archive.seal().unwrap();
    let mut manifest = archive.testcase_manifest().unwrap();
    manifest.testcase_id = Uuid::new_v4();
    archive.set_testcase_manifest(&manifest).unwrap();
    archive.to_bytes().unwrap()
}

#[tokio::test]
#[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
async fn parameters_secrets_files_and_packages_answer_over_http_and_no_secret_comes_back() {
    let (_, provider_public) = signing_key("k1");
    let server = Server::start(&serve(Provider::with(&[&provider_public])).await).await;
    let (admin, editor, viewer) = (server.token("root", "admin", &[]), server.token("anna", "editor", &["ours"]), server.token("vera", "viewer", &["ours"]));

    // An editor writes the parameters of the tenant and a viewer reads them; a viewer cannot write them.
    assert_eq!(server.get("/alpha/v1/ours/parameters", &viewer).await, (StatusCode::OK, json!({"parameters": {}})));
    let put = |token: &str, body: Value| server.request(Method::PUT, "/alpha/v1/ours/parameters", Some(token)).json(&body);
    assert_eq!(answer(put(&editor, json!({"parameters": {"city": "Rome", "retries": 3}}))).await.0, StatusCode::NO_CONTENT);
    assert_eq!(server.get("/alpha/v1/ours/parameters", &viewer).await, (StatusCode::OK, json!({"parameters": {"city": "Rome", "retries": 3}})));
    assert_eq!(refused(answer(put(&viewer, json!({"parameters": {}}))).await).0, StatusCode::FORBIDDEN);
    assert_eq!(refused(answer(put(&editor, json!({"parameters": {"big": "x".repeat(64 * 1024)}}))).await), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request".to_owned()));
    assert_eq!(server.get("/alpha/v1/others/parameters", &admin).await, (StatusCode::OK, json!({"parameters": {}})));

    // A viewer does not even see the names of the secrets. A body that is not valid is refused
    // without being quoted; a valid one needs the orchestrator, which is not there. No answer
    // holds a value.
    assert_eq!(refused(server.get("/alpha/v1/ours/secrets", &viewer).await).0, StatusCode::FORBIDDEN);
    let secret = |body: &str| server.request(Method::PUT, "/alpha/v1/ours/secrets/password", Some(&editor)).header(header::CONTENT_TYPE, "application/json").body(body.to_owned());
    let long = format!(r#"{{"value": "s3cret{}"}}"#, "x".repeat(8192));
    for body in [r#"{"value": "s3cret", "other": 1}"#, r#"{"value": ""}"#, "s3cret", long.as_str()] {
        let (status, error) = answer(secret(body)).await;
        assert!(status == StatusCode::UNPROCESSABLE_ENTITY && error["code"] == "invalid_request" && error.get("details").is_none() && !error.to_string().contains("s3cret"), "{error}");
    }
    let (status, error) = answer(secret(r#"{"value": "s3cret"}"#)).await;
    assert!(status == StatusCode::INTERNAL_SERVER_ERROR && !error.to_string().contains("s3cret"), "{error}");
    assert_eq!(refused(server.get("/alpha/v1/ours/secrets", &editor).await).0, StatusCode::INTERNAL_SERVER_ERROR);

    // An editor stores the files of the tenant. The list says their size and hash; no answer
    // holds their content, and a viewer does not even see the list.
    let file = |name: &str, query: &str, body: Vec<u8>| server.request(Method::PUT, &format!("/alpha/v1/ours/files/{name}{query}"), Some(&editor)).body(body);
    assert_eq!(answer(file("customers", "?file_name=customers.csv", b"id;name".to_vec())).await.0, StatusCode::NO_CONTENT);
    let (status, listed) = server.get("/alpha/v1/ours/files", &editor).await;
    let stored = &listed["files"][0];
    assert_eq!((status, stored["name"].as_str(), stored["file_name"].as_str(), stored["size_bytes"].as_i64()), (StatusCode::OK, Some("customers"), Some("customers.csv"), Some(7)));
    assert!(stored["sha256"].as_str().is_some_and(|sha256| sha256.len() == 64) && !listed.to_string().contains("id;name"), "{listed}");
    assert_eq!(refused(server.get("/alpha/v1/ours/files", &viewer).await).0, StatusCode::FORBIDDEN);
    assert_eq!(server.get("/alpha/v1/others/files", &admin).await, (StatusCode::OK, json!({"files": []})));
    // A file over 10 MiB, a file name that is a path, an empty file and no file name are refused.
    let largest = 10 * 1024 * 1024;
    assert_eq!(refused(answer(file("big", "?file_name=big.bin", vec![0; largest + 1])).await), (StatusCode::PAYLOAD_TOO_LARGE, "too_large".to_owned()));
    assert_eq!(answer(file("big", "?file_name=big.bin", vec![0; largest])).await.0, StatusCode::NO_CONTENT);
    for (query, body) in [("?file_name=..%2Fx.csv", b"1".to_vec()), ("?file_name=CON.txt", b"1".to_vec()), ("?file_name=x.csv", Vec::new()), ("", b"1".to_vec())] {
        assert_eq!(refused(answer(file("other", query, body)).await), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request".to_owned()), "{query}");
    }
    let delete = || server.request(Method::DELETE, "/alpha/v1/ours/files/customers", Some(&editor));
    assert_eq!(answer(delete()).await.0, StatusCode::NO_CONTENT);
    assert_eq!(refused(answer(delete()).await), (StatusCode::NOT_FOUND, "not_found".to_owned()));

    // Only an administrator sets the allow list of a tenant, which then decides what a test case may ask for.
    let packages = format!("/alpha/v1/super-admin/tenants/{}/packages", server.ours);
    let list = json!({"packages": [{"name": "NumPy", "version": "2.0.0", "hashes": ["ab".repeat(32)]}]});
    assert_eq!(refused(answer(server.request(Method::PUT, &packages, Some(&editor)).json(&list)).await).0, StatusCode::FORBIDDEN);
    let (status, stored) = answer(server.request(Method::PUT, &packages, Some(&admin)).json(&list)).await;
    assert_eq!((status, stored["packages"][0]["name"].as_str()), (StatusCode::OK, Some("numpy")));
    assert_eq!(server.get(&packages, &admin).await.1, stored);
    assert_eq!(refused(server.get("/alpha/v1/super-admin/tenants/2147483647/packages", &admin).await), (StatusCode::NOT_FOUND, "not_found".to_owned()));
    let twice = json!({"packages": [{"name": "a.b", "version": "1", "hashes": ["ab".repeat(32)]}, {"name": "A_B", "version": "2", "hashes": ["ab".repeat(32)]}]});
    assert_eq!(refused(answer(server.request(Method::PUT, &packages, Some(&admin)).json(&twice)).await), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request".to_owned()));

    // The same list as a requirements file with hashes, both ways; a line that cannot be used is
    // named with why.
    let text = |body: &str| server.request(Method::PUT, &packages, Some(&admin)).header(header::CONTENT_TYPE, "text/plain").body(body.to_owned());
    let compiled = format!("NumPy==2.0.0 \\\n    --hash=sha256:{} \\\n    --hash=sha256:{}\n    # via -r requirements.in\n", "ab".repeat(32), "0c".repeat(32));
    let sent = text(&compiled).header(header::ACCEPT, "text/plain").send().await.unwrap();
    assert_eq!((sent.status(), sent.headers()[header::CONTENT_TYPE].to_str().unwrap()), (StatusCode::OK, "text/plain; charset=utf-8"));
    let written = format!("numpy==2.0.0 \\\n    --hash=sha256:{} \\\n    --hash=sha256:{}\n", "0c".repeat(32), "ab".repeat(32));
    assert_eq!(sent.text().await.unwrap(), written);
    let read = server.request(Method::GET, &packages, Some(&admin)).header(header::ACCEPT, "text/plain").send().await.unwrap();
    assert_eq!(read.text().await.unwrap(), written);
    assert_eq!(server.get(&packages, &admin).await.1["packages"][0]["hashes"], json!(["0c".repeat(32), "ab".repeat(32)]));
    let (status, error) = answer(text("numpy==2.0.0 --hash=sha256:00\n--index-url https://example.com/simple\n")).await;
    assert_eq!(refused((status, error.clone())), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request".to_owned()));
    assert_eq!((error["details"][0]["line"].as_u64(), error["details"][1]["line"].as_u64()), (Some(1), Some(2)), "{error}");
    assert_eq!(server.get(&packages, &admin).await.1["packages"][0]["hashes"].as_array().map(Vec::len), Some(2));

    let create = |name: &str, requirements: &str| server.request(Method::POST, &format!("/alpha/v1/ours/testcases?name={name}"), Some(&editor)).body(requiring(requirements));
    let (status, error) = answer(create("newer", "numpy==2.1.0\n")).await;
    assert_eq!((refused((status, error.clone())), error["details"].clone()), ((StatusCode::UNPROCESSABLE_ENTITY, "package_not_allowed".to_owned()), json!([{"package": "numpy==2.1.0"}])));
    let (status, error) = answer(create("loose", "\nnumpy>=2\n")).await;
    assert_eq!((refused((status, error.clone())), error["details"].clone()), ((StatusCode::UNPROCESSABLE_ENTITY, "requirements_invalid".to_owned()), json!([{"line": 2}])));
    assert_eq!(answer(create("allowed", "numpy==2.0.0\n")).await.0, StatusCode::CREATED);
    server.stop().await;
}

#[tokio::test]
#[ignore = "needs ALYVIX_TEST_DATABASE_URL"]
async fn only_an_administrator_sets_the_storage_quota_and_a_tenant_without_room_stores_nothing() {
    let (_, provider_public) = signing_key("k1");
    let server = Server::start(&serve(Provider::with(&[&provider_public])).await).await;
    let db = &server.database.db;
    // The report of the fixtures is older than the retention of a new database.
    db.execute_raw(statement("UPDATE settings SET failed_retention_period = 1000000", [])).await.unwrap();
    let (admin, editor) = (server.token("root", "admin", &[]), server.token("anna", "editor", &["ours"]));
    let storage = format!("/alpha/v1/super-admin/tenants/{}/storage", server.ours);
    let set = |token: &str, body: Value| answer(server.request(Method::PUT, &storage, Some(token)).json(&body));

    // Only an administrator reads and sets the quota of a tenant.
    assert_eq!(refused(server.get(&storage, &editor).await), (StatusCode::FORBIDDEN, "forbidden".to_owned()));
    assert_eq!(refused(set(&editor, json!({"quota_mb": 1})).await), (StatusCode::FORBIDDEN, "forbidden".to_owned()));
    assert_eq!(server.get(&storage, &admin).await, (StatusCode::OK, json!({"quota_mb": null, "effective_quota_mb": 51200, "used_bytes": 0})));
    assert_eq!(refused(server.get("/alpha/v1/super-admin/tenants/2147483647/storage", &admin).await), (StatusCode::NOT_FOUND, "not_found".to_owned()));
    for wrong in [json!({"quota_mb": -1}), json!({"quota_mb": 1_073_741_825_i64}), json!({"quota_mb": "1"}), json!({"limit": 1})] {
        assert_eq!(refused(set(&admin, wrong).await), (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request".to_owned()));
    }

    // The file of a new test case is counted.
    let created = answer(server.request(Method::POST, "/alpha/v1/ours/testcases?name=portal_login", Some(&editor)).body(fixture("portal_login.alyvix"))).await;
    assert_eq!(created.0, StatusCode::CREATED, "{}", created.1);
    let used = server.get(&storage, &admin).await.1["used_bytes"].as_i64().unwrap();
    assert!(used > 0 && Some(used) == created.1["head"]["size_bytes"].as_i64(), "{used}");
    assert_eq!(set(&admin, json!({"quota_mb": 1})).await, (StatusCode::OK, json!({"quota_mb": 1, "effective_quota_mb": 1, "used_bytes": used})));

    // The tenant uses 2 MiB of its 1 MiB: a new test case, a revision, a file and a run are refused.
    db.execute_raw(statement("UPDATE tenants SET storage_used_bytes = 2097152 WHERE id = $1", [server.ours.into()])).await.unwrap();
    let (testcase, head) = (created.1["id"].as_str().unwrap(), created.1["head"]["content_sha256"].as_str().unwrap());
    let writes = [
        server.request(Method::POST, "/alpha/v1/ours/testcases?name=copy", Some(&editor)).body(fixture("portal_login.alyvix")),
        server.request(Method::PUT, &format!("/alpha/v1/ours/testcases/{testcase}/head"), Some(&editor)).header(header::IF_MATCH, head).body(fixture("portal_login.alyvix")),
        server.request(Method::PUT, "/alpha/v1/ours/files/data?file_name=data.csv", Some(&editor)).body("x"),
        server.request(Method::POST, "/alpha/v1/ours/runs", Some(&editor)).body(report_file(Uuid::new_v4())),
    ];
    for write in writes {
        let (status, error) = answer(write).await;
        assert_eq!(refused((status, error.clone())), (StatusCode::UNPROCESSABLE_ENTITY, "storage_full".to_owned()));
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("(2 of 1 MiB)") && message.contains("an administrator of the server can raise the storage quota"), "{message}");
    }

    // Without a limit the run is stored; with the default of the server again, the tenant has room.
    assert_eq!(set(&admin, json!({"quota_mb": 0})).await.1["effective_quota_mb"], 0);
    assert_eq!(answer(server.request(Method::POST, "/alpha/v1/ours/runs", Some(&editor)).body(report_file(Uuid::new_v4()))).await.0, StatusCode::CREATED);
    let (status, back) = set(&admin, json!({"quota_mb": null})).await;
    assert_eq!((status, &back["quota_mb"], &back["effective_quota_mb"]), (StatusCode::OK, &Value::Null, &json!(51200)));
    assert!(back["used_bytes"].as_i64().unwrap() > 2_097_152, "{back}");
    server.stop().await;
}
