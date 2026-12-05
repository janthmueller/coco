use std::num::NonZeroU32;

use tokio::sync::Notify;
use tokio::time::sleep;

use super::*;

fn attempt(worker: Uuid) -> wire::Attempt {
    wire::Attempt {
        worker,
        coordinator: Uuid::new_v4(),
        workspace: Uuid::new_v4(),
        generation: NonZeroU32::MIN,
        ticket: Uuid::new_v4(),
    }
}

fn reading(attempt: wire::Attempt, usec: u64, cpu: u64, memory: u64) -> wire::ResourceReading {
    wire::ResourceReading {
        attempt,
        identity: [1, 2],
        monotonic_usec: usec,
        memory_bytes: Some(memory),
        processes: Some(2),
        tasks: Some(5),
        cpu_usec: Some(cpu),
    }
}

fn groups(attempts: impl IntoIterator<Item = wire::Attempt>) -> WorkerGroups {
    groups_with_aliases(attempts.into_iter().map(|attempt| ("fixture", attempt)))
}

fn groups_with_aliases<'a>(
    attempts: impl IntoIterator<Item = (&'a str, wire::Attempt)>,
) -> WorkerGroups {
    let mut groups = WorkerGroups::new();
    for (alias, attempt) in attempts {
        groups
            .entry(attempt.worker)
            .or_default()
            .entry(alias.into())
            .or_default()
            .push(attempt);
    }
    groups
}

fn expire(sampler: &Sampler) {
    for entry in sampler.cache().attempts.values_mut() {
        if let Some(requested_at) = &mut entry.requested_at {
            *requested_at -= INTERVAL;
        }
        if let Some(received) = &mut entry.received {
            received.at -= INTERVAL;
        }
    }
}

#[tokio::test]
async fn worker_resource_batches_bind_values_and_cpu_baselines_to_each_attempt() {
    let sampler = Sampler::default();
    let worker = Uuid::new_v4();
    let a = attempt(worker);
    let b = attempt(worker);
    let first = sampler
        .observe(groups([a, b]), |_, _, selected| async move {
            assert_eq!(selected, vec![a, b]);
            vec![
                reading(b, 10_000_000, 900_000, 200),
                reading(a, 10_000_000, 1_000_000, 100),
            ]
        })
        .await;
    let a_key = a.workspace.to_string();
    let b_key = b.workspace.to_string();
    assert_eq!(first[&a_key].memory_current_bytes, Some(100));
    assert_eq!(first[&b_key].memory_current_bytes, Some(200));
    assert_eq!(first[&a_key].cpu_percent, None);

    let fresh = sampler
        .observe(groups([a, b]), |_, _, _| async {
            panic!("a fresh view must reuse the bounded observation")
        })
        .await;
    assert_eq!(fresh, first);
    expire(&sampler);

    let replaced = wire::Attempt {
        generation: a.generation.checked_add(1).unwrap(),
        ticket: Uuid::new_v4(),
        ..a
    };
    let after_reconnect = sampler
        .observe(groups([replaced, b]), |_, _, _| async move {
            vec![
                reading(a, 11_000_000, 1_000_000, 999),
                reading(b, 11_000_000, 1_400_000, 201),
            ]
        })
        .await;
    assert!(
        !after_reconnect.contains_key(&a_key),
        "a late reply cannot describe a replacement"
    );
    assert_eq!(after_reconnect[&b_key].memory_current_bytes, Some(201));
    assert_eq!(after_reconnect[&b_key].cpu_percent, Some(50.0));
    expire(&sampler);

    let recovered = sampler
        .observe(groups([replaced, b]), |_, _, _| async move {
            vec![
                reading(replaced, 12_000_000, 10, 300),
                reading(b, 12_000_000, 1_400_000, 202),
            ]
        })
        .await;
    assert_eq!(recovered[&a_key].memory_current_bytes, Some(300));
    assert_eq!(recovered[&a_key].cpu_percent, None);
    assert_eq!(recovered[&b_key].cpu_percent, Some(0.0));
    expire(&sampler);

    let unavailable = sampler
        .observe(groups([replaced, b]), |_, _, _| async { Vec::new() })
        .await;
    assert!(unavailable.is_empty());
    let retry = sampler
        .observe(groups([replaced, b]), |_, _, _| async {
            panic!("a missing reply must not immediately launch another SSH request")
        })
        .await;
    assert!(retry.is_empty());
}

#[tokio::test]
async fn reused_readings_expire_while_waiting_for_another_attempt_on_the_same_worker() {
    let sampler = Sampler::default();
    let worker = Uuid::new_v4();
    let cached = attempt(worker);
    let slow = attempt(worker);
    let first = sampler
        .observe(groups([cached]), |_, _, _| async {
            vec![reading(cached, 1_000_000, 10, 100)]
        })
        .await;
    assert!(first.contains_key(&cached.workspace.to_string()));

    let release = &Notify::new();
    let view = sampler.observe(groups([cached, slow]), |_, _, selected| async move {
        assert_eq!(selected, vec![slow]);
        release.notified().await;
        vec![reading(slow, 2_000_000, 20, 200)]
    });
    tokio::pin!(view);
    assert!(futures_util::poll!(&mut view).is_pending());

    expire(&sampler);
    release.notify_one();
    let observations = view.await;
    assert!(!observations.contains_key(&cached.workspace.to_string()));
    assert_eq!(
        observations[&slow.workspace.to_string()].memory_current_bytes,
        Some(200)
    );
}

