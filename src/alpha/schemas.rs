// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! JSON bodies of `/alpha/v1`.

use std::ops::Range;

use alyvix_format::Sha256Digest;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::capabilities::Capabilities;
use super::entities::enums::{RevisionOrigin, RunExit, TokenRole};
use super::entities::{access_tokens, edit_leases, runners, schedules, tenant_packages, testcases};
use super::ingest::report::TESTCASE_NAME_MAX;
use super::packages;
use super::repositories::files::Listed;
use super::repositories::packages::Allowed;
use super::tenant_secrets::VALUE_MAX_BYTES;
use super::repositories::runs::{MeasurePoint, MeasureSummary, Run, RunArtifact, RunFilter, RunSpan, RunValue};
use super::repositories::testcases::Revision;
use super::runs::pool::Capacity;
use super::scheduler::Status;
use crate::platform::identity::hex;
use crate::secrets::SecretString;

/// The body of every error of `/alpha/v1`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorBody {
    /// Stable: a client may act on it.
    #[schema(example = "name_taken")]
    pub code: String,
    /// For the user: what went wrong and, where it helps, what to do.
    pub message: String,
    /// Where a request is not valid: the `detail` list of the other versions of the API.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Vec<Object>>)]
    pub details: Option<Value>,
    /// The id of the request, also in the header `x-request-id`. Support finds the log of the
    /// request with it.
    pub request_id: String,
}

/// Answer of `GET /alpha/v1/server`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ServerInfo {
    /// Version of Alyvix Server.
    #[schema(example = "2.9.1")]
    pub version: String,
    /// Version of the runtime that runs the test cases on this machine; `null` when none is
    /// installed.
    pub runtime_version: Option<String>,
    pub capabilities: Capabilities,
    pub capacity: Capacity,
    pub scheduler: Status,
}

/// Answer of `GET /alpha/v1/sign-in`: how a client signs its user in. It holds nothing that is
/// not public, so it is the one route that takes no token.
#[derive(Debug, Serialize, ToSchema)]
pub struct SignIn {
    /// The identity provider where users sign in; `null` when the server has none, so only
    /// personal access tokens and the tokens of NetEye are taken.
    pub identity_provider: Option<SignInProvider>,
}

/// An identity provider that speaks OpenID Connect, as a client needs it for the authorisation
/// code flow with PKCE.
#[derive(Debug, Serialize, ToSchema)]
pub struct SignInProvider {
    /// The issuer: its discovery document is at `<issuer>/.well-known/openid-configuration`.
    #[schema(example = "https://login.example.com/realms/alyvix")]
    pub issuer: String,
    /// The client of Alyvix at the provider: the `aud` that the tokens must name.
    #[schema(example = "alyvix-studio")]
    pub client_id: String,
}

/// The longest name or location of a runner.
const LABEL_MAX: usize = 64;
/// The most runs at the same time on one runner.
const SLOTS_MAX: i32 = 64;

/// A name or a location is written in logs, in the start-up report and in the tags of the
/// telemetry, so it is short and has no character that needs escaping.
fn is_label(value: &str) -> bool {
    (1..=LABEL_MAX).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// The name of a runner, checked when the body is read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct RunnerName(String);

impl TryFrom<String> for RunnerName {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if is_label(&value) { Ok(Self(value)) } else { Err("A name has 1 to 64 letters, digits, '.', '_' or '-'.") }
    }
}

impl RunnerName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The location of a runner, checked when the body is read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Location(String);

impl TryFrom<String> for Location {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if is_label(&value) { Ok(Self(value)) } else { Err("A location has 1 to 64 letters, digits, '.', '_' or '-'.") }
    }
}

impl Default for Location {
    fn default() -> Self {
        Self("default".to_owned())
    }
}

impl Location {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The location that a schedule asks for: the label of runners, or `local` for the slots of the
/// server. Checked when the body is read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct PlaceLocation(String);

impl TryFrom<String> for PlaceLocation {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if is_label(&value) { Ok(Self(value)) } else { Err("A location has 1 to 64 letters, digits, '.', '_' or '-'.") }
    }
}

impl PlaceLocation {
    pub fn into_inner(self) -> String {
        self.0
    }
}

/// The slots of a runner, checked when the body is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "i64")]
pub struct Slots(i32);

impl TryFrom<i64> for Slots {
    type Error = &'static str;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        i32::try_from(value).ok().filter(|slots| (1..=SLOTS_MAX).contains(slots)).map(Self).ok_or("A runner has 1 to 64 slots.")
    }
}

impl Slots {
    pub fn get(self) -> i32 {
        self.0
    }
}

/// Body of `POST /alpha/v1/super-admin/runners`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RunnerCreate {
    /// Unique among the runners.
    #[schema(value_type = String, example = "rome-1", pattern = "^[A-Za-z0-9._-]{1,64}$")]
    pub name: RunnerName,
    /// The only tenant that the runner serves. It cannot be changed later.
    pub tenant_id: i32,
    /// The label that a schedule can ask for. Not `local`, which is the label of the slots of the
    /// server.
    #[serde(default)]
    #[schema(value_type = String, default = "default", pattern = "^[A-Za-z0-9._-]{1,64}$")]
    pub location: Location,
    /// Runs at the same time on the runner.
    #[schema(value_type = i32, minimum = 1, maximum = 64)]
    pub slots: Slots,
}

/// Body of `PUT /alpha/v1/super-admin/runners/{runner_id}`: every field is required. The tenant
/// of a runner is not among them: it is set at the creation, for good.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RunnerUpdate {
    #[schema(value_type = String, example = "rome", pattern = "^[A-Za-z0-9._-]{1,64}$")]
    pub location: Location,
    #[schema(value_type = i32, minimum = 1, maximum = 64)]
    pub slots: Slots,
}

/// A runner of the registry. No token and no hash is ever shown.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunnerInfo {
    pub id: i64,
    #[schema(example = "rome-1")]
    pub name: String,
    /// The only tenant that the runner serves.
    pub tenant_id: i32,
    #[schema(example = "default")]
    pub location: String,
    pub slots: i32,
    /// The runner has a certificate.
    pub enrolled: bool,
    pub certificate_expires_at: Option<DateTime<Utc>>,
    /// What the runner said of itself the last time it connected.
    pub executable_version: Option<String>,
    pub runtime_version: Option<String>,
    pub capabilities: Vec<String>,
    /// Whether the browser of the test cases starts with its sandbox on the runner: `false`
    /// when it starts only without it, `null` when it does not start or the runner has no
    /// runtime.
    pub browser_sandbox: Option<bool>,
    pub last_seen_at: Option<DateTime<Utc>>,
    /// `null`: the runner is not revoked.
    pub revoked_at: Option<DateTime<Utc>>,
}

impl From<runners::Model> for RunnerInfo {
    fn from(runner: runners::Model) -> Self {
        Self {
            id: runner.id,
            name: runner.name,
            tenant_id: runner.tenant_id,
            location: runner.location,
            slots: runner.slots,
            enrolled: runner.certificate_sha256.is_some(),
            certificate_expires_at: runner.certificate_expires_at,
            executable_version: runner.executable_version,
            runtime_version: runner.runtime_version,
            capabilities: runner.capabilities,
            browser_sandbox: runner.browser_sandbox,
            last_seen_at: runner.last_seen_at,
            revoked_at: runner.revoked_at,
        }
    }
}

