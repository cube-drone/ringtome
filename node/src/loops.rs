//! Background loops: one spawner for every recurring process in the node.
//!
//! Modules export plain "one pass" functions - directly callable, directly testable, no time
//! machinery - and `main.rs` registers each with a name and a cadence. That registration block
//! is the complete inventory of the node's background work: to find out what runs on a timer,
//! read main. This module owns the ticking discipline once: the interval, failure logging under
//! the loop's name, and panic containment (a panicking pass is logged and the loop keeps
//! ticking, because a loop that silently dies is how republishing quietly stops forever).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Per-domain, per-root freshness marks for tick sweeps: "when I last folded this root, its
/// files looked like T". A tick can then STAT before it OPENS - a file's mtime is readable
/// without decrypting anything - and skip every root whose files haven't moved. This is what
/// keeps a node full of idle personas from paying for them on every backstop tick: the
/// conventions test pins db opens per call SITE, but a sweep is a loop around a pinned site,
/// and 300 idle personas were being opened (and keystore-unsealed) every sweep to learn that
/// nothing happened.
///
/// In-memory, reset by boot on purpose: the first sweep after a restart folds everyone once,
/// which is the boot catch-up every loop already wants.
#[derive(Clone, Default)]
pub struct FreshnessMarks(Arc<Mutex<HashMap<(&'static str, String), i64>>>);

impl FreshnessMarks {
    /// Has this root changed since `domain` last looked? Records nothing.
    pub fn is_stale(&self, domain: &'static str, root: &str, mtime_ms: i64) -> bool {
        self.0.lock().unwrap().get(&(domain, root.to_string())).is_none_or(|seen| *seen < mtime_ms)
    }

    /// The recorded mark itself, for a caller that filters BY the value rather than asking
    /// staleness - the feed journal's per-author high-water mark ("newest updated_ms I have
    /// journaled") reads it to keep only the posts that moved past it. `None` (unseen, or
    /// boot) means the caller takes everything, which is the boot catch-up above.
    pub fn last(&self, domain: &'static str, root: &str) -> Option<i64> {
        self.0.lock().unwrap().get(&(domain, root.to_string())).copied()
    }

    /// Record what the files looked like when the fold STARTED - never when it finished, so a
    /// write landing mid-fold moves mtime past the mark and the next tick redoes one root
    /// (idempotent) instead of skipping a real change forever.
    pub fn record(&self, domain: &'static str, root: &str, mtime_ms: i64) {
        self.0.lock().unwrap().insert((domain, root.to_string()), mtime_ms);
    }
}

/// Run `job(state)` every `every`, forever, on its own task. The first pass runs immediately
/// (so boot re-establishes published state without waiting a full interval). Failures and
/// panics are logged under `name` and never stop the loop.
pub fn periodic<S, F, Fut>(name: &'static str, every: Duration, state: S, job: F)
where
    S: Clone + Send + 'static,
    F: Fn(S) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    // A tick never names anyone, so an un-nudged loop's pass is spared a parameter it could
    // only ignore.
    periodic_inner(name, every, None, state, move |s, _| job(s))
}

/// [`periodic`], plus a doorbell: the loop also runs a pass immediately whenever a write nudge
/// fires, without waiting for the tick. The bus buffers a ping that arrives mid-pass, so a write
/// racing the pass is never lost. The tick keeps its own schedule regardless; a nudged pass
/// never delays it.
///
/// The pass is told WHO wrote, when the nudge knew: `Some(root)` from a nudge naming an
/// identity, `None` from a tick or from a lagged receiver that can no longer say. A pass given
/// a name may do only that persona's work; a pass given `None` must do everyone's. Getting that
/// backwards - treating a lag as "nothing happened" - would silently drop exactly the writes
/// that arrived in a burst.
pub fn periodic_nudged<S, F, Fut>(
    name: &'static str,
    every: Duration,
    nudge: crate::db::WriteNudge,
    state: S,
    job: F,
) where
    S: Clone + Send + 'static,
    F: Fn(S, Option<String>) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    periodic_inner(name, every, Some(nudge.subscribe()), state, job)
}

fn periodic_inner<S, F, Fut>(
    name: &'static str,
    every: Duration,
    mut nudge: Option<tokio::sync::broadcast::Receiver<String>>,
    state: S,
    job: F,
) where
    S: Clone + Send + 'static,
    F: Fn(S, Option<String>) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        loop {
            // Either the tick fires or a write nudge arrives (a no-nudge loop's receiver is
            // None, so `await_write_nudge` parks forever and only the tick drives it).
            let first = tokio::select! {
                _ = tick.tick() => None, // the backstop sweeps everything
                nudged = crate::db::await_write_nudge(&mut nudge) => nudged,
            };
            // COALESCE the burst: one user action is several chain appends, and each append
            // rings the bell - so a pass per ping ran the same refresh two or three times per
            // action, and the subscriptions pass paid a key-unseal each time. Drain whatever
            // has already queued, dedupe by root, and run each distinct root once. A lag
            // (None from a full channel) still means "sweep everything", exactly as before.
            let mut batch: Vec<Option<String>> = vec![first];
            if let Some(rx) = nudge.as_mut() {
                while let Ok(root) = rx.try_recv() {
                    batch.push(Some(root));
                }
            }
            batch.sort();
            batch.dedup();
            if batch.iter().any(|b| b.is_none()) {
                batch = vec![None]; // a full sweep covers every named root
            }
            for who in batch {
                // Each pass runs in its own task so a panic is contained (and logged as a
                // join error) instead of killing the loop. It carries a database tally, as a
                // request does (db.rs), so a slow pass says whether it worked or queued.
                let tally =
                    std::sync::Arc::new(std::sync::Mutex::new(crate::db::DbTally::default()));
                let started = std::time::Instant::now();
                let pass =
                    crate::db::DB_TALLY.scope(tally.clone(), job(state.clone(), who.clone()));
                let outcome = tokio::spawn(pass).await;
                note_slow_pass(name, who.as_deref(), started.elapsed(), &tally);
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::warn!(loop_name = name, "background pass failed: {e:#}"),
                    Err(join_error) => {
                        tracing::error!(loop_name = name, "background pass panicked: {join_error}")
                    }
                }
            }
        }
    });
}

