//! On-demand observations. The sampler does not own or change executor slots.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use chrono::Utc;
use futures_util::{StreamExt, stream};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::{RemoteExecutors, Route, Stage, Target, link, wire};
use crate::daemon::workers::MAX_WORKERS;
use crate::domain::runtime::{
    WorkspaceResourceScope, WorkspaceRuntimeBackend, WorkspaceRuntimeResources,
    WorkspaceRuntimeState,
};

const VIEW_BUDGET: Duration = Duration::from_secs(2);
const INTERVAL: Duration = Duration::from_secs(1);
const KEEP_BASELINE: Duration = Duration::from_secs(12);
const MAX_ACTIVE_WORKERS: usize = 4;
const MAX_IDLE_ATTEMPTS: usize = 512;

type Observations = HashMap<String, WorkspaceRuntimeResources>;
type WorkerGroups = BTreeMap<Uuid, BTreeMap<String, Vec<wire::Attempt>>>;
type AliasBatch = (String, Vec<wire::Attempt>);

impl RemoteExecutors {
    pub(in crate::daemon) async fn observe_resources(
        &self,
        targets: &[(String, Route)],
    ) -> Observations {
        if !self.enabled() {
            return Observations::new();
        }
        let mut groups = WorkerGroups::new();
        for (workspace, route) in targets {
            let Some(attempt) = route
                .attempt
                .filter(|attempt| attempt.stage == Stage::Registered)
            else {
                continue;
            };
            let Ok(target) = Target::new(&self.0, workspace, &route.placement) else {
                continue;
            };
            let exact = target.wire_attempt(attempt);
            groups
                .entry(exact.worker)
                .or_default()
                .entry(target.alias)
                .or_default()
                .push(exact);
        }

        self.0
            .resources
            .observe(groups, |worker, alias, attempts| async move {
                match link::request(&alias, worker, wire::Action::ObserveResources { attempts })
                    .await
                {
                    Ok(wire::Response::ResourcesObserved { readings }) => readings,
                    _ => Vec::new(),
                }
            })
            .await
    }
}

#[derive(Default)]
pub(super) struct Sampler(Mutex<Cache>);

#[derive(Default)]
struct Cache {
    workers: HashSet<Uuid>,
    attempts: HashMap<wire::Attempt, CachedAttempt>,
    worker_turns: VecDeque<Uuid>,
    alias_turns: VecDeque<(Uuid, String)>,
}

#[derive(Default)]
struct CachedAttempt {
    views: usize,
    requested_at: Option<Instant>,
    received: Option<Received>,
}

struct Received {
    at: Instant,
    reading: wire::ResourceReading,
    resources: WorkspaceRuntimeResources,
}

struct Flight<'a> {
    sampler: &'a Sampler,
    worker: Uuid,
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        self.sampler.cache().workers.remove(&self.worker);
    }
}

/// Keep one shared entry for each requested attempt while the view is alive.
/// Another view may still refresh or invalidate the same observation.
struct View<'a> {
    sampler: &'a Sampler,
    targets: Vec<wire::Attempt>,
}

impl View<'_> {
    fn snapshot(&self, started_at: Instant) -> Observations {
        let cache = self.sampler.cache();
        let now = Instant::now();
        // A reply collected during this view can be used until its deadline.
        // Older readings must still be fresh, even after waiting for other
        // Workers. The shared entry also reflects any intervening failure.
        self.targets
            .iter()
            .filter_map(|attempt| {
                let received = cache.attempts[attempt].received.as_ref()?;
                (received.at > started_at || now.duration_since(received.at) < INTERVAL)
                    .then(|| (attempt.workspace.to_string(), received.resources.clone()))
            })
            .collect()
    }
}

impl Drop for View<'_> {
    fn drop(&mut self) {
        self.sampler.cache().release_view(&self.targets);
    }
}