/// One runner of `GET /alpha/v1/super-admin/runners`.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunnerListed {
    #[serde(flatten)]
    pub runner: RunnerInfo,
    /// The connections of the runner that are open now; `null` when the orchestrator could not
    /// be asked.
    pub open_connections: Option<u32>,
}

/// A one-time enrolment token. It has no `Debug`, so that it never reaches a log.
#[derive(Serialize, ToSchema)]
pub struct EnrolmentToken {
    /// Shown once: the server keeps only its hash. The runner reads it from its token file.
    pub token: String,
    pub expires_at: DateTime<Utc>,
}

/// Answer of `POST /alpha/v1/super-admin/runners`.
#[derive(Serialize, ToSchema)]
pub struct RunnerCreated {
    pub runner: RunnerInfo,
    pub enrolment: EnrolmentToken,
}

/// Answer of a change or of the revocation of a runner.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunnerChanged {
    pub runner: RunnerInfo,
    /// The open connections of the runner were closed. A runner that was changed connects again,
    /// with the new values.
    pub connections_closed: bool,
    /// Why the connections could not be closed, and what to do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// The most items of a page.
const PAGE_MAX: u64 = 500;

/// The items of a page, checked when the query is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "u64")]
pub struct PageLimit(u64);

impl TryFrom<u64> for PageLimit {
    type Error = &'static str;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        if (1..=PAGE_MAX).contains(&value) { Ok(Self(value)) } else { Err("A page has 1 to 500 items.") }
    }
}

impl Default for PageLimit {
    fn default() -> Self {
        Self(100)
    }
}

/// The page of a list.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct Paging {
    /// The items of a page.
    #[serde(default)]
    #[param(value_type = u64, minimum = 1, maximum = 500, default = 100)]
    limit: PageLimit,
    /// The items to skip: the `next_offset` of the page before.
    #[serde(default)]
    offset: u32,
}

impl Paging {
    pub fn offset(&self) -> u64 {
        u64::from(self.offset)
    }

    /// The rows to ask for: one more than the page, to know whether another page follows.
    pub fn rows(&self) -> u64 {
        self.limit.0 + 1
    }

    /// The items of the page out of [`Self::rows`] rows, and the offset of the next page.
    pub fn cut<T>(&self, mut rows: Vec<T>) -> (Vec<T>, Option<u64>) {
        let limit = usize::try_from(self.limit.0).unwrap_or(usize::MAX);
        let more = rows.len() > limit;
        rows.truncate(limit);
        (rows, more.then(|| self.offset() + self.limit.0))
    }
}

/// A text of 1 to 100 characters with no control character.
fn is_short_text(value: &str) -> bool {
    (1..=TESTCASE_NAME_MAX).contains(&value.chars().count()) && !value.chars().any(char::is_control)
}

/// The name of a test case: the name of its file without `.alyvix`. Checked when it is read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct TestcaseName(String);

impl TryFrom<String> for TestcaseName {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if is_short_text(&value) && !value.contains(['/', '\\']) { Ok(Self(value)) } else { Err("A name has 1 to 100 characters, and no '/', '\\' or control character.") }
    }
}

impl TestcaseName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A text that a person reads, checked when it is read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct ShortText(String);

impl TryFrom<String> for ShortText {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if is_short_text(&value) { Ok(Self(value)) } else { Err("A text has 1 to 100 characters, and no control character.") }
    }
}

impl ShortText {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Query of `POST /alpha/v1/{tenant_name}/testcases`; the body is the test case file.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct TestcaseCreate {
    /// The name of the file without `.alyvix`. Unique among the test cases of the tenant.
    #[param(value_type = String, example = "portal_login")]
    pub name: TestcaseName,
}

/// Body of `PATCH /alpha/v1/{tenant_name}/testcases/{testcase_id}`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TestcaseRename {
    /// 1 to 100 characters, no `/`, `\` or control character. Unique among the test cases of the
    /// tenant.
    #[schema(value_type = String, example = "portal_login")]
    pub name: TestcaseName,
}

/// A test case without its head and its lease: the answer of a rename.
#[derive(Debug, Serialize, ToSchema)]
pub struct TestcaseListed {
    /// The `testcase_id` of the manifest of its file.
    pub id: Uuid,
    #[schema(example = "portal_login")]
    pub name: String,
    /// `null` until the first revision is stored.
    pub head_revision_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

impl From<testcases::Model> for TestcaseListed {
    fn from(testcase: testcases::Model) -> Self {
        Self { id: testcase.id, name: testcase.name, head_revision_id: testcase.head_revision_id, created_at: testcase.created_at }
    }
}

/// Answer of `GET /alpha/v1/{tenant_name}/testcases`.
#[derive(Debug, Serialize, ToSchema)]
pub struct TestcasePage {
    /// By name, each with its head revision and its lease as `GET .../testcases/{testcase_id}` gives them.
    pub testcases: Vec<TestcaseInfo>,
    /// The `offset` of the next page; `null` on the last page.
    pub next_offset: Option<u64>,
}

/// What a revision is, without its file and its graph.
#[derive(Debug, Serialize, ToSchema)]
pub struct RevisionInfo {
    pub id: Uuid,
    pub testcase_id: Uuid,
    /// The head that this revision was saved on top of.
    pub parent_revision_id: Option<Uuid>,
    /// SHA-256 of what a run executes, 64 hexadecimal digits.
    pub logic_sha256: String,
    /// SHA-256 of the whole test case: the value of `If-Match` when a new head is saved on top of
    /// this revision.
    pub content_sha256: String,
    pub required_capabilities: Vec<String>,
    /// Size of the test case file.
    pub size_bytes: i64,
    pub origin: RevisionOrigin,
    pub created_by: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl From<Revision> for RevisionInfo {
    fn from(revision: Revision) -> Self {
        Self {
            id: revision.id,
            testcase_id: revision.testcase_id,
            parent_revision_id: revision.parent_revision_id,
            logic_sha256: hex(&revision.logic_sha256),
            content_sha256: hex(&revision.content_sha256),
            required_capabilities: revision.required_capabilities,
            size_bytes: revision.size_bytes,
            origin: revision.origin,
            created_by: revision.created_by,
            created_at: revision.created_at,
        }
    }
}

/// Answer of `GET /alpha/v1/{tenant_name}/testcases/{testcase_id}/revisions`.
#[derive(Debug, Serialize, ToSchema)]
pub struct RevisionPage {
    /// The newest first.
    pub revisions: Vec<RevisionInfo>,
    /// The `offset` of the next page; `null` on the last page.
    pub next_offset: Option<u64>,
}

/// Who is editing a test case. A lease is advice: the revision check of a save is the guarantee.
#[derive(Debug, Serialize, ToSchema)]
pub struct LeaseInfo {
    #[schema(example = "Ada Lovelace")]
    pub holder: String,
    /// The editor that holds the lease.
    pub client_id: String,
    /// The lease ends then, unless it is taken again before.
    pub expires_at: DateTime<Utc>,
}

impl From<edit_leases::Model> for LeaseInfo {
    fn from(lease: edit_leases::Model) -> Self {
        Self { holder: lease.holder, client_id: lease.client_id, expires_at: lease.expires_at }
    }
}

/// Answer of `GET /alpha/v1/{tenant_name}/testcases/{testcase_id}` and of a creation, and an item
/// of the list of the test cases.
#[derive(Debug, Serialize, ToSchema)]
pub struct TestcaseInfo {
    #[serde(flatten)]
    pub testcase: TestcaseListed,
    /// The revision that runs, `null` until the first one is stored.
    pub head: Option<RevisionInfo>,
    /// `null` when nobody is editing the test case.
    pub lease: Option<LeaseInfo>,
}

/// Body of `PUT /alpha/v1/{tenant_name}/testcases/{testcase_id}/lease`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LeaseTake {
    /// The name that other users see: "being edited by ...".
    #[schema(value_type = String, example = "Ada Lovelace")]
    pub holder: ShortText,
    /// The editor that asks, the same at every renewal.
    #[schema(value_type = String, example = "studio-8f2c")]
    pub client_id: ShortText,
}

/// Query of `DELETE /alpha/v1/{tenant_name}/testcases/{testcase_id}/lease`.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct LeaseRelease {
    /// The editor that took the lease. A lease of another editor stays.
    #[param(value_type = String)]
    pub client_id: ShortText,
}