#[tokio::test]
async fn a_failed_refresh_invalidates_a_reading_while_the_view_waits_for_another_worker() {
    let sampler = Sampler::default();
    let early = attempt(Uuid::new_v4());
    let slow = attempt(Uuid::new_v4());
    let release = &Notify::new();
    let view = sampler.observe(groups([early, slow]), |worker, _, selected| async move {
        if worker == early.worker {
            assert_eq!(selected, vec![early]);
            return vec![reading(early, 1_000_000, 10, 100)];
        }
        assert_eq!(selected, vec![slow]);
        release.notified().await;
        vec![reading(slow, 2_000_000, 20, 200)]
    });
    tokio::pin!(view);
    assert!(futures_util::poll!(&mut view).is_pending());
    assert!(sampler.cache().attempts[&early].received.is_some());

    expire(&sampler);
    let failed = sampler
        .observe(groups([early]), |_, _, selected| async move {
            assert_eq!(selected, vec![early]);
            Vec::new()
        })
        .await;
    assert!(failed.is_empty());
    assert!(sampler.cache().attempts[&early].received.is_none());

    release.notify_one();
    let observations = view.await;
    assert!(!observations.contains_key(&early.workspace.to_string()));
    assert_eq!(
        observations[&slow.workspace.to_string()].memory_current_bytes,
        Some(200)
    );
}

#[tokio::test]
async fn both_aliases_of_one_worker_are_read_serially_in_the_same_view() {
    let sampler = Sampler::default();
    let worker = Uuid::new_v4();
    let a = attempt(worker);
    let b = attempt(worker);
    let release = &Notify::new();
    let view = sampler.observe(
        groups_with_aliases([("a", a), ("b", b)]),
        |selected_worker, alias, selected| async move {
            assert_eq!(selected_worker, worker);
            match alias.as_str() {
                "a" => {
                    assert_eq!(selected, vec![a]);
                    release.notified().await;
                    vec![reading(a, 1_000_000, 10, 100)]
                }
                "b" => {
                    assert_eq!(selected, vec![b]);
                    vec![reading(b, 2_000_000, 20, 200)]
                }
                _ => panic!("unexpected alias"),
            }
        },
    );
    tokio::pin!(view);
    assert!(futures_util::poll!(&mut view).is_pending());
    {
        let cache = sampler.cache();
        assert!(cache.attempts[&a].requested_at.is_some());
        assert!(cache.attempts[&b].requested_at.is_none());
    }
    let overlapping = sampler
        .observe(groups_with_aliases([("b", b)]), |_, _, _| async {
            panic!("another view must not start a parallel call to the same worker")
        })
        .await;
    assert!(overlapping.is_empty());

    release.notify_one();
    let observations = view.await;
    assert_eq!(
        observations[&a.workspace.to_string()].memory_current_bytes,
        Some(100)
    );
    assert_eq!(
        observations[&b.workspace.to_string()].memory_current_bytes,
        Some(200)
    );
}

