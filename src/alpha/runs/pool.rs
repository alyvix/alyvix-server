// SPDX-FileCopyrightText: 2026 Alan Pipitone
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Where a run goes: the local slots of the host, or one connected runner. The pool decides, and
//! counts the slots that are taken. A test case says nothing about places.
//!
//! A runner opens one connection for each run it can execute at the same time, so an idle
//! connection is a free slot of that runner. The pool keeps the idle connections, whatever they
//! are (`C`), and gives one away with the slot.

use std::cmp::Reverse;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The location of the local slots of the host.
pub const LOCAL: &str = "local";
/// The start of the capability of one browser engine, as `browser:firefox`: a runner states the
/// engines that it has, and a revision that needs a browser needs the engine of its test case.
pub const BROWSER_ENGINE: &str = "browser:";

/// The slots of the server as they are now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Capacity {
    /// Runs at the same time on the machine of the server.
    pub local_slots: u32,
    /// The runners with at least one open connection, by name.
    pub runners: Vec<ConnectedRunner>,
}

/// A runner with at least one open connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ConnectedRunner {
    #[schema(example = "rome-1")]
    pub name: String,
    /// The only tenant that the runner serves.
    pub tenant_id: i32,
    #[schema(example = "default")]
    pub location: String,
    /// The slots of the registry.
    pub slots: u32,
    /// Open connections that wait for a run.
    pub free: u32,
    /// Open connections with a run.
    pub busy: u32,
}

/// A runner, as the registry and its first message describe it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runner {
    pub name: String,
    /// The only tenant that the runner serves.
    pub tenant: i32,
    pub location: String,
    pub capabilities: Vec<String>,
    /// How many connections the runner may keep.
    pub slots: u32,
}

/// The local slots of the host, or one connected runner.
struct Place<C> {
    /// The name of the runner; `None` is the local slots of the host.
    runner: Option<String>,
    /// The only tenant that a runner serves; `None`: the local slots, which serve every tenant.
    tenant: Option<i32>,
    location: String,
    capabilities: Vec<String>,
    slots: u32,
    busy: u32,
    /// The connections of a runner that wait for a run, each with its number.
    idle: Vec<(u64, C)>,
    /// The connections of a runner that are counted against its slots and take no run yet.
    reserved: u32,
}

impl<C> Place<C> {
    fn free(&self) -> u32 {
        match self.runner {
            None => self.slots.saturating_sub(self.busy),
            Some(_) => u32::try_from(self.idle.len()).unwrap_or(u32::MAX),
        }
    }

    /// A runner with no connection left is no place: it comes back when it connects again.
    fn is_gone(&self) -> bool {
        self.runner.is_some() && self.idle.is_empty() && self.busy == 0 && self.reserved == 0
    }
}

/// What a run asks of its place.
#[derive(Debug, Clone, Copy)]
pub struct Need<'a> {
    pub tenant: i32,
    /// What the revision of the test case requires.
    pub capabilities: &'a [String],
    /// The location of the schedule, when it names one.
    pub location: Option<&'a str>,
}

/// Why no place can ever take a run as things are. The run is stored as failed with this code and
/// this message, which the user reads.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum NoPlace {
    #[error("No place can run this test case{}.", at(.location))]
    NoRunnerAvailable { location: Option<String> },
    #[error("{}", missing_sentence(.location, .missing))]
    CapabilityMissing { location: Option<String>, missing: Vec<String> },
}

fn at(location: &Option<String>) -> String {
    location.as_ref().map(|location| format!(" at the location \"{location}\"")).unwrap_or_default()
}