/// The minutes between two runs of a schedule, checked when the body is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "i64")]
pub struct IntervalMinutes(i32);

impl TryFrom<i64> for IntervalMinutes {
    type Error = &'static str;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        i32::try_from(value).ok().filter(|minutes| *minutes >= 1).map(Self).ok_or("An interval is a whole number of minutes, at least 1.")
    }
}

impl IntervalMinutes {
    pub fn get(self) -> i32 {
        self.0
    }
}

/// The largest set of parameters of a schedule or of a tenant, written as JSON. They travel with
/// every run.
const PARAMETERS_MAX_BYTES: usize = 64 * 1024;

/// The values of the parameters that are not secret, by name, of a schedule or of a tenant. The
/// runtime checks them against the parameters of the test case before the run. Checked when the
/// body is read.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(try_from = "Map<String, Value>")]
pub struct Parameters(Map<String, Value>);

impl TryFrom<Map<String, Value>> for Parameters {
    type Error = &'static str;

    fn try_from(value: Map<String, Value>) -> Result<Self, Self::Error> {
        if !value.keys().all(|name| is_short_text(name)) {
            return Err("A parameter name has 1 to 100 characters, and no control character.");
        }
        if serde_json::to_vec(&value).map_or(true, |json| json.len() > PARAMETERS_MAX_BYTES) {
            return Err("The parameters take at most 64 KiB as JSON.");
        }
        Ok(Self(value))
    }
}

impl Parameters {
    pub fn into_inner(self) -> Map<String, Value> {
        self.0
    }
}

/// Body of `POST /alpha/v1/{tenant_name}/schedules` and of `PUT .../schedules/{schedule_id}`. A
/// `PUT` sets every field: the ones left out take their default.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ScheduleBody {
    /// A test case of the tenant that is not deleted.
    pub testcase_id: Uuid,
    /// A revision of that test case; `null`: the head revision at the moment the schedule is due.
    #[serde(default)]
    pub revision_id: Option<Uuid>,
    #[schema(value_type = i32, minimum = 1, example = 5)]
    pub interval_minutes: IntervalMinutes,
    /// A timeperiod of the tenant (`/v6/{tenant_name}/timeperiods`); `null`: always.
    #[serde(default)]
    pub timeperiod_id: Option<i32>,
    /// Only the runners with this location run the schedule. `null`: any runner of the tenant.
    /// The labels are in `GET .../locations`.
    #[serde(default)]
    #[schema(value_type = Option<String>, example = "rome", pattern = "^[A-Za-z0-9._-]{1,64}$")]
    pub location: Option<PlaceLocation>,
    #[serde(default = "enabled")]
    #[schema(default = true)]
    pub enabled: bool,
    /// Values of the parameters of the test case that are not secret, by name.
    #[serde(default)]
    #[schema(value_type = Object, example = json!({"city": "Rome"}))]
    pub parameters: Parameters,
}

fn enabled() -> bool {
    true
}

/// A schedule of a test case.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScheduleInfo {
    pub id: i64,
    pub testcase_id: Uuid,
    /// `null`: the head revision.
    pub revision_id: Option<Uuid>,
    pub interval_minutes: i32,
    /// `null`: always. A timeperiod that was deleted leaves `null`.
    pub timeperiod_id: Option<i32>,
    /// `null`: any place.
    pub location: Option<String>,
    pub enabled: bool,
    #[schema(value_type = Object)]
    pub parameters: Value,
    /// The last time a run of the schedule went into the queue.
    pub last_run_at: Option<DateTime<Utc>>,
    /// When the schedule is due; `null`: at once.
    pub next_run_at: Option<DateTime<Utc>>,
}

impl From<schedules::Model> for ScheduleInfo {
    fn from(schedule: schedules::Model) -> Self {
        Self {
            id: schedule.id,
            testcase_id: schedule.testcase_id,
            revision_id: schedule.revision_id,
            interval_minutes: schedule.interval_minutes,
            timeperiod_id: schedule.timeperiod_id,
            location: schedule.location,
            enabled: schedule.enabled,
            parameters: schedule.parameters,
            last_run_at: schedule.last_run_at,
            next_run_at: schedule.next_run_at,
        }
    }
}

/// Answer of `GET /alpha/v1/{tenant_name}/schedules`.
#[derive(Debug, Serialize, ToSchema)]
pub struct SchedulePage {
    /// The oldest first.
    pub schedules: Vec<ScheduleInfo>,
    /// The `offset` of the next page; `null` on the last page.
    pub next_offset: Option<u64>,
}

/// Why the runs of a schedule that was saved may not go as the user expects.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScheduleWarning {
    /// Stable: `location_unset`, `no_runner_available` or `capability_missing`.
    #[schema(example = "location_unset")]
    pub code: String,
    pub message: String,
}

/// Answer of a schedule that was saved. A warning never stops the save.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScheduleSaved {
    pub schedule: ScheduleInfo,
    pub warnings: Vec<ScheduleWarning>,
}

/// Answer of `GET /alpha/v1/{tenant_name}/locations`.
#[derive(Debug, Serialize, ToSchema)]
pub struct LocationList {
    /// The labels of the places that the tenant may use, in alphabetical order.
    #[schema(example = json!(["default", "rome"]))]
    pub locations: Vec<String>,
}

/// Query of `GET /alpha/v1/{tenant_name}/runs`: the filters and the page. A time is written as in
/// RFC 3339, with `Z` or an offset whose `+` is encoded as `%2B`.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct RunQuery {
    /// Only the runs of this test case.
    testcase_id: Option<Uuid>,
    /// Only the runs that started at this time or later.
    from: Option<DateTime<Utc>>,
    /// Only the runs that started before this time.
    to: Option<DateTime<Utc>>,
    /// Only the runs with this result.
    #[param(value_type = Option<RunExit>)]
    exit: Option<RunExit>,
    /// The items of a page.
    #[serde(default)]
    #[param(value_type = u64, minimum = 1, maximum = 500, default = 100)]
    limit: PageLimit,
    /// The items to skip: the `next_offset` of the page before.
    #[serde(default)]
    offset: u32,
}