impl Sampler {
    fn cache(&self) -> MutexGuard<'_, Cache> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn observe<F>(
        &self,
        groups: WorkerGroups,
        read: impl Fn(Uuid, String, Vec<wire::Attempt>) -> F,
    ) -> Observations
    where
        F: Future<Output = Vec<wire::ResourceReading>>,
    {
        let view = self.open_view(
            groups
                .values()
                .flat_map(|aliases| aliases.values().flatten())
                .copied()
                .collect(),
        );
        let mut workers = groups
            .into_iter()
            .map(|(worker, aliases)| (worker, aliases.into_iter().collect::<Vec<_>>()))
            .collect::<Vec<_>>();
        {
            let cache = self.cache();
            for (worker, aliases) in &mut workers {
                aliases.sort_by_cached_key(|(alias, _)| {
                    cache
                        .alias_turns
                        .iter()
                        .position(|(id, name)| *id == *worker && name == alias)
                });
            }
            workers.sort_by_cached_key(|(worker, _)| {
                cache.worker_turns.iter().position(|id| id == worker)
            });
        }
        let started_at = Instant::now();
        let deadline = started_at + VIEW_BUDGET;
        let started_workers = AtomicUsize::new(0);
        let mut pending = stream::iter(workers)
            .map(|(worker, aliases)| {
                self.refresh_worker(worker, aliases, deadline, &started_workers, &read)
            })
            .buffer_unordered(MAX_ACTIVE_WORKERS);
        while let Ok(Some(())) = timeout_at(deadline, pending.next()).await {}
        drop(pending);
        view.snapshot(started_at)
    }

    fn open_view(&self, targets: Vec<wire::Attempt>) -> View<'_> {
        let mut cache = self.cache();
        for attempt in &targets {
            cache.attempts.entry(*attempt).or_default().views += 1;
        }
        View {
            sampler: self,
            targets,
        }
    }

    async fn refresh_worker<F>(
        &self,
        worker: Uuid,
        aliases: Vec<AliasBatch>,
        deadline: Instant,
        started_workers: &AtomicUsize,
        read: &impl Fn(Uuid, String, Vec<wire::Attempt>) -> F,
    ) where
        F: Future<Output = Vec<wire::ResourceReading>>,
    {
        let Some(_flight) = self.claim_worker(worker) else {
            return;
        };
        let mut first_batch = true;
        for (alias, attempts) in aliases {
            if Instant::now() >= deadline {
                break;
            }
            let selected = self.admit_batch(attempts);
            if selected.is_empty() {
                continue;
            }
            // Only the first wave gets the front of the view's budget, and
            // only its first probe gets the front of that Worker's time.
            // Later probes may run, but don't lose their turn on spare time.
            if std::mem::take(&mut first_batch)
                && started_workers.fetch_add(1, Ordering::Relaxed) < MAX_ACTIVE_WORKERS
            {
                self.cache().record_front_turn(worker, &alias);
            }
            let reply = read(worker, alias, selected.clone()).await;
            self.finish(selected, reply);
        }
    }

    fn claim_worker(&self, worker: Uuid) -> Option<Flight<'_>> {
        let mut cache = self.cache();
        if cache.workers.len() >= MAX_ACTIVE_WORKERS || !cache.workers.insert(worker) {
            return None;
        }
        Some(Flight {
            sampler: self,
            worker,
        })
    }

    fn admit_batch(&self, mut attempts: Vec<wire::Attempt>) -> Vec<wire::Attempt> {
        let mut cache = self.cache();
        let now = Instant::now();
        attempts.retain(|attempt| {
            let entry = &cache.attempts[attempt];
            if let Some(received) = &entry.received
                && now.duration_since(received.at) < INTERVAL
            {
                return false;
            }
            entry
                .requested_at
                .is_none_or(|at| now.duration_since(at) >= INTERVAL)
        });
        // Prefer attempts that were not yet checked if a Worker has more than
        // one batch of workspaces. This lets repeated overviews cover them all.
        attempts.sort_by_key(|attempt| cache.attempts[attempt].requested_at);
        attempts.truncate(wire::MAX_RESOURCE_ATTEMPTS);
        for attempt in &attempts {
            cache.active_attempt(attempt).requested_at = Some(now);
        }
        attempts
    }

    fn finish(&self, selected: Vec<wire::Attempt>, readings: Vec<wire::ResourceReading>) {
        let mut received = HashMap::new();
        for reading in readings {
            if selected.contains(&reading.attempt) {
                received
                    .entry(reading.attempt)
                    .and_modify(|value| *value = None)
                    .or_insert(Some(reading));
            }
        }
        let mut cache = self.cache();
        let now = Instant::now();
        for attempt in selected {
            let entry = cache.active_attempt(&attempt);
            let previous = entry.received.take();
            let Some(reading) = received.remove(&attempt).flatten() else {
                continue;
            };
            let baseline = previous.filter(|old| now.duration_since(old.at) < KEEP_BASELINE);
            entry.received = Some(Received {
                at: now,
                reading,
                resources: project(reading, baseline.map(|old| old.reading)),
            });
        }
    }
}