#[tokio::test(start_paused = true)]
async fn healthy_aliases_take_turns_when_only_one_can_finish_per_view() {
    let sampler = Sampler::default();
    let worker = Uuid::new_v4();
    let a = attempt(worker);
    let b = attempt(worker);

    for expected in [a, b, a, b] {
        let observations = sampler
            .observe(
                groups_with_aliases([("a", a), ("b", b)]),
                |_, alias, selected| async move {
                    let attempt = match alias.as_str() {
                        "a" => a,
                        "b" => b,
                        _ => panic!("unexpected alias"),
                    };
                    assert_eq!(selected, [attempt]);
                    sleep(Duration::from_millis(1200)).await;
                    vec![reading(attempt, 1_000_000, 10, 100)]
                },
            )
            .await;

        assert_eq!(observations.len(), 1);
        assert!(observations.contains_key(&expected.workspace.to_string()));
        sleep(INTERVAL).await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_alias_does_not_keep_the_first_turn() {
    let sampler = Sampler::default();
    let worker = Uuid::new_v4();
    let unreachable = attempt(worker);
    let healthy = attempt(worker);

    for expected_healthy in [false, true, false, true] {
        let observations = sampler
            .observe(
                groups_with_aliases([("a", unreachable), ("b", healthy)]),
                |_, alias, selected| async move {
                    if alias == "a" {
                        assert_eq!(selected, [unreachable]);
                        return std::future::pending().await;
                    }
                    assert_eq!(alias, "b");
                    assert_eq!(selected, [healthy]);
                    sleep(Duration::from_millis(1200)).await;
                    vec![reading(healthy, 1_000_000, 10, 100)]
                },
            )
            .await;

        assert_eq!(observations.len(), usize::from(expected_healthy));
        assert_eq!(
            observations.contains_key(&healthy.workspace.to_string()),
            expected_healthy
        );
        sleep(INTERVAL).await;
    }
}

#[tokio::test(start_paused = true)]
async fn late_workers_get_early_slots_in_the_next_view() {
    let sampler = Sampler::default();
    let attempts = (1..=MAX_ACTIVE_WORKERS * 2)
        .map(|index| attempt(Uuid::from_u128(index as u128)))
        .collect::<Vec<_>>();
    let (a, b) = attempts.split_at(MAX_ACTIVE_WORKERS);

    for expected in [a, b, a] {
        let observations = sampler
            .observe(
                groups(attempts.iter().copied()),
                |_, _, selected| async move {
                    sleep(Duration::from_millis(1200)).await;
                    vec![reading(selected[0], 1_000_000, 10, 100)]
                },
            )
            .await;

        assert_eq!(observations.len(), MAX_ACTIVE_WORKERS);
        assert!(
            expected
                .iter()
                .all(|attempt| observations.contains_key(&attempt.workspace.to_string()))
        );
        sleep(INTERVAL).await;
    }
}

#[tokio::test]
async fn a_large_view_retains_readings_without_growing_the_idle_cache() {
    let sampler = Sampler::default();
    let attempts = std::iter::repeat_with(Uuid::new_v4)
        .flat_map(|worker| (0..wire::MAX_RESOURCE_ATTEMPTS).map(move |_| attempt(worker)))
        .take(MAX_IDLE_ATTEMPTS + 1)
        .collect::<Vec<_>>();
    let observations = sampler
        .observe(
            groups(attempts.iter().copied()),
            |worker, _, selected| async move {
                assert!(selected.len() <= wire::MAX_RESOURCE_ATTEMPTS);
                selected
                    .into_iter()
                    .map(|attempt| {
                        assert_eq!(attempt.worker, worker);
                        reading(attempt, 1_000_000, 10, 100)
                    })
                    .collect()
            },
        )
        .await;

    assert_eq!(observations.len(), attempts.len());
    assert!(attempts.iter().all(|attempt| {
        observations
            .get(&attempt.workspace.to_string())
            .is_some_and(|sample| sample.memory_current_bytes == Some(100))
    }));
    let cache = sampler.cache();
    assert_eq!(cache.attempts.len(), MAX_IDLE_ATTEMPTS);
    assert!(cache.attempts.values().all(|entry| entry.views == 0));
}

#[tokio::test]
async fn cancelling_a_view_releases_its_worker_and_discards_unrequested_entries() {
    let sampler = Sampler::default();
    let worker = Uuid::new_v4();
    let a = attempt(worker);
    let b = attempt(worker);
    let mut view = Box::pin(
        sampler.observe(groups_with_aliases([("a", a), ("b", b)]), |_, _, _| {
            std::future::pending()
        }),
    );
    assert!(futures_util::poll!(&mut view).is_pending());
    {
        let cache = sampler.cache();
        assert!(cache.workers.contains(&worker));
        assert_eq!(cache.attempts[&a].views, 1);
        assert_eq!(cache.attempts[&b].views, 1);
    }

    drop(view);
    let cache = sampler.cache();
    assert!(cache.workers.is_empty());
    assert_eq!(cache.attempts[&a].views, 0);
    assert!(!cache.attempts.contains_key(&b));
}

#[test]
fn worker_resource_batches_are_bounded_and_do_not_queue_behind_existing_probes() {
    let sampler = Sampler::default();
    let worker = Uuid::new_v4();
    let attempts: Vec<_> = (0..=wire::MAX_RESOURCE_ATTEMPTS)
        .map(|_| attempt(worker))
        .collect();
    let _view = sampler.open_view(attempts.clone());
    let in_flight = sampler.claim_worker(worker).unwrap();
    let batch = sampler.admit_batch(attempts.clone());
    assert_eq!(batch.len(), wire::MAX_RESOURCE_ATTEMPTS);
    assert!(sampler.claim_worker(worker).is_none());
    drop(in_flight);
    let _in_flight = sampler.claim_worker(worker).unwrap();
    let batch = sampler.admit_batch(attempts.clone());
    assert_eq!(batch, vec![*attempts.last().unwrap()]);
}

#[test]
fn cpu_usage_does_not_cross_a_counter_or_cgroup_reset() {
    let a = attempt(Uuid::new_v4());
    let first = reading(a, 1_000_000, 1_000, 100);
    let mut next = reading(a, 2_000_000, 900, 200);
    assert_eq!(project(next, Some(first)).cpu_percent, None);
    next.cpu_usec = Some(2_000);
    next.identity = [1, 3];
    assert_eq!(project(next, Some(first)).cpu_percent, None);
}