impl RunQuery {
    pub fn split(self) -> (RunFilter, Paging) {
        let filter = RunFilter { testcase_id: self.testcase_id, from: self.from, to: self.to, exit: self.exit };
        (filter, Paging { limit: self.limit, offset: self.offset })
    }
}

/// Answer of `GET /alpha/v1/{tenant_name}/runs`.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunPage {
    /// The newest first.
    pub runs: Vec<Run>,
    /// The `offset` of the next page; `null` on the last page.
    pub next_offset: Option<u64>,
}

/// Answer of `GET /alpha/v1/{tenant_name}/runs/{run_id}`: the run, its artifacts and a page of its
/// spans. The spans come by number and a parent always comes before its children, so the pages
/// read in order build the tree.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunInfo {
    #[serde(flatten)]
    pub run: Run,
    pub artifacts: Vec<RunArtifact>,
    pub spans: Vec<RunSpan>,
    /// The `offset` of the next page of spans; `null` on the last page.
    pub next_offset: Option<u64>,
}

/// Answer of `GET /alpha/v1/{tenant_name}/runs/{run_id}/values`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ValuePage {
    /// In the order of the run.
    pub values: Vec<RunValue>,
    /// The `offset` of the next page; `null` on the last page.
    pub next_offset: Option<u64>,
}

/// The file of a rebuilt screenshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    /// Lossless WebP; a picture with a side over 16 383 pixels, which WebP cannot hold, comes as
    /// PNG.
    #[default]
    Webp,
    Png,
}

/// Query of `GET /alpha/v1/{tenant_name}/runs/{run_id}/screenshots/{span_id}/{role}`.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotQuery {
    #[serde(default)]
    #[param(value_type = Option<ImageFormat>)]
    pub format: ImageFormat,
}

/// Query of `GET /alpha/v1/{tenant_name}/runs/{run_id}/artifacts/{kind}`.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct ArtifactQuery {
    /// Which video, as `number` in the artifacts of the run says; 0, the first one, when it is
    /// left out. The other kinds have only 0.
    #[serde(default)]
    pub number: u8,
}

/// The longest item of a measure that a query takes.
const ITEM_MAX: usize = 1024;
/// The time of the measures when a query does not give `from`: the 24 hours before `to`, which is
/// now when it is not given. So a query never reads every month by accident.
const MEASURE_RANGE: Duration = Duration::hours(24);

/// The `from` (included) and `to` (not included) of a query of measures, with their defaults.
fn measure_range(from: Option<DateTime<Utc>>, to: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Range<DateTime<Utc>> {
    let to = to.unwrap_or(now);
    from.unwrap_or(to - MEASURE_RANGE)..to
}

/// The item of a measure, the `item_ref` of its spans. Checked when the query is read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct MeasureItem(String);

impl TryFrom<String> for MeasureItem {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if (1..=ITEM_MAX).contains(&value.chars().count()) && !value.chars().any(char::is_control) { Ok(Self(value)) } else { Err("An item has 1 to 1024 characters, and no control character.") }
    }
}

impl MeasureItem {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Query of `GET /alpha/v1/{tenant_name}/testcases/{testcase_id}/measures`. A time is written as
/// in RFC 3339, with `Z` or an offset whose `+` is encoded as `%2B`.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct MeasureQuery {
    /// The item of the measure, as `item_ref` of the spans of a run.
    #[param(value_type = String, example = "main/node/n2")]
    item: MeasureItem,
    /// Only the runs that started at this time or later. Default: 24 hours before `to`.
    from: Option<DateTime<Utc>>,
    /// Only the runs that started before this time. Default: now.
    to: Option<DateTime<Utc>>,
    /// The items of a page.
    #[serde(default)]
    #[param(value_type = u64, minimum = 1, maximum = 500, default = 100)]
    limit: PageLimit,
    /// The items to skip: the `next_offset` of the page before.
    #[serde(default)]
    offset: u32,
}

impl MeasureQuery {
    /// The item, the time range with its defaults at `now`, and the page.
    pub fn split(self, now: DateTime<Utc>) -> (MeasureItem, Range<DateTime<Utc>>, Paging) {
        (self.item, measure_range(self.from, self.to, now), Paging { limit: self.limit, offset: self.offset })
    }
}

/// Query of `GET /alpha/v1/{tenant_name}/testcases/{testcase_id}/measures/summary`.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct MeasureSummaryQuery {
    /// Only the runs that started at this time or later. Default: 24 hours before `to`.
    from: Option<DateTime<Utc>>,
    /// Only the runs that started before this time. Default: now.
    to: Option<DateTime<Utc>>,
    /// The items of a page.
    #[serde(default)]
    #[param(value_type = u64, minimum = 1, maximum = 500, default = 100)]
    limit: PageLimit,
    /// The items to skip: the `next_offset` of the page before.
    #[serde(default)]
    offset: u32,
}

impl MeasureSummaryQuery {
    /// The time range with its defaults at `now`, and the page.
    pub fn split(self, now: DateTime<Utc>) -> (Range<DateTime<Utc>>, Paging) {
        (measure_range(self.from, self.to, now), Paging { limit: self.limit, offset: self.offset })
    }
}

/// Answer of `GET /alpha/v1/{tenant_name}/testcases/{testcase_id}/measures`.
#[derive(Debug, Serialize, ToSchema)]
pub struct MeasurePage {
    /// The range that was read, with the defaults applied: `from` included, `to` not included.
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    /// The oldest run first; the spans of one run in their order.
    pub points: Vec<MeasurePoint>,
    /// The `offset` of the next page; `null` on the last page.
    pub next_offset: Option<u64>,
}

/// Answer of `GET /alpha/v1/{tenant_name}/testcases/{testcase_id}/measures/summary`.
#[derive(Debug, Serialize, ToSchema)]
pub struct MeasureSummaryPage {
    /// The range that was read, with the defaults applied: `from` included, `to` not included.
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    /// By item.
    pub measures: Vec<MeasureSummary>,
    /// The `offset` of the next page; `null` on the last page.
    pub next_offset: Option<u64>,
}

/// Body of `POST /alpha/v1/{tenant_name}/testcases/{testcase_id}/run-now`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RunOnceBody {
    /// Only the places with this label run it, one of the labels of `GET .../locations`.
    /// `null` or left out: any place.
    #[serde(default)]
    #[schema(value_type = Option<String>, example = "rome", pattern = "^[A-Za-z0-9._-]{1,64}$")]
    pub location: Option<PlaceLocation>,
}

/// Answer of "run now": where the run is, at `GET .../run-requests/{request_id}`.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunRequested {
    pub request_id: Uuid,
}

/// Answer of `POST /alpha/v1/{tenant_name}/runs`.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunUploaded {
    /// The `run_id` of the report: the address of the run is `.../runs/{run_id}`.
    pub run_id: Uuid,
}

/// The longest life of a personal access token, in days.
const TOKEN_DAYS_MAX: i64 = 366;

/// The days that a personal access token lives, checked when the body is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "i64")]
pub struct TokenDays(i64);

