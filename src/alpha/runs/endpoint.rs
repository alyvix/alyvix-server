// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The runner endpoint of the orchestrator: the only listener of the new test cases that other
//! machines reach. Runners dial it; it never dials out.
//!
//! - TLS 1.3. A certificate that is not of the internal authority fails the handshake.
//! - A caller without a certificate can only enrol: one small message is read from it, with a
//!   one-time token, and the connection is closed after the answer. The token must be the one of
//!   a runner of `runners.json` (`super::declared`): a hash that only the registry has enrols
//!   nothing.
//! - A caller with a certificate is looked up in the registry by the fingerprint of the
//!   certificate. When it is unknown or revoked, or when `runners.json` does not declare its name
//!   for its tenant, the connection is closed and nothing is read.
//! - A runner that is known says who it is (`hello`), installs the package lists that the
//!   schedules of its tenant need now (`prepare`), and then waits. Its connection is a free slot
//!   of the pool until a run takes it or it ends.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::fmt::Arguments;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use rustls::ServerConfig;
use sea_orm::DatabaseConnection;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

use super::declared::Accepted;
use super::pool::{Capacity, Runner, RunnerPool};
use super::remote;
use super::run::{Executed, Failure, Request};
use super::wire::{self, Certificate, FromOrchestrator, FromRunner, INSTALL_TIME_LIMIT};
use crate::alpha::entities::runners::Model;
use crate::alpha::repositories::runners::{self, token_sha256};
use crate::alpha::scheduler::package_lists;
use crate::pki::{InternalCa, RunnerCertificate};

/// How often the orchestrator asks an idle runner whether it is there.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// How long the handshake, the first message and the answer to a heartbeat may take.
const ANSWER_WAIT: Duration = Duration::from_secs(10);
/// Callers that did not say who they are yet, at the same time. More are not accepted.
const PENDING_CALLERS: usize = 64;
/// How many of them may come from one address: one machine that opens connections and says
/// nothing cannot keep the runners of the others out.
const PENDING_PER_ADDRESS: usize = PENDING_CALLERS / 4;
/// The pause after an accept that failed: a failure that stays, such as no file handle left,
/// would turn the loop into a busy one.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);
/// How often the log gets the count of the callers that were turned away.
const REFUSALS_PERIOD: Duration = Duration::from_secs(600);
/// How long a runner may take to answer `prepare`: the time limit of its installation, and the
/// wait for an answer.
const PREPARE_WAIT: Duration = INSTALL_TIME_LIMIT.saturating_add(ANSWER_WAIT);

/// A run for the runner of a connection, and where its result goes.
pub type Job = (Request, oneshot::Sender<Result<Executed, Failure>>);
/// The pool of the orchestrator: an idle connection is the way to give its task a run.
pub type Places = RunnerPool<oneshot::Sender<Job>>;

/// Executes a run on the connection of a slot that the pool gave.
pub async fn execute_on(connection: oneshot::Sender<Job>, request: Request) -> Result<Executed, Failure> {
    let (reply, result) = oneshot::channel();
    if connection.send((request, reply)).is_err() {
        return Err(Failure::RunnerLost);
    }
    result.await.unwrap_or(Err(Failure::RunnerLost))
}

pub struct Endpoint {
    db: DatabaseConnection,
    ca: Arc<InternalCa>,
    pool: Places,
    /// Where the reports of the runs wait for the code that stores them.
    spool: PathBuf,
    report_max_bytes: u64,
    heartbeat: Duration,
    /// One token for each runner with a connection; cancelled when the runner is revoked or
    /// changed, or is no longer accepted.
    connected: Mutex<HashMap<i64, CancellationToken>>,
    /// The runners of `runners.json` as the last pass resolved them. `None` until a valid file
    /// was read: then no runner is accepted.
    declared: RwLock<Option<Arc<Accepted>>>,
    pending: WaitingPlaces,
    /// The callers that were turned away since the count was last written in the log.
    refusals: AtomicU64,
}