/// What a place lacks, in words: the browser engines by their names and with what to do, the
/// other capabilities as a list.
fn missing_sentence(location: &Option<String>, missing: &[String]) -> String {
    let (engines, others): (Vec<&str>, Vec<&str>) = missing.iter().map(String::as_str).partition(|capability| capability.starts_with(BROWSER_ENGINE));
    let mut sentences = Vec::new();
    if !others.is_empty() {
        sentences.push(format!("No place{} has what this test case needs: {}.", at(location), others.join(", ")));
    }
    for engine in engines {
        let name = match engine.strip_prefix(BROWSER_ENGINE).unwrap_or(engine) {
            "chromium" => "Chromium",
            "firefox" => "Firefox",
            "webkit" => "WebKit",
            other => other,
        };
        sentences.push(format!(
            "No runner of the tenant{} has the browser {name}. An administrator can add it to a runner (the container image is built with the browsers of BROWSERS, for example \"chromium firefox\"), or the test case can use another browser: its settings, Browser engine.",
            at(location)
        ));
    }
    sentences.join(" ")
}

/// What a place that states `capabilities` lacks of `needed`. A browser engine is lacking only
/// when the place states at least one engine and not this one: a place that states none could
/// not tell which engines it has, and may have any of them.
pub fn lacks(capabilities: &[String], needed: &[String]) -> Vec<String> {
    let states_engines = capabilities.iter().any(|capability| capability.starts_with(BROWSER_ENGINE));
    needed.iter().filter(|need| !capabilities.contains(need) && (states_engines || !need.starts_with(BROWSER_ENGINE))).cloned().collect()
}

impl NoPlace {
    /// The stable code of the failure.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoRunnerAvailable { .. } => "no_runner_available",
            Self::CapabilityMissing { .. } => "capability_missing",
        }
    }
}

/// The place of a run: `None` when every place that could take it is busy, and the run waits.
fn choose<C>(places: &[Place<C>], need: Need<'_>) -> Result<Option<usize>, NoPlace> {
    let location = || need.location.map(str::to_owned);
    let allowed: Vec<(usize, &Place<C>)> = places
        .iter()
        .enumerate()
        .filter(|(_, place)| place.tenant.is_none_or(|tenant| tenant == need.tenant))
        .filter(|(_, place)| need.location.is_none_or(|asked| asked == place.location))
        .collect();
    if allowed.is_empty() {
        return Err(NoPlace::NoRunnerAvailable { location: location() });
    }
    let lacks = |place: &Place<C>| lacks(&place.capabilities, need.capabilities);
    let able: Vec<(usize, &Place<C>)> = allowed.iter().copied().filter(|(_, place)| lacks(place).is_empty()).collect();
    if able.is_empty() {
        // The place that lacks least says what to install.
        let missing = allowed.iter().map(|(_, place)| lacks(place)).min_by_key(Vec::len).unwrap_or_default();
        return Err(NoPlace::CapabilityMissing { location: location(), missing });
    }
    // Most free slots; with equal numbers the local slots first, then the runners by name.
    Ok(able
        .into_iter()
        .filter(|(_, place)| place.free() > 0)
        .max_by_key(|(_, place)| (place.free(), Reverse(place.runner.as_deref())))
        .map(|(index, _)| index))
}

struct Places<C> {
    /// The local slots, when the host has some, and the runners with at least one connection.
    places: Vec<Place<C>>,
    last_connection: u64,
}

/// The places of this server and their taken slots.
pub struct RunnerPool<C> {
    inner: Arc<Mutex<Places<C>>>,
}

impl<C> Clone for RunnerPool<C> {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}

/// A connection of a runner that counts against its slots and takes no run yet. Dropping it
/// gives the slot back.
pub struct Reserved<C> {
    inner: Arc<Mutex<Places<C>>>,
    /// The name of the runner; `None` once the connection is ready.
    runner: Option<String>,
}

impl<C> Reserved<C> {
    /// The connection waits for a run from now on. The answer is its number, for
    /// [`RunnerPool::gone`].
    pub fn ready(mut self, connection: C) -> u64 {
        let runner = self.runner.take();
        let mut inner = locked(&self.inner);
        inner.last_connection += 1;
        let number = inner.last_connection;
        // A runner with a reserved connection keeps its place.
        if let Some(place) = inner.places.iter_mut().find(|place| place.runner == runner) {
            place.reserved = place.reserved.saturating_sub(1);
            place.idle.push((number, connection));
        }
        number
    }
}