impl TryFrom<i64> for TokenDays {
    type Error = &'static str;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        if (1..=TOKEN_DAYS_MAX).contains(&value) { Ok(Self(value)) } else { Err("A token lives 1 to 366 days.") }
    }
}

impl Default for TokenDays {
    fn default() -> Self {
        Self(90)
    }
}

impl TokenDays {
    pub fn get(self) -> i64 {
        self.0
    }
}

/// Body of `POST /alpha/v1/super-admin/tokens`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TokenCreate {
    /// What the token is for, for the people who read the list.
    #[schema(value_type = String, example = "build pipeline", min_length = 1, max_length = 100)]
    pub name: ShortText,
    pub role: TokenRole,
    /// The only tenant of the token. `null`: every tenant, which the role `admin` needs.
    /// Required, so that no token is for every tenant by mistake.
    #[serde(deserialize_with = "Option::deserialize")]
    #[schema(required = true)]
    pub tenant_id: Option<i32>,
    #[serde(default)]
    #[schema(value_type = i64, minimum = 1, maximum = 366, default = 90)]
    pub expires_in_days: TokenDays,
}

/// Body of `POST /alpha/v1/{tenant_name}/tokens`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OwnTokenCreate {
    /// What the token is for, for the people who read the list.
    #[schema(value_type = String, example = "my laptop", min_length = 1, max_length = 100)]
    pub name: ShortText,
    /// Not above the role of the user in the tenant, and never `admin`.
    pub role: TokenRole,
    #[serde(default)]
    #[schema(value_type = i64, minimum = 1, maximum = 366, default = 90)]
    pub expires_in_days: TokenDays,
}

/// A personal access token, without the token itself.
#[derive(Debug, Serialize, ToSchema)]
pub struct TokenInfo {
    pub id: i64,
    pub name: String,
    pub role: TokenRole,
    /// `null`: every tenant.
    pub tenant_id: Option<i32>,
    /// The user who made it.
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// Written at most once a minute.
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

impl From<access_tokens::Model> for TokenInfo {
    fn from(row: access_tokens::Model) -> Self {
        Self { id: row.id, name: row.name, role: row.role, tenant_id: row.tenant_id, created_by: row.created_by, created_at: row.created_at, expires_at: row.expires_at, last_used_at: row.last_used_at, revoked_at: row.revoked_at }
    }
}

/// Answer of the two routes that make a personal access token.
#[derive(Debug, Serialize, ToSchema)]
pub struct TokenCreated {
    #[serde(flatten)]
    pub info: TokenInfo,
    /// The token, shown this once: send it as `Authorization: Bearer <token>`.
    #[schema(example = "axp_5f0c...")]
    pub token: String,
}

/// Answer of the two routes that list personal access tokens.
#[derive(Debug, Serialize, ToSchema)]
pub struct TokenPage {
    /// The newest first, revoked and expired ones too.
    pub tokens: Vec<TokenInfo>,
    /// The `offset` of the next page; `null` on the last page.
    pub next_offset: Option<u64>,
}

/// Body of `PUT /alpha/v1/{tenant_name}/parameters`: every parameter of the tenant.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ParametersBody {
    #[schema(value_type = Object, example = json!({"city": "Rome"}))]
    pub parameters: Parameters,
}

/// The parameters of a tenant that are not secret. A run gets the ones that its test case
/// declares; the parameters of a schedule or of "run now" go over them.
#[derive(Debug, Serialize, ToSchema)]
pub struct ParametersInfo {
    #[schema(value_type = Object, example = json!({"city": "Rome"}))]
    pub parameters: Map<String, Value>,
}

/// The name of a secret or of a file of a tenant, as the name of a parameter: checked when it is
/// read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct ParameterName(String);

impl TryFrom<String> for ParameterName {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if is_short_text(&value) { Ok(Self(value)) } else { Err("A name has 1 to 100 characters, and no control character.") }
    }
}

impl ParameterName {
    pub fn into_inner(self) -> String {
        self.0
    }
}

/// The longest name of a file, in bytes.
const FILE_NAME_MAX_BYTES: usize = 255;
/// The names that Windows keeps for its devices, also with an extension.
const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// The name of a file on the machine of a run, Windows or Linux: one name and never a path.
/// Checked when it is read, also from a message of the runner protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct FileName(String);

impl TryFrom<String> for FileName {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        // Windows trims the spaces at the end of the part before the extension.
        let stem = value.split('.').next().unwrap_or_default().trim_end_matches(' ');
        let valid = (1..=FILE_NAME_MAX_BYTES).contains(&value.len())
            && !value.chars().any(|character| character.is_control() || matches!(character, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*'))
            && !value.ends_with(['.', ' '])
            && !RESERVED_NAMES.iter().any(|reserved| reserved.eq_ignore_ascii_case(stem));
        if valid {
            Ok(Self(value))
        } else {
            Err("A file name has 1 to 255 bytes, no control character and none of / \\ < > : \" | ? *, does not end with '.' or ' ', and is not a name that Windows keeps for a device (CON, PRN, AUX, NUL, COM1 to COM9, LPT1 to LPT9).")
        }
    }
}

impl FileName {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

/// Query of `PUT /alpha/v1/{tenant_name}/files/{name}`; the body is the file.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct FileUpload {
    /// The name that the file has on the machine of a run, where a node gets it.
    #[param(value_type = String, example = "customers.csv")]
    pub file_name: FileName,
}

/// A file of a tenant, without its content.
#[derive(Debug, Serialize, ToSchema)]
pub struct FileInfo {
    /// The name that a file parameter is given, or its own name.
    #[schema(example = "customers")]
    pub name: String,
    #[schema(example = "customers.csv")]
    pub file_name: String,
    pub size_bytes: i64,
    /// 64 lowercase hexadecimal digits.
    pub sha256: String,
    pub updated_at: DateTime<Utc>,
}

impl From<Listed> for FileInfo {
    fn from(row: Listed) -> Self {
        Self { name: row.name, file_name: row.file_name, size_bytes: row.size_bytes, sha256: hex(&row.sha256), updated_at: row.updated_at }
    }
}

/// Answer of `GET /alpha/v1/{tenant_name}/files`.
#[derive(Debug, Serialize, ToSchema)]
pub struct FileList {
    /// By name. The content of a file is never given back.
    pub files: Vec<FileInfo>,
}

/// Body of `PUT /alpha/v1/{tenant_name}/secrets/{name}`. It is read by [`SecretBody::value`] and
/// never by an extractor whose error could quote it. It has no `Debug`: it holds the value.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SecretBody {
    /// Write only: no answer gives it back.
    #[schema(min_length = 1, max_length = 8192, format = Password)]
    value: String,
}

impl SecretBody {
    /// The value of the body; `None` when the body is not this object, or the value is empty or
    /// longer than 8192 bytes.
    pub fn value(body: &[u8]) -> Option<SecretString> {
        let body: Self = serde_json::from_slice(body).ok()?;
        (1..=VALUE_MAX_BYTES).contains(&body.value.len()).then(|| SecretString::new(body.value))
    }
}