/// The places of the callers that did not say who they are yet.
struct WaitingPlaces {
    all: Arc<Semaphore>,
    /// How many of them each address holds.
    by_address: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

impl Default for WaitingPlaces {
    fn default() -> Self {
        Self { all: Arc::new(Semaphore::new(PENDING_CALLERS)), by_address: Arc::default() }
    }
}

impl WaitingPlaces {
    /// A place for one more caller. None when every place is taken, or when the address of the
    /// caller already holds its share of them.
    fn take(&self, address: IpAddr) -> Option<Waiting> {
        let place = Arc::clone(&self.all).try_acquire_owned().ok()?;
        let mut counts = self.by_address.lock().unwrap_or_else(PoisonError::into_inner);
        let held = counts.get(&address).copied().unwrap_or(0);
        if held >= PENDING_PER_ADDRESS {
            return None;
        }
        counts.insert(address, held + 1);
        Some(Waiting { _place: place, address, by_address: Arc::clone(&self.by_address) })
    }
}

/// The place of one caller: one of all the places, and one of the places of its address. Both
/// are free again when the value is dropped.
struct Waiting {
    _place: OwnedSemaphorePermit,
    address: IpAddr,
    by_address: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut counts = self.by_address.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = counts.get_mut(&self.address) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.address);
            }
        }
    }
}

fn certificate_message(certificate: RunnerCertificate) -> Certificate {
    Certificate { not_after: certificate.not_after.unix_timestamp(), certificate_pem: certificate.certificate_pem }
}

/// The longest version or capability that a runner may state, and how many capabilities: they
/// are stored and shown, and a real runner states a version number, three short words and at
/// most three browser engines.
const HELLO_TEXT_MAX: usize = 64;
const HELLO_CAPABILITIES_MAX: usize = 16;

/// Whether what a runner says of itself is short enough to be stored.
fn hello_fits(executable_version: &str, runtime_version: Option<&str>, capabilities: &[String]) -> bool {
    capabilities.len() <= HELLO_CAPABILITIES_MAX
        && [executable_version]
            .into_iter()
            .chain(runtime_version)
            .chain(capabilities.iter().map(String::as_str))
            .all(|text| text.len() <= HELLO_TEXT_MAX)
}

fn refused(code: &str, message: &str) -> FromOrchestrator {
    FromOrchestrator::Refused { code: code.to_owned(), message: message.to_owned() }
}

impl Endpoint {
    pub fn new(db: DatabaseConnection, ca: Arc<InternalCa>, pool: Places, spool: PathBuf, report_max_bytes: u64) -> Arc<Self> {
        Self::with_heartbeat(db, ca, pool, spool, report_max_bytes, HEARTBEAT)
    }

    pub fn with_heartbeat(db: DatabaseConnection, ca: Arc<InternalCa>, pool: Places, spool: PathBuf, report_max_bytes: u64, heartbeat: Duration) -> Arc<Self> {
        Arc::new(Self {
            db,
            ca,
            pool,
            spool,
            report_max_bytes,
            heartbeat,
            connected: Mutex::new(HashMap::new()),
            declared: RwLock::new(None),
            pending: WaitingPlaces::default(),
            refusals: AtomicU64::new(0),
        })
    }

    /// A caller was turned away. Each one is a warning, which the log of the default level does
    /// not show: many callers must not fill the log. The count is written as an error once per
    /// period instead.
    fn refuse(&self, what: Arguments<'_>) {
        self.refusals.fetch_add(1, Ordering::Relaxed);
        tracing::warn!("{what}");
    }

    /// The line about the callers that were turned away since the last one, and the count
    /// starts again. `None`: there were none.
    pub fn refusals_summary(&self) -> Option<String> {
        let refused = self.refusals.swap(0, Ordering::Relaxed);
        (refused > 0).then(|| format!("The runner endpoint turned away {refused} callers in the last {} minutes. The log level \"debug\" shows each of them.", REFUSALS_PERIOD.as_secs() / 60))
    }