impl Cache {
    fn active_attempt(&mut self, attempt: &wire::Attempt) -> &mut CachedAttempt {
        self.attempts
            .get_mut(attempt)
            .expect("view pins the attempt")
    }

    fn record_front_turn(&mut self, worker: Uuid, alias: &str) {
        move_to_back(&mut self.worker_turns, worker);
        move_to_back(&mut self.alias_turns, (worker, alias.to_owned()));
    }

    fn release_view(&mut self, targets: &[wire::Attempt]) {
        for attempt in targets {
            self.active_attempt(attempt).views -= 1;
        }
        let now = Instant::now();
        self.attempts.retain(|_, entry| {
            entry.views != 0
                || entry
                    .requested_at
                    .is_some_and(|at| now.duration_since(at) < KEEP_BASELINE)
        });
        if self.attempts.len() <= MAX_IDLE_ATTEMPTS {
            return;
        }
        // A view owns its observations until publication, even if it is
        // larger than the cache used between views.
        let mut idle = self
            .attempts
            .iter()
            .filter(|(_, entry)| entry.views == 0)
            .map(|(attempt, entry)| (*attempt, entry.requested_at))
            .collect::<Vec<_>>();
        if idle.len() > MAX_IDLE_ATTEMPTS {
            let excess = idle.len() - MAX_IDLE_ATTEMPTS;
            idle.sort_unstable_by_key(|(_, requested_at)| *requested_at);
            for (attempt, _) in idle.into_iter().take(excess) {
                self.attempts.remove(&attempt);
            }
        }
    }
}

fn move_to_back<T: Eq>(turns: &mut VecDeque<T>, key: T) {
    if let Some(index) = turns.iter().position(|entry| entry == &key) {
        turns.remove(index);
    } else if turns.len() == MAX_WORKERS {
        // Bound history even if configured routes are renamed or replaced.
        turns.pop_front();
    }
    turns.push_back(key);
}

fn project(
    reading: wire::ResourceReading,
    previous: Option<wire::ResourceReading>,
) -> WorkspaceRuntimeResources {
    let cpu_percent = previous.and_then(|previous| {
        if previous.identity != reading.identity || previous.attempt != reading.attempt {
            return None;
        }
        let elapsed = reading
            .monotonic_usec
            .checked_sub(previous.monotonic_usec)?;
        let cpu = reading.cpu_usec?.checked_sub(previous.cpu_usec?)?;
        (elapsed > 0).then(|| cpu as f64 / elapsed as f64 * 100.0)
    });
    WorkspaceRuntimeResources {
        backend: WorkspaceRuntimeBackend::ExecServer,
        state: WorkspaceRuntimeState::Running,
        scope: WorkspaceResourceScope::CgroupV2,
        process_id: None,
        process_count: reading.processes,
        task_count: reading.tasks,
        resident_memory_bytes: None,
        memory_current_bytes: reading.memory_bytes,
        cpu_percent,
        cpu_usage_usec: reading.cpu_usec,
        cgroup_unit: None,
        events: None,
        sampled_at_ms: Some(Utc::now().timestamp_millis()),
    }
}

#[cfg(test)]
mod tests;