/// Answer of `GET /alpha/v1/{tenant_name}/secrets`.
#[derive(Debug, Serialize, ToSchema)]
pub struct SecretList {
    /// In alphabetical order. The values are never given back.
    pub names: Vec<String>,
}

/// The longest name or version of a package of the allow list.
const PACKAGE_TEXT_MAX: usize = 100;
/// The most packages in the allow list of a tenant.
const PACKAGES_MAX: usize = 500;
/// The most files of one package in the allow list.
const PACKAGE_HASHES_MAX: usize = 256;

/// The name of a package of the package index, kept as the index writes it (PEP 503): lower case,
/// every run of `-`, `_` and `.` as one `-`. Checked when it is read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct PackageName(String);

impl PackageName {
    #[cfg_attr(all(not(any(windows, target_os = "linux")), not(test)), expect(dead_code, reason = "only a runner uses it, and the runner is written for Windows and for Linux"))]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PackageName {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() <= PACKAGE_TEXT_MAX && packages::is_name(&value) {
            Ok(Self(packages::normalize(&value)))
        } else {
            Err("A package name has 1 to 100 letters, digits, '.', '_' or '-', and starts and ends with a letter or a digit.")
        }
    }
}

/// One exact version of a package, checked when it is read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct PackageVersion(String);

impl PackageVersion {
    #[cfg_attr(all(not(any(windows, target_os = "linux")), not(test)), expect(dead_code, reason = "only a runner uses it, and the runner is written for Windows and for Linux"))]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PackageVersion {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() <= PACKAGE_TEXT_MAX && packages::is_version(&value) { Ok(Self(value)) } else { Err("A version is one exact version of 1 to 100 characters, such as 2.32.0: letters and digits joined by '.', '!', '+', '_' or '-'.") }
    }
}

/// The SHA-256 values of the files of one package that may be installed: one for each kind of
/// runner when the package has compiled code. 1 to 256, each once, kept sorted. Checked when they
/// are read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<Sha256Digest>")]
pub struct PackageHashes(Vec<Sha256Digest>);

impl PackageHashes {
    #[cfg_attr(all(not(any(windows, target_os = "linux")), not(test)), expect(dead_code, reason = "only a runner uses it, and the runner is written for Windows and for Linux"))]
    pub fn as_slice(&self) -> &[Sha256Digest] {
        &self.0
    }
}

impl TryFrom<Vec<Sha256Digest>> for PackageHashes {
    type Error = &'static str;

    fn try_from(mut value: Vec<Sha256Digest>) -> Result<Self, Self::Error> {
        let count = value.len();
        value.sort_by_key(|hash| hash.0);
        value.dedup();
        if value.len() == count && (1..=PACKAGE_HASHES_MAX).contains(&count) { Ok(Self(value)) } else { Err("A package has 1 to 256 SHA-256 values, each once.") }
    }
}

/// One package of the allow list of a tenant.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PackageBody {
    /// Compared as the package index compares names: `Ruamel_Yaml` is `ruamel-yaml`.
    #[schema(value_type = String, example = "requests")]
    pub name: PackageName,
    /// The only version that a test case may ask for, as `name==version` in `requirements.txt`.
    #[schema(value_type = String, example = "2.32.0")]
    pub version: PackageVersion,
    /// SHA-256 of each file of the package that may be installed, 64 lowercase hexadecimal digits:
    /// 1 to 256, each once.
    #[schema(value_type = Vec<String>, pattern = "^[0-9a-f]{64}$")]
    pub hashes: PackageHashes,
}

impl PackageBody {
    pub fn into_allowed(self) -> Allowed {
        Allowed { name: self.name.0, version: self.version.0, hashes: self.hashes.0.into_iter().map(|hash| hash.0).collect() }
    }
}

const TOO_MANY_PACKAGES: &str = "An allow list has at most 500 packages.";
const PACKAGE_TWICE: &str = "A package is in the list once; names are compared as the package index compares them.";

/// The packages of an allow list, each once. Checked when they are read.
#[derive(Debug, Deserialize)]
#[serde(try_from = "Vec<PackageBody>")]
pub struct PackageSet(Vec<PackageBody>);

impl TryFrom<Vec<PackageBody>> for PackageSet {
    type Error = &'static str;

    fn try_from(value: Vec<PackageBody>) -> Result<Self, Self::Error> {
        if value.len() > PACKAGES_MAX {
            return Err(TOO_MANY_PACKAGES);
        }
        if value.iter().enumerate().any(|(at, package)| value[..at].iter().any(|before| before.name == package.name)) {
            return Err(PACKAGE_TWICE);
        }
        Ok(Self(value))
    }
}

impl PackageSet {
    pub fn into_inner(self) -> Vec<PackageBody> {
        self.0
    }
}

/// Body of `PUT /alpha/v1/super-admin/tenants/{tenant_id}/packages`: the whole allow list.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PackagesBody {
    /// At most 500, each name once.
    #[schema(value_type = Vec<PackageBody>)]
    pub packages: PackageSet,
}

impl PackagesBody {
    /// The allow list written as a requirements file with hashes ([`packages::hashed`]); or the
    /// lines that cannot be used, with why.
    pub fn from_hashed(text: &str) -> Result<Self, Vec<packages::WrongLine>> {
        let mut listed: Vec<PackageBody> = Vec::new();
        let mut wrong = Vec::new();
        for package in packages::hashed(text)? {
            let checked = || -> Result<PackageBody, &'static str> {
                Ok(PackageBody { name: package.name.try_into()?, version: package.version.try_into()?, hashes: package.hashes.try_into()? })
            };
            let reason = match checked() {
                Ok(read) if listed.iter().any(|before| before.name == read.name) => PACKAGE_TWICE,
                Ok(_) if listed.len() == PACKAGES_MAX => TOO_MANY_PACKAGES,
                Ok(read) => {
                    listed.push(read);
                    continue;
                }
                Err(reason) => reason,
            };
            wrong.push(packages::WrongLine { line: package.line, reason });
        }
        if wrong.is_empty() { Ok(Self { packages: PackageSet(listed) }) } else { Err(wrong) }
    }
}

/// The highest storage quota of a tenant, in MiB: 1 PiB.
const STORAGE_QUOTA_MAX_MB: i32 = 1 << 30;

/// The storage quota of a tenant in MiB, 0 for no limit, checked when the body is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "i64")]
pub struct StorageQuota(i32);

impl TryFrom<i64> for StorageQuota {
    type Error = &'static str;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        i32::try_from(value).ok().filter(|quota| (0..=STORAGE_QUOTA_MAX_MB).contains(quota)).map(Self).ok_or("A storage quota is 0 (no limit) to 1073741824 MiB.")
    }
}

impl StorageQuota {
    pub fn get(self) -> i32 {
        self.0
    }
}

/// Body of `PUT /alpha/v1/super-admin/tenants/{tenant_id}/storage`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StorageBody {
    /// The quota of the tenant in MiB, 0 for no limit. `null` or missing: the default of the
    /// server (`server.tenant_storage_quota_mb` of `config.json`).
    #[schema(value_type = Option<i32>, minimum = 0, maximum = 1073741824, example = 102400)]
    pub quota_mb: Option<StorageQuota>,
}