    /// Accepts runners until `shutdown`. Each connection is served by its own task.
    pub async fn serve(self: Arc<Self>, listener: TcpListener, tls: Arc<ServerConfig>, shutdown: CancellationToken) {
        let acceptor = TlsAcceptor::from(tls);
        let mut summary = tokio::time::interval(REFUSALS_PERIOD);
        loop {
            let accepted = tokio::select! {
                () = shutdown.cancelled() => return,
                _ = summary.tick() => {
                    if let Some(line) = self.refusals_summary() {
                        tracing::error!("{line}");
                    }
                    continue;
                }
                accepted = listener.accept() => accepted,
            };
            let (stream, address) = match accepted {
                Ok(connection) => connection,
                Err(error) => {
                    tracing::warn!("The runner endpoint could not accept a connection: {error}");
                    tokio::time::sleep(ACCEPT_PAUSE).await;
                    continue;
                }
            };
            // Too many callers that are still unknown: this one is closed at once.
            let Some(permit) = self.pending.take(address.ip()) else {
                self.refuse(format_args!("Too many callers of the runner endpoint did not say who they are yet: {address} was closed"));
                continue;
            };
            let (endpoint, acceptor, shutdown) = (Arc::clone(&self), acceptor.clone(), shutdown.clone());
            tokio::spawn(async move {
                let handshake = tokio::time::timeout(ANSWER_WAIT, acceptor.accept(stream)).await;
                let Ok(Ok(stream)) = handshake else {
                    endpoint.refuse(format_args!("A caller of the runner endpoint failed the TLS handshake: {address}"));
                    return;
                };
                let fingerprint = stream.get_ref().1.peer_certificates().and_then(<[_]>::first).map(|certificate| Sha256::digest(certificate).to_vec());
                let (reader, writer) = tokio::io::split(stream);
                tokio::select! {
                    () = shutdown.cancelled() => {}
                    () = endpoint.caller(fingerprint, BufReader::new(reader), writer, permit, address.to_string()) => {}
                }
            });
        }
    }

    /// The slots of the pool as they are now.
    pub fn capacity(&self) -> Capacity {
        self.pool.capacity()
    }