impl<C> Drop for Reserved<C> {
    fn drop(&mut self) {
        let Some(runner) = self.runner.take() else {
            return;
        };
        let mut inner = locked(&self.inner);
        let Some(index) = inner.places.iter().position(|place| place.runner.as_deref() == Some(runner.as_str())) else {
            return;
        };
        inner.places[index].reserved = inner.places[index].reserved.saturating_sub(1);
        if inner.places[index].is_gone() {
            inner.places.remove(index);
        }
    }
}

/// One taken slot. Dropping it gives the slot back.
pub struct Slot<C> {
    inner: Arc<Mutex<Places<C>>>,
    /// The name of the runner; `None` is the local slots of the host.
    pub runner: Option<String>,
    /// Stored with the run, so that series of different locations never mix.
    pub location: String,
    /// The connection of the runner on which the run goes; `None` for a local slot.
    pub connection: Option<C>,
}

// A panic while the lock is held leaves the counts as they were: they are still right.
fn locked<C>(inner: &Mutex<Places<C>>) -> MutexGuard<'_, Places<C>> {
    inner.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<C> RunnerPool<C> {
    /// A pool with the local slots of the host. They serve every tenant, each with the identity
    /// of that tenant. A container has none.
    pub fn new(local_slots: u32, local_capabilities: Vec<String>) -> Self {
        let local = Place { runner: None, tenant: None, location: LOCAL.to_owned(), capabilities: local_capabilities, slots: local_slots, busy: 0, idle: Vec::new(), reserved: 0 };
        let places = if local_slots > 0 { vec![local] } else { Vec::new() };
        Self { inner: Arc::new(Mutex::new(Places { places, last_connection: 0 })) }
    }

    /// A runner opened a connection and waits for a run on it. The answer is the number of the
    /// connection, for [`RunnerPool::gone`]. The connection comes back when the runner already
    /// has as many as its slots: a runner cannot give itself more work than it was allowed.
    pub fn connected(&self, runner: Runner, connection: C) -> Result<u64, C> {
        match self.reserve(runner) {
            Some(reserved) => Ok(reserved.ready(connection)),
            None => Err(connection),
        }
    }

    /// A runner opened a connection that counts against its slots from now on, and takes a run
    /// only after [`Reserved::ready`]. `None`: the runner already has as many connections as its
    /// slots.
    pub fn reserve(&self, runner: Runner) -> Option<Reserved<C>> {
        let mut inner = locked(&self.inner);
        let known = inner.places.iter().position(|place| place.runner.as_deref() == Some(runner.name.as_str()));
        let index = known.unwrap_or_else(|| {
            inner.places.push(Place { runner: Some(runner.name.clone()), tenant: None, location: String::new(), capabilities: Vec::new(), slots: 0, busy: 0, idle: Vec::new(), reserved: 0 });
            inner.places.len() - 1
        });
        let place = &mut inner.places[index];
        // What the registry says now holds for the runs that follow.
        (place.tenant, place.location, place.capabilities, place.slots) = (Some(runner.tenant), runner.location, runner.capabilities, runner.slots);
        if place.free() + place.busy + place.reserved >= place.slots {
            if place.is_gone() {
                inner.places.remove(index);
            }
            return None;
        }
        place.reserved += 1;
        Some(Reserved { inner: Arc::clone(&self.inner), runner: Some(runner.name) })
    }

    /// An idle connection ended. `None`: a run took it in the meantime.
    pub fn gone(&self, number: u64) -> Option<C> {
        let mut inner = locked(&self.inner);
        let (index, at) = inner.places.iter().enumerate().find_map(|(index, place)| Some((index, place.idle.iter().position(|(idle, _)| *idle == number)?)))?;
        let (_, connection) = inner.places[index].idle.remove(at);
        if inner.places[index].is_gone() {
            inner.places.remove(index);
        }
        Some(connection)
    }

    /// The free slots of all the places.
    #[cfg(test)]
    pub fn free(&self) -> u32 {
        locked(&self.inner).places.iter().map(Place::free).sum()
    }

    /// The slots of the places as they are now. Nothing is taken or given back.
    pub fn capacity(&self) -> Capacity {
        let inner = locked(&self.inner);
        let local_slots = inner.places.iter().filter(|place| place.runner.is_none()).map(|place| place.slots).sum();
        let mut runners: Vec<ConnectedRunner> = inner
            .places
            .iter()
            .filter_map(|place| {
                Some(ConnectedRunner { name: place.runner.clone()?, tenant_id: place.tenant?, location: place.location.clone(), slots: place.slots, free: place.free(), busy: place.busy })
            })
            .collect();
        drop(inner);
        runners.sort_by(|a, b| a.name.cmp(&b.name));
        Capacity { local_slots, runners }
    }

    /// Takes a slot for a run. `Ok(None)`: every place that could take the run is busy.
    pub fn take(&self, need: Need<'_>) -> Result<Option<Slot<C>>, NoPlace> {
        let mut inner = locked(&self.inner);
        let Some(index) = choose(&inner.places, need)? else {
            return Ok(None);
        };
        let place = &mut inner.places[index];
        place.busy += 1;
        // The connection that waited longest.
        let connection = if place.runner.is_some() { Some(place.idle.remove(0).1) } else { None };
        Ok(Some(Slot { inner: Arc::clone(&self.inner), runner: place.runner.clone(), location: place.location.clone(), connection }))
    }
}