/// The storage of a tenant in the database: what it may use and what it uses.
#[derive(Debug, Serialize, ToSchema)]
pub struct TenantStorage {
    /// The own quota of the tenant in MiB, 0 for no limit; `null` when it takes the default of the
    /// server.
    pub quota_mb: Option<i32>,
    /// The quota that applies, in MiB: the own one or the default of the server. 0: no limit.
    #[schema(example = 51200)]
    pub effective_quota_mb: i64,
    /// The bytes that the tenant stores: the archives of its revisions, its files, the pictures
    /// and artifacts of its runs and the pictures of its measures of Alyvix 4. The cleaner counts
    /// them again every 20 minutes; each write adds its own in between.
    pub used_bytes: i64,
}

/// A package of the allow list of a tenant.
#[derive(Debug, Serialize, ToSchema)]
pub struct PackageInfo {
    #[schema(example = "requests")]
    pub name: String,
    #[schema(example = "2.32.0")]
    pub version: String,
    /// The SHA-256 of each file that may be installed, 64 lowercase hexadecimal digits, sorted.
    pub hashes: Vec<String>,
}

impl From<tenant_packages::Model> for PackageInfo {
    fn from(row: tenant_packages::Model) -> Self {
        Self { name: row.name, version: row.version, hashes: row.hashes.iter().map(|hash| hex(hash)).collect() }
    }
}

/// Answer of the routes of `/alpha/v1/super-admin/tenants/{tenant_id}/packages`.
#[derive(Debug, Serialize, ToSchema)]
pub struct PackageList {
    /// By name.
    pub packages: Vec<PackageInfo>,
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn create(body: Value) -> Result<RunnerCreate, String> {
        serde_json::from_value(body).map_err(|error| error.to_string())
    }

    fn update(body: Value) -> Result<RunnerUpdate, String> {
        serde_json::from_value(body).map_err(|error| error.to_string())
    }

    #[test]
    fn a_runner_is_created_with_a_safe_name_and_the_default_location() {
        let created = create(json!({"name": "rome-1.eu_west", "tenant_id": 3, "slots": 2})).unwrap();
        assert_eq!((created.name.as_str(), created.tenant_id, created.location.as_str(), created.slots.get()), ("rome-1.eu_west", 3, "default", 2));
        let far = create(json!({"name": "s", "tenant_id": 1, "location": "oslo", "slots": 64})).unwrap();
        assert_eq!((far.location.as_str(), far.slots.get()), ("oslo", 64));
    }

    #[test]
    fn a_name_or_a_location_outside_the_safe_characters_is_refused() {
        let long = "x".repeat(LABEL_MAX + 1);
        for name in ["", "rome 1", "röma", "a/b", "a\nb", long.as_str()] {
            let refused = create(json!({"name": name, "tenant_id": 1, "slots": 1})).unwrap_err();
            assert!(refused.contains("A name has 1 to 64"), "{name:?}: {refused}");
        }
        assert!(create(json!({"name": "x".repeat(LABEL_MAX), "tenant_id": 1, "slots": 1})).is_ok());
        for location in ["", "a b", "a;b"] {
            assert!(update(json!({"location": location, "slots": 1})).unwrap_err().contains("A location has"));
        }
    }

    #[test]
    fn slots_out_of_range_and_missing_or_unknown_fields_are_refused() {
        for slots in [json!(0), json!(-1), json!(65), json!(i64::MAX), json!("2"), json!(1.5)] {
            assert!(create(json!({"name": "r", "tenant_id": 1, "slots": slots})).is_err(), "{slots}");
        }
        assert!(create(json!({"name": "r", "tenant_id": 1, "slots": 0})).unwrap_err().contains("1 to 64 slots"));
        // Every runner has a tenant, and an update cannot give it another one.
        assert!(create(json!({"name": "r", "slots": 1})).unwrap_err().contains("tenant_id"));
        assert!(create(json!({"name": "r", "tenant_id": null, "slots": 1})).is_err());
        assert!(update(json!({"tenant_id": 1, "location": "rome", "slots": 1})).unwrap_err().contains("unknown field"));
        // An update sets every field: none is left out.
        assert!(update(json!({"slots": 1})).unwrap_err().contains("location"));
        assert!(create(json!({"name": "r", "tenant_id": 1, "slots": 1, "token": "x"})).unwrap_err().contains("unknown field"));
    }

    #[test]
    fn a_name_of_a_test_case_is_a_file_name_and_a_page_has_bounds() {
        let rename = |name: Value| serde_json::from_value::<TestcaseRename>(json!({"name": name})).map_err(|error| error.to_string());
        let longest = "é".repeat(TESTCASE_NAME_MAX);
        for name in ["portal login", "Übersicht: Anmeldung", longest.as_str()] {
            assert_eq!(rename(json!(name)).unwrap().name.as_str(), name);
        }
        let long = "x".repeat(TESTCASE_NAME_MAX + 1);
        for name in ["", "a/b", "a\\b", "a\nb", "a\u{7f}b", long.as_str()] {
            assert!(rename(json!(name)).unwrap_err().contains("A name has 1 to 100"), "{name:?}");
        }
        assert!(serde_json::from_value::<LeaseTake>(json!({"holder": "Ada", "client_id": "a\tb"})).unwrap_err().to_string().contains("no control character"));

        let paging = |query: Value| serde_json::from_value::<Paging>(query).map_err(|error| error.to_string());
        let default = paging(json!({})).unwrap();
        assert_eq!((default.limit.0, default.offset(), default.rows()), (100, 0, 101));
        assert!(paging(json!({"offset": u64::from(u32::MAX) + 1})).is_err());
        for limit in [0, PAGE_MAX + 1] {
            assert!(paging(json!({"limit": limit})).unwrap_err().contains("1 to 500 items"));
        }
        let two = paging(json!({"limit": 2, "offset": 4})).unwrap();
        assert_eq!(two.cut(vec![1, 2, 3]), (vec![1, 2], Some(6)));
        assert_eq!(two.cut(vec![1, 2]), (vec![1, 2], None));
    }