    /// What the endpoint accepts from now on: the result of a pass over `runners.json`. The caller
    /// closes the connections of the runners that are no longer accepted.
    pub fn accept(&self, accepted: Accepted) {
        *self.declared.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(accepted));
    }

    pub(super) fn declared(&self) -> Option<Arc<Accepted>> {
        self.declared.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Whether `runners.json` declares the runner of a row, for the tenant of the row.
    fn accepts(&self, runner: &Model) -> bool {
        self.declared().is_some_and(|accepted| accepted.accepts(&runner.name, runner.tenant_id))
    }

    /// Closes at once the connections of a runner that was revoked or changed, also during a run.
    /// A runner that was changed connects again, with what the registry says now.
    pub fn disconnect(&self, runner_id: i64) {
        if let Some(token) = self.connected.lock().unwrap_or_else(PoisonError::into_inner).remove(&runner_id) {
            token.cancel();
        }
    }

    fn revocation_of(&self, runner_id: i64) -> CancellationToken {
        self.connected.lock().unwrap_or_else(PoisonError::into_inner).entry(runner_id).or_default().child_token()
    }

    /// What the registry says of a runner now. `None`: it is revoked or no longer declared, or the
    /// registry cannot be read, and then its connection is closed.
    async fn registered(&self, runner_id: i64) -> Option<Model> {
        match runners::by_id(&self.db, runner_id).await {
            Ok(runner) => runner.filter(|runner| runner.revoked_at.is_none() && self.accepts(runner)),
            Err(error) => {
                tracing::error!("The registry of the runners cannot be read: {error}");
                None
            }
        }
    }

    async fn caller<R, W>(&self, fingerprint: Option<Vec<u8>>, mut reader: R, mut writer: W, permit: Waiting, address: String)
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let first = tokio::time::timeout(ANSWER_WAIT, async {
            match fingerprint {
                None => {
                    self.enrol(&mut reader, &mut writer, &address).await;
                    None
                }
                Some(fingerprint) => self.known(&fingerprint, &mut reader, &mut writer, &address).await,
            }
        })
        .await;
        drop(permit);
        if let Ok(Some((runner, capabilities))) = first {
            self.wait_for_a_run(runner, capabilities, reader, writer).await;
        }
    }

    /// The only thing a caller without a certificate can do.
    async fn enrol(&self, reader: &mut (impl AsyncBufRead + Unpin), writer: &mut (impl AsyncWrite + Unpin), address: &str) {
        let Ok(FromRunner::Enrol { protocol_version, token, request_pem }) = wire::receive(reader).await else {
            self.refuse(format_args!("A caller of the runner endpoint without a certificate did not ask to enrol: {address}"));
            return;
        };
        let answer = if protocol_version != wire::PROTOCOL_VERSION {
            self.refuse(format_args!("A runner that asked to enrol speaks version {protocol_version} of the runner protocol, this server version {}: {address}", wire::PROTOCOL_VERSION));
            refused("protocol_version", &format!("This server speaks version {} of the runner protocol.", wire::PROTOCOL_VERSION))
        } else {
            match self.declared_runner(&token) {
                Err(answer) => answer,
                Ok((name, tenant_id)) => match runners::enrol(&self.db, &name, tenant_id, &token, |runner_id| self.ca.sign_runner(&request_pem, runner_id)).await {
                    Ok(Some((runner, certificate))) => {
                        tracing::info!("The runner \"{}\" enrolled from {address}", runner.name);
                        FromOrchestrator::Enrolled(certificate_message(certificate))
                    }
                    Ok(None) => {
                        self.refuse(format_args!("The runner \"{name}\" asked to enrol with a token that was used before, or it is revoked: {address}"));
                        refused(
                            "enrolment_refused",
                            "The token was used before, or the runner is revoked. Make a new token for the runner (alyvix-server --new-runner-token) and put its token_sha256 into runners.json on the server.",
                        )
                    }
                    Err(error) => {
                        tracing::error!("The enrolment of the runner \"{name}\" failed, and its token is used up: {address}: {error:#}");
                        refused("enrolment_failed", "The enrolment failed. Make a new token for the runner (alyvix-server --new-runner-token) and put its token_sha256 into runners.json on the server.")
                    }
                },
            }
        };
        let _ = wire::send(writer, &answer).await;
    }

    /// The runner of `runners.json` that an enrolment token belongs to, with the tenant that the
    /// last pass resolved for it. Otherwise the answer to the caller, which is told to try again:
    /// no declared runner has the token yet, or its runner waits for its tenant.
    fn declared_runner(&self, token: &str) -> Result<(String, i32), FromOrchestrator> {
        let waiting = |message: &str| refused(wire::ENROLMENT_WAITING, message);
        let Some(accepted) = self.declared() else {
            return Err(waiting("The server has not read a valid runners.json yet. The runner tries again by itself."));
        };
        match accepted.by_token(&token_sha256(token)) {
            None => {
                self.refuse(format_args!("An enrolment with a token that runners.json does not declare was refused"));
                // The entry may be on its way: the file is read every few seconds.
                Err(waiting("The token is not declared in runners.json on the server. Put its token_sha256 into the entry of the runner there. The runner tries again by itself."))
            }
            Some((name, standing)) => match standing.tenant_id {
                Some(tenant_id) => Ok((name.to_owned(), tenant_id)),
                None => Err(waiting("The runner is declared in runners.json, but its tenant does not exist yet. The runner tries again by itself.")),
            },
        }
    }

    /// The first message of a caller with a certificate. `None`: it is not a runner that may wait
    /// for runs.
    async fn known(&self, fingerprint: &[u8], reader: &mut (impl AsyncBufRead + Unpin), writer: &mut (impl AsyncWrite + Unpin), address: &str) -> Option<(Model, Vec<String>)> {
        let runner = match runners::with_certificate(&self.db, fingerprint).await {
            Ok(Some(runner)) if self.accepts(&runner) => runner,
            Ok(Some(runner)) => {
                self.refuse(format_args!("The runner \"{}\" has a certificate, but runners.json does not declare it for its tenant: its connection was refused ({address})", runner.name));
                return None;
            }
            Ok(None) => {
                self.refuse(format_args!("A certificate that no runner has, or of a revoked runner, was refused: {address}"));
                return None;
            }
            Err(error) => {
                tracing::error!("The registry of the runners cannot be read: {error}");
                return None;
            }
        };
        let Ok(FromRunner::Hello { protocol_version, executable_version, runtime_version, platform: _, capabilities, browser_sandbox }) = wire::receive(reader).await else {
            self.refuse(format_args!("The runner \"{}\" did not say who it is: {address}", runner.name));
            return None;
        };
        if protocol_version != wire::PROTOCOL_VERSION {
            self.refuse(format_args!("The runner \"{}\" speaks version {protocol_version} of the runner protocol, this server version {}", runner.name, wire::PROTOCOL_VERSION));
            let _ = wire::send(writer, &refused("protocol_version", &format!("This server speaks version {} of the runner protocol.", wire::PROTOCOL_VERSION))).await;
            return None;
        }
        if !hello_fits(&executable_version, runtime_version.as_deref(), &capabilities) {
            self.refuse(format_args!("The runner \"{}\" states versions or capabilities that are too long to be real: {address}", runner.name));
            let _ = wire::send(writer, &refused("hello_too_long", "The versions and the capabilities that the runner states are too long.")).await;
            return None;
        }
        if let Err(error) = runners::seen(&self.db, runner.id, &executable_version, runtime_version.as_deref(), &capabilities, browser_sandbox).await {
            tracing::error!("The registry of the runners cannot be written: {error}");
            return None;
        }
        if browser_sandbox == Some(false) {
            tracing::warn!("The runner \"{}\" starts the browser of the test cases only without its sandbox: see the system call filter of its container", runner.name);
        }
        // A runner without the runtime can execute nothing, whatever it says it can.
        Some((runner, if runtime_version.is_some() { capabilities } else { Vec::new() }))
    }

    /// The connection counts against the slots of the runner while its package lists are
    /// prepared, then it is a free slot of the pool until a run takes it, the runner goes away,
    /// or it is revoked.
    async fn wait_for_a_run<R, W>(&self, runner: Model, capabilities: Vec<String>, mut reader: R, mut writer: W)
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let revoked = self.revocation_of(runner.id);
        // Read again: a change or a revocation stored before the line above closed nothing here.
        let Some(runner) = self.registered(runner.id).await else {
            return;
        };
        let slots = u32::try_from(runner.slots).unwrap_or(0);
        let place = Runner { name: runner.name.clone(), tenant: runner.tenant_id, location: runner.location.clone(), capabilities, slots };
        let Some(reserved) = self.pool.reserve(place) else {
            self.refuse(format_args!("The runner \"{}\" opened more connections than its {slots} slots", runner.name));
            let _ = wire::send(&mut writer, &refused("too_many_connections", "The runner has a connection for each of its slots already.")).await;
            return;
        };
        let heartbeat_seconds = u32::try_from(self.heartbeat.as_secs()).unwrap_or(u32::MAX);
        if wire::send(&mut writer, &FromOrchestrator::Welcome { name: runner.name.clone(), slots, heartbeat_seconds }).await.is_err() {
            return;
        }
        let prepared = tokio::select! {
            prepared = self.prepare(&runner, &mut reader, &mut writer) => prepared,
            () = revoked.cancelled() => false,
        };
        if !prepared {
            return;
        }
        let (assign, mut assigned) = oneshot::channel::<Job>();
        let number = reserved.ready(assign);
        let mut alive = true;
        while alive {
            tokio::select! {
                job = &mut assigned => {
                    if let Ok((request, reply)) = job {
                        // A run carries the secrets of its tenant, and the message that closes
                        // the connections of a revoked runner can be lost: the registry is read
                        // again before anything is sent.
                        let result = if self.registered(runner.id).await.is_none() {
                            Err(Failure::RunnerLost)
                        } else {
                            tokio::select! {
                                biased;
                                () = revoked.cancelled() => Err(Failure::RunnerLost),
                                result = remote::execute(reader, writer, request, &self.spool, self.report_max_bytes) => result,
                            }
                        };
                        let _ = reply.send(result);
                    }
                    return;
                }
                () = revoked.cancelled() => break,
                () = tokio::time::sleep(self.heartbeat) => {
                    alive = matches!(tokio::time::timeout(ANSWER_WAIT, self.heartbeat(&runner, &mut reader, &mut writer)).await, Ok(true));
                }
            }
        }
        // The connection is of no use any more. A run that took it in the meantime has no runner.
        if self.pool.gone(number).is_none()
            && let Ok((_, reply)) = assigned.await
        {
            let _ = reply.send(Err(Failure::RunnerLost));
        }
    }

    /// Has the runner install, one at a time, the package lists that the schedules of its tenant
    /// need now, so that their runs find them installed. A list that could not be installed is a
    /// line of the log, and a run of it tries again. `false`: the runner did not answer in time,
    /// and the connection is of no use any more.
    // shortcut: a schedule, a revision or an allow list that changes while the runner is
    // connected is prepared at the first run that needs it; send `prepare` to the connected
    // runners of the tenant when one of them changes, if the first runs take too long.
    async fn prepare(&self, runner: &Model, reader: &mut (impl AsyncBufRead + Unpin), writer: &mut (impl AsyncWrite + Unpin)) -> bool {
        let lists = match package_lists(&self.db, runner.tenant_id).await {
            Ok(lists) => lists,
            Err(error) => {
                tracing::error!("The package lists of the runner \"{}\" cannot be read, and are installed at the first run that needs them: {error}", runner.name);
                return true;
            }
        };
        for packages in lists {
            let names = packages.iter().map(|package| format!("{}=={}", package.name.as_str(), package.version.as_str())).collect::<Vec<String>>().join(", ");
            if wire::send(writer, &FromOrchestrator::Prepare { packages }).await.is_err() {
                return false;
            }
            match tokio::time::timeout(PREPARE_WAIT, wire::receive(reader)).await {
                Ok(Ok(FromRunner::Prepared { code: None })) => {}
                Ok(Ok(FromRunner::Prepared { code: Some(code) })) => {
                    tracing::warn!("The runner \"{}\" could not install the Python packages {names} ({}): a run that needs them tries again", runner.name, code.code());
                }
                _ => {
                    tracing::warn!("The runner \"{}\" did not answer the preparation of the Python packages {names}: its connection is closed", runner.name);
                    return false;
                }
            }
        }
        true
    }

    /// One question to an idle runner. With its answer the runner may ask a new certificate.
    /// `false`: the connection is of no use any more.
    async fn heartbeat(&self, runner: &Model, reader: &mut (impl AsyncBufRead + Unpin), writer: &mut (impl AsyncWrite + Unpin)) -> bool {
        if wire::send(writer, &FromOrchestrator::Ping).await.is_err() {
            return false;
        }
        let Ok(FromRunner::Pong { renew }) = wire::receive(reader).await else {
            return false;
        };
        // The message that closes the connections of a revoked or changed runner can be lost.
        let same = |now: Model| now.slots == runner.slots && now.location == runner.location;
        if !self.registered(runner.id).await.is_some_and(same) {
            tracing::info!("The runner \"{}\" was revoked or changed: its connection is closed", runner.name);
            return false;
        }
        let Some(request_pem) = renew else {
            return true;
        };
        let renewed = async {
            let certificate = self.ca.sign_runner(&request_pem, runner.id)?;
            anyhow::ensure!(runners::renew(&self.db, runner.id, &certificate).await?, "the runner was revoked");
            Ok(certificate)
        };
        match renewed.await {
            Ok(certificate) => {
                tracing::info!("The certificate of the runner \"{}\" was renewed", runner.name);
                wire::send(writer, &FromOrchestrator::Renewed(certificate_message(certificate))).await.is_ok()
            }
            Err(error) => {
                tracing::warn!("The certificate of the runner \"{}\" was not renewed: {error:#}", runner.name);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    #[test]
    fn what_a_runner_states_must_be_short() {
        let words = |count: usize, length: usize| vec!["x".repeat(length); count];
        assert!(hello_fits("2.9.1", Some("5.0.0a1"), &words(3, 10)));
        assert!(hello_fits(&"1".repeat(HELLO_TEXT_MAX), None, &words(HELLO_CAPABILITIES_MAX, HELLO_TEXT_MAX)));
        assert!(!hello_fits(&"1".repeat(HELLO_TEXT_MAX + 1), None, &[]));
        assert!(!hello_fits("1", Some(&"1".repeat(HELLO_TEXT_MAX + 1)), &[]));
        assert!(!hello_fits("1", None, &words(1, HELLO_TEXT_MAX + 1)));
        assert!(!hello_fits("1", None, &words(HELLO_CAPABILITIES_MAX + 1, 1)));
    }

    #[test]
    fn one_address_cannot_take_every_place_of_the_unknown_callers() {
        let places = WaitingPlaces::default();
        let (noisy, other) = (IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)));
        let mut held: Vec<Waiting> = (0..PENDING_PER_ADDRESS).map(|_| places.take(noisy).unwrap()).collect();
        assert!(places.take(noisy).is_none());
        // The refused caller took no place away from the others.
        assert_eq!(places.all.available_permits(), PENDING_CALLERS - PENDING_PER_ADDRESS);
        assert!(places.take(other).is_some());
        held.pop();
        assert!(places.take(noisy).is_some());
        drop(held);
        assert!(places.by_address.lock().unwrap().is_empty());
        assert_eq!(places.all.available_permits(), PENDING_CALLERS);
    }
}