/// A background pass this long is named in the log.
const SLOW_PASS: Duration = Duration::from_secs(1);

/// Say a slow pass (2026-10-03): which loop, for whom, how long, and how much of it was the
/// database - waiting for a persona's connection or working on it. Background work held that
/// connection while requests queued behind it, and nothing said so.
fn note_slow_pass(
    name: &'static str,
    who: Option<&str>,
    took: Duration,
    tally: &std::sync::Mutex<crate::db::DbTally>,
) {
    if took < SLOW_PASS {
        return;
    }
    let t = tally.lock().map(|mut t| std::mem::take(&mut *t)).unwrap_or_default();
    tracing::info!(
        loop_name = name,
        root = who.unwrap_or("(everyone)"),
        total_ms = took.as_millis() as u64,
        db_wait_ms = t.wait.as_millis() as u64,
        db_exec_ms = t.exec.as_millis() as u64,
        statements = t.statements,
        slowest_ms = t.slowest.as_millis() as u64,
        slowest_sql = %t.slowest_sql,
        "slow background pass"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    #[tokio::test(start_paused = true)]
    async fn a_loop_outlives_failures_and_panics() {
        let passes = Arc::new(AtomicU32::new(0));
        periodic("test-loop", Duration::from_secs(60), passes.clone(), |counter| async move {
            match counter.fetch_add(1, Ordering::SeqCst) {
                0 => anyhow::bail!("first pass fails"),
                1 => panic!("second pass panics (expected noise in test output)"),
                _ => Ok(()),
            }
        });

        // Paused clock: this sleep fast-forwards virtual time through five tick deadlines.
        tokio::time::sleep(Duration::from_secs(60 * 5 + 1)).await;
        assert!(
            passes.load(Ordering::SeqCst) >= 3,
            "the loop kept ticking through an error and a panic"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_nudge_runs_a_pass_without_waiting_for_the_tick() {
        // Each pass records WHO it was told about, so the test can assert the name arrives -
        // that is the difference between a pass doing one persona's work and every persona's.
        let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let bus = tokio::sync::broadcast::channel::<String>(16).0;
        periodic_nudged(
            "test-nudged-loop",
            Duration::from_secs(3600),
            bus.clone(),
            seen.clone(),
            |log: Arc<Mutex<Vec<Option<String>>>>, who| async move {
                log.lock().unwrap().push(who);
                Ok(())
            },
        );

        // The interval's first tick is immediate: one boot pass, and a tick names nobody.
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(seen.lock().unwrap().as_slice(), &[None], "the boot pass ran, unnamed");

        // A BURST mid-interval - one action is several appends, each ringing the bell - wakes
        // the loop once and coalesces: one pass per distinct root, not one per ping.
        let _ = bus.send("abcd".to_string());
        let _ = bus.send("abcd".to_string());
        let _ = bus.send("beef".to_string());
        let _ = bus.send("abcd".to_string());
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[None, Some("abcd".to_string()), Some("beef".to_string())],
            "four pings, two distinct roots, two passes - and each said who"
        );

        // Quiet bus, quiet loop: no extra passes sneak in between ticks.
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(seen.lock().unwrap().len(), 3, "no phantom passes");
    }
}

/// Run a long-lived listener - a task that loops by itself, as `attention::watch` and
/// `webpush::deliver` do - so that a panic is logged under `name` and the task started again,
/// instead of ending alerts or push for the process's life with nothing said (POLISH_AUDIT,
/// 2026-12-19). A task that returns of its own accord (its channel closed: the node is going
/// down) is let go.
pub fn supervised<S, F, Fut>(name: &'static str, state: S, task: F)
where
    S: Clone + Send + 'static,
    F: Fn(S) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            match tokio::spawn(task(state.clone())).await {
                Ok(()) => return,
                Err(join_error) => {
                    tracing::error!(
                        loop_name = name,
                        "listener panicked, starting it again: {join_error}"
                    );
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    });
}

#[cfg(test)]
mod supervised_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn a_listener_that_panics_is_started_again_and_one_that_returns_is_let_go() {
        let runs = Arc::new(AtomicUsize::new(0));
        supervised("test", runs.clone(), |runs: Arc<AtomicUsize>| async move {
            if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("the first run falls over");
            }
        });
        for _ in 0..50 {
            if runs.load(Ordering::SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(runs.load(Ordering::SeqCst), 2, "started again after the panic");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 2, "and let go once it returned");
    }
}