    #[test]
    fn a_secret_value_and_an_allow_list_are_checked_when_they_are_read() {
        assert_eq!(SecretBody::value(br#"{"value": "s3cret"}"#).map(|value| value.expose().to_owned()), Some("s3cret".to_owned()));
        let longest = format!(r#"{{"value": "{}"}}"#, "x".repeat(VALUE_MAX_BYTES));
        assert!(SecretBody::value(longest.as_bytes()).is_some());
        let long = format!(r#"{{"value": "{}"}}"#, "x".repeat(VALUE_MAX_BYTES + 1));
        for body in [br#"{"value": ""}"#.as_slice(), br#"{"value": 1}"#, br#"{"value": "a", "b": 1}"#, b"a", long.as_bytes()] {
            assert!(SecretBody::value(body).is_none());
        }

        let packages = |list: Value| serde_json::from_value::<PackagesBody>(json!({"packages": list})).map_err(|error| error.to_string());
        let digest = "0f".repeat(32);
        let read = packages(json!([{"name": "Ruamel_Yaml", "version": "0.18.6", "hashes": [digest, "01".repeat(32)]}])).unwrap().packages.into_inner().remove(0).into_allowed();
        assert_eq!((read.name.as_str(), read.version.as_str(), read.hashes), ("ruamel-yaml", "0.18.6", vec![[0x01; 32], [0x0f; 32]]));
        assert!(packages(json!([{"name": "a.b", "version": "1", "hashes": [digest]}, {"name": "A-B", "version": "2", "hashes": [digest]}])).unwrap_err().contains("in the list once"));
        assert!(packages(json!([{"name": "-a", "version": "1", "hashes": [digest]}])).unwrap_err().contains("A package name"));
        assert!(packages(json!([{"name": "a", "version": "1.*", "hashes": [digest]}])).unwrap_err().contains("A version"));
        assert!(packages(json!([{"name": "a", "version": "1", "hashes": ["AB".repeat(32)]}])).is_err());
        // The field of one hash is gone.
        assert!(packages(json!([{"name": "a", "version": "1", "sha256": digest}])).is_err());
        let hashes = |count: u16| json!([{"name": "a", "version": "1", "hashes": (0..count).map(|number| format!("{number:064x}")).collect::<Vec<String>>()}]);
        assert!(packages(hashes(256)).is_ok());
        for wrong in [hashes(0), hashes(257), json!([{"name": "a", "version": "1", "hashes": [digest, digest]}])] {
            assert!(packages(wrong).unwrap_err().contains("1 to 256 SHA-256 values, each once"));
        }
        let many: Vec<Value> = (0..=PACKAGES_MAX).map(|number| json!({"name": format!("p{number}"), "version": "1", "hashes": [digest]})).collect();
        assert!(packages(json!(many)).unwrap_err().contains("at most 500"));

        // The same rules for a list in the format of the tools, with the line of each package.
        let read = PackagesBody::from_hashed(&format!("Ruamel_Yaml==0.18.6 \\\n  --hash=sha256:{digest} \\\n  --hash=sha256:{}\n", "01".repeat(32))).unwrap().packages.into_inner().remove(0).into_allowed();
        assert_eq!((read.name.as_str(), read.version.as_str(), read.hashes), ("ruamel-yaml", "0.18.6", vec![[0x01; 32], [0x0f; 32]]));
        let wrong = |text: String| PackagesBody::from_hashed(&text).unwrap_err().into_iter().map(|line| (line.line, line.reason)).collect::<Vec<(usize, &str)>>();
        let text = format!("a.b==1 --hash=sha256:{digest}\nA_B==2 --hash=sha256:{digest}\na_==1 --hash=sha256:{digest}\na==1.* --hash=sha256:{digest}\nb==1 --hash=sha256:{digest} --hash=sha256:{digest}\n");
        let reasons = wrong(text);
        assert_eq!(reasons.iter().map(|(line, _)| *line).collect::<Vec<usize>>(), [2, 3, 4, 5]);
        for ((_, reason), part) in reasons.iter().zip(["in the list once", "A package name", "A version", "each once"]) {
            assert!(reason.contains(part), "{reason}");
        }
        let many: String = (0..=PACKAGES_MAX).map(|number| format!("p{number}==1 --hash=sha256:{digest}\n")).collect();
        assert_eq!(wrong(many), [(PACKAGES_MAX + 1, TOO_MANY_PACKAGES)]);
    }

    #[test]
    fn a_list_written_by_uv_is_taken_as_it_is_with_every_file_of_a_package_with_compiled_code() {
        // `uv pip compile --generate-hashes` for requests==2.32.3, unchanged.
        let compiled = PackagesBody::from_hashed(include_str!("fixtures/requests-uv-hashes.txt")).unwrap().packages.into_inner();
        let read: Vec<(&str, &str, usize)> = compiled.iter().map(|package| (package.name.0.as_str(), package.version.0.as_str(), package.hashes.as_slice().len())).collect();
        assert_eq!(read, [("certifi", "2026.11.20", 2), ("charset-normalizer", "3.5.3", 172), ("idna", "3.22", 2), ("requests", "2.32.3", 2), ("urllib3", "2.8.0", 2)]);
    }

    #[test]
    fn a_file_name_is_one_name_that_windows_and_linux_both_take() {
        let longest = "é".repeat(127) + "x";
        for name in ["customers.csv", "Kunden 2026.CSV", ".env", "con2.txt", "my.con.txt", "COM10", "a..b", longest.as_str()] {
            assert_eq!(FileName::try_from(name.to_owned()).unwrap().as_str(), name);
        }
        let long = "é".repeat(128);
        for name in ["", ".", "..", "a/b", "a\\b", "../a", "a:b", "a<b", "a>b", "a\"b", "a|b", "a?b", "a*b", "a\tb", "a\u{7f}", "end.", "end ", "CON", "con.txt", "Nul.tar.gz", "COM1", "lpt9.log", "AUX .txt", long.as_str()] {
            assert!(FileName::try_from(name.to_owned()).is_err(), "{name:?}");
        }
        let upload = |query: Value| serde_json::from_value::<FileUpload>(query).map_err(|error| error.to_string());
        assert_eq!(upload(json!({"file_name": "a.csv"})).unwrap().file_name.as_str(), "a.csv");
        assert!(upload(json!({"file_name": "a/b"})).unwrap_err().contains("A file name has"));
        assert!(upload(json!({})).is_err());
        let long = "x".repeat(101);
        for name in ["", "a\nb", long.as_str()] {
            assert!(ParameterName::try_from(name.to_owned()).is_err(), "{name:?}");
        }
    }

    #[test]
    fn a_query_of_measures_reads_the_last_day_unless_it_gives_its_range() {
        use chrono::TimeZone;
        let now = Utc.with_ymd_and_hms(2026, 12, 9, 12, 0, 0).unwrap();
        let measures = |query: Value| serde_json::from_value::<MeasureQuery>(query).map_err(|error| error.to_string());
        let (item, range, paging) = measures(json!({"item": "main/node/n2"})).unwrap().split(now);
        assert_eq!((item.as_str(), range, paging.offset(), paging.rows()), ("main/node/n2", now - Duration::hours(24)..now, 0, 101));
        let to = Utc.with_ymd_and_hms(2026, 12, 3, 0, 0, 0).unwrap();
        assert_eq!(measures(json!({"item": "x", "to": "2026-12-03T01:00:00+01:00"})).unwrap().split(now).1, to - Duration::hours(24)..to);
        let from = Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap();
        assert_eq!(measures(json!({"item": "x", "from": "2026-10-01T00:00:00Z"})).unwrap().split(now).1, from..now);

        let long = "x".repeat(ITEM_MAX + 1);
        for item in ["", "a\nb", long.as_str()] {
            assert!(measures(json!({"item": item})).unwrap_err().contains("An item has 1 to 1024"), "{item:?}");
        }
        assert!(measures(json!({})).unwrap_err().contains("item"));
        assert!(measures(json!({"item": "x", "from": "yesterday"})).is_err());
        let summary = serde_json::from_value::<MeasureSummaryQuery>(json!({"limit": 2, "offset": 2})).unwrap();
        let (range, paging) = summary.split(now);
        assert_eq!((range, paging.offset(), paging.rows()), (now - Duration::hours(24)..now, 2, 3));
        assert!(serde_json::from_value::<MeasureSummaryQuery>(json!({"item": "x"})).unwrap_err().to_string().contains("unknown field"));
    }
}