impl<C> Drop for Slot<C> {
    fn drop(&mut self) {
        let mut inner = locked(&self.inner);
        let Some(index) = inner.places.iter().position(|place| place.runner == self.runner) else {
            return;
        };
        let place = &mut inner.places[index];
        place.busy = place.busy.saturating_sub(1);
        if place.is_gone() {
            inner.places.remove(index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn browser() -> Vec<String> {
        vec!["browser".to_owned()]
    }

    fn runner(name: &str, tenant: i32, location: &str, slots: u32) -> Runner {
        Runner { name: name.to_owned(), tenant, location: location.to_owned(), capabilities: browser(), slots }
    }

    /// A pool whose runners have all their connections open.
    fn pool(local_slots: u32, runners: Vec<Runner>) -> RunnerPool<()> {
        let pool = RunnerPool::new(local_slots, browser());
        for runner in runners {
            for _ in 0..runner.slots {
                pool.connected(runner.clone(), ()).unwrap();
            }
        }
        pool
    }

    const ANY: Need<'static> = Need { tenant: 1, capabilities: &[], location: None };

    #[test]
    fn a_host_without_runners_runs_everything_locally_and_makes_the_rest_wait() {
        let pool = pool(2, Vec::new());
        let first = pool.take(ANY).unwrap().unwrap();
        let second = pool.take(Need { tenant: 2, ..ANY }).unwrap().unwrap();
        assert_eq!((first.runner.as_deref(), first.location.as_str(), first.connection), (None, LOCAL, None));
        // Both slots are taken: the third run waits, it does not fail.
        assert!(pool.take(ANY).unwrap().is_none());
        drop(second);
        assert!(pool.take(ANY).unwrap().is_some());
    }

    #[test]
    fn the_run_goes_to_the_place_with_most_free_slots_then_local_then_by_name() {
        let pool = pool(2, vec![runner("b", 1, "default", 2), runner("a", 1, "default", 2), runner("big", 1, "default", 3)]);
        let order: Vec<Slot<()>> = (0..5).map(|_| pool.take(ANY).unwrap().unwrap()).collect();
        let names: Vec<Option<&str>> = order.iter().map(|slot| slot.runner.as_deref()).collect();
        // "big" has 3 free slots; after it all have 2: the local slots first, then the runners by name.
        assert_eq!(names, [Some("big"), None, Some("a"), Some("b"), Some("big")]);
        assert!(order[0].connection.is_some());
    }

    #[test]
    fn a_runner_serves_its_tenant_only() {
        let both = pool(0, vec![runner("of-7", 7, "default", 1), runner("of-1", 1, "default", 1)]);
        assert_eq!(both.take(Need { tenant: 1, ..ANY }).unwrap().unwrap().runner.as_deref(), Some("of-1"));
        let one = pool(0, vec![runner("of-7", 7, "default", 1)]);
        let refused = one.take(Need { tenant: 1, ..ANY }).err().unwrap();
        assert_eq!((refused.code(), refused.to_string().as_str()), ("no_runner_available", "No place can run this test case."));
        assert!(one.take(Need { tenant: 7, ..ANY }).unwrap().is_some());
    }

    #[test]
    fn a_location_keeps_only_the_places_with_that_label() {
        let pool = pool(2, vec![runner("rome", 1, "rome", 1)]);
        let rome = Need { location: Some("rome"), ..ANY };
        let slot = pool.take(rome).unwrap().unwrap();
        assert_eq!((slot.runner.as_deref(), slot.location.as_str()), (Some("rome"), "rome"));
        // The only place of the location is busy: the run waits, it does not go elsewhere.
        assert!(pool.take(rome).unwrap().is_none());
        let refused = pool.take(Need { location: Some("oslo"), ..ANY }).err().unwrap();
        assert_eq!(refused.to_string(), "No place can run this test case at the location \"oslo\".");
    }

    #[test]
    fn a_place_without_a_required_capability_is_not_chosen() {
        let desktop = ["browser".to_owned(), "desktop".to_owned()];
        let need = Need { capabilities: &desktop, ..ANY };
        let with_desktop = pool(2, vec![Runner { capabilities: desktop.to_vec(), ..runner("desk", 1, "default", 1) }]);
        assert_eq!(with_desktop.take(need).unwrap().unwrap().runner.as_deref(), Some("desk"));

        let refused = pool(2, Vec::new()).take(need).err().unwrap();
        assert_eq!(refused.code(), "capability_missing");
        assert_eq!(refused.to_string(), "No place has what this test case needs: desktop.");
        // A container has no local slots, and without a runner it has no place.
        assert_eq!(pool(0, Vec::new()).take(ANY).err().unwrap().code(), "no_runner_available");
    }

    fn texts(capabilities: &[&str]) -> Vec<String> {
        capabilities.iter().map(|capability| (*capability).to_owned()).collect()
    }

    #[test]
    fn an_engine_is_lacking_only_where_the_place_states_other_engines() {
        let firefox = texts(&["browser", "browser:firefox"]);
        // The place states the engine: nothing lacks.
        assert!(lacks(&texts(&["browser", "network", "browser:chromium", "browser:firefox"]), &firefox).is_empty());
        // The place states its engines, and not this one.
        assert_eq!(lacks(&texts(&["browser", "browser:chromium"]), &firefox), ["browser:firefox"]);
        // The place states no engine: it could not tell, so it is not lacking.
        assert!(lacks(&texts(&["browser", "network", "filesystem"]), &firefox).is_empty());
        // Any other capability lacks whenever the place does not state it.
        assert_eq!(lacks(&texts(&["network"]), &firefox), ["browser"]);
    }

    #[test]
    fn a_missing_engine_is_named_with_what_to_do() {
        let firefox = texts(&["browser", "browser:firefox"]);
        let chromium_only = pool(0, vec![Runner { capabilities: texts(&["browser", "browser:chromium"]), ..runner("rome-1", 1, "rome", 1) }]);
        let refused = chromium_only.take(Need { capabilities: &firefox, location: Some("rome"), ..ANY }).err().unwrap();
        assert_eq!(refused.code(), "capability_missing");
        assert_eq!(
            refused.to_string(),
            "No runner of the tenant at the location \"rome\" has the browser Firefox. An administrator can add it to a runner (the container image is built with the browsers of BROWSERS, for example \"chromium firefox\"), or the test case can use another browser: its settings, Browser engine."
        );
        // A runner that states no engine takes the run.
        let unknown = pool(0, vec![runner("oslo-1", 1, "oslo", 1)]);
        assert!(unknown.take(Need { capabilities: &firefox, ..ANY }).unwrap().is_some());

        let both = NoPlace::CapabilityMissing { location: None, missing: texts(&["desktop", "browser:webkit"]) }.to_string();
        assert!(both.starts_with("No place has what this test case needs: desktop. No runner of the tenant has the browser WebKit. "), "{both}");
    }

    #[test]
    fn a_runner_is_a_place_while_it_has_a_connection_and_never_more_than_its_slots() {
        let pool: RunnerPool<&str> = RunnerPool::new(0, browser());
        let first = pool.connected(runner("r", 1, "default", 2), "first").unwrap();
        pool.connected(runner("r", 1, "default", 2), "second").unwrap();
        assert_eq!(pool.connected(runner("r", 1, "default", 2), "third"), Err("third"));

        // The connection that waited longest takes the run; a busy slot still counts.
        let slot = pool.take(ANY).unwrap().unwrap();
        assert_eq!(slot.connection, Some("first"));
        assert_eq!(pool.gone(first), None);
        assert_eq!(pool.connected(runner("r", 1, "default", 2), "third"), Err("third"));

        // Both connections are taken: the runner is busy, so the next run waits.
        let slot_of_second = pool.take(ANY).unwrap().unwrap();
        assert!(pool.take(ANY).unwrap().is_none());
        drop(slot_of_second);
        drop(slot);
        // No connection is left: the runner is no place any more.
        assert_eq!(pool.take(ANY).err().unwrap().code(), "no_runner_available");

        let again = pool.connected(runner("r", 1, "rome", 1), "again").unwrap();
        assert_eq!(pool.gone(again), Some("again"));
        assert_eq!(pool.take(ANY).err().unwrap().code(), "no_runner_available");
    }

    #[test]
    fn a_reserved_connection_counts_against_the_slots_and_takes_a_run_only_when_it_is_ready() {
        let pool: RunnerPool<&str> = RunnerPool::new(0, browser());
        let reserved = pool.reserve(runner("r", 1, "default", 2)).unwrap();
        pool.connected(runner("r", 1, "default", 2), "first").unwrap();
        assert!(pool.reserve(runner("r", 1, "default", 2)).is_none());
        assert_eq!(pool.connected(runner("r", 1, "default", 2), "third"), Err("third"));

        // The reserved connection is no free slot: the second run waits for it.
        let first = pool.take(ANY).unwrap().unwrap();
        assert_eq!(first.connection, Some("first"));
        assert!(pool.take(ANY).unwrap().is_none());
        let number = reserved.ready("second");
        assert_eq!(pool.take(ANY).unwrap().unwrap().connection, Some("second"));
        assert_eq!(pool.gone(number), None);
        drop(first);

        // A reservation that is given up gives its slot back, and a runner with nothing else is
        // no place.
        let given_up = pool.reserve(runner("r", 1, "default", 1)).unwrap();
        assert!(pool.reserve(runner("r", 1, "default", 1)).is_none());
        assert_eq!(pool.capacity().runners.len(), 1);
        drop(given_up);
        assert_eq!(pool.capacity(), Capacity::default());
        assert!(pool.reserve(runner("r", 1, "default", 1)).is_some());
    }

    #[test]
    fn the_capacity_counts_the_free_and_busy_slots_of_each_place_and_takes_none() {
        let pool = pool(2, vec![runner("b", 7, "rome", 2), runner("a", 1, "default", 3)]);
        pool.connected(runner("c", 1, "oslo", 2), ()).unwrap();
        let slot = pool.take(Need { tenant: 7, location: Some("rome"), ..ANY }).unwrap().unwrap();
        let capacity = pool.capacity();
        let connected = |name: &str, tenant_id, location: &str, slots, free, busy| ConnectedRunner { name: name.to_owned(), tenant_id, location: location.to_owned(), slots, free, busy };
        assert_eq!(
            capacity,
            Capacity { local_slots: 2, runners: vec![connected("a", 1, "default", 3, 3, 0), connected("b", 7, "rome", 2, 1, 1), connected("c", 1, "oslo", 2, 1, 0)] }
        );
        // Asking twice changes nothing.
        assert_eq!((pool.capacity(), pool.free()), (capacity, 2 + 3 + 1 + 1));
        drop(slot);
        // A container has no local slots, and without runners nothing at all.
        assert_eq!(RunnerPool::<()>::new(0, Vec::new()).capacity(), Capacity::default());
    }
}
