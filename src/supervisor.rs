//! Continuous jobs: the scheduler keeps one process running for each enabled
//! continuous job, restarts it with backoff when it exits, and stops it when the job
//! is paused, its command or working directory changes, it is removed, its run
//! window ends, or the scheduler stops. Other edits apply to the running process.
use crate::{
    model::*,
    process::{self, STOP, STOP_GRACE, Supervision},
    runner::{self, OUTPUT, PREVIOUS_OUTPUT},
    store::{Lock, Store, lock_contention, reject_symlinks},
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// A process that runs this long resets the restart backoff.
const STEADY: Duration = Duration::from_secs(300);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// Consecutive early exits before the scheduler reports a crash loop.
const CRASH_LOOP: u32 = 3;
/// How long `remove` waits for the scheduler to stop a continuous job. Below the
/// dashboard bridge's 25-second SSH request limit.
const REMOVE_WAIT: Duration = Duration::from_secs(18);
const CHECK: Duration = Duration::from_millis(250);

struct Control {
    /// The first requested stop reason wins.
    stop: OnceLock<String>,
    /// A crash loop, reported by the scheduler until the process runs steadily.
    problem: Mutex<Option<String>>,
    /// An investigation is running; the scheduler defers self-updates until it ends.
    investigating: AtomicBool,
    /// A process is running, rather than waiting out a restart backoff.
    active: AtomicBool,
    /// The definition in effect. An edit that keeps the command and working
    /// directory replaces it without restarting the process: a new `until` ends
    /// the current process, and later restarts and investigations use the rest.
    job: Mutex<Job>,
}
impl Control {
    fn new(job: Job) -> Self {
        Self {
            stop: OnceLock::new(),
            problem: Mutex::default(),
            investigating: AtomicBool::new(false),
            active: AtomicBool::new(false),
            job: Mutex::new(job),
        }
    }
    fn set_problem(&self, problem: Option<String>) {
        *self.problem.lock().unwrap_or_else(|e| e.into_inner()) = problem;
    }
    fn problem(&self) -> Option<String> {
        self.problem
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn live(&self) -> MutexGuard<'_, Job> {
        self.job.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn job(&self) -> Job {
        self.live().clone()
    }
    fn until(&self) -> Option<DateTime<Utc>> {
        match self.live().schedule {
            Schedule::Continuous { until } => until,
            _ => None,
        }
    }
    /// Apply `job` in place, unless it needs a new process: one with another
    /// command, environment or working directory. Returns whether it applied.
    fn apply(&self, job: &Job) -> bool {
        let mut live = self.live();
        let same = job.schedule.is_continuous() && job.cwd == live.cwd && job.target == live.target;
        if same && job.revision != live.revision {
            *live = job.clone();
        }
        same
    }
}

struct Supervisor {
    control: Arc<Control>,
    thread: JoinHandle<Result<()>>,
}

/// The scheduler's running continuous jobs. They do not count toward
/// `max_concurrency`, which limits occurrence-based work.
#[derive(Default)]
pub(crate) struct Supervisors {
    running: BTreeMap<String, Supervisor>,
    /// Once set, no supervisor starts another investigation.
    investigations_held: Arc<AtomicBool>,
}
impl Supervisors {
    pub fn contains(&self, id: &str) -> bool {
        self.running.contains_key(id)
    }
    /// Jobs whose process is running now, not waiting to restart.
    pub fn active_ids(&self) -> impl Iterator<Item = &String> {
        self.running
            .iter()
            .filter(|(_, s)| s.control.active.load(Ordering::Relaxed))
            .map(|(id, _)| id)
    }
    pub fn is_empty(&self) -> bool {
        self.running.is_empty()
    }
    pub fn investigating(&self) -> bool {
        self.running
            .values()
            .any(|s| s.control.investigating.load(Ordering::SeqCst))
    }
    /// Start no further investigations, so that once `investigating` is false it
    /// stays false. Used while the scheduler winds down to restart.
    pub fn hold_investigations(&self) {
        self.investigations_held.store(true, Ordering::SeqCst);
    }
    pub fn problems(&self) -> Vec<(String, String)> {
        self.running
            .iter()
            .filter_map(|(id, s)| Some((id.clone(), s.control.problem()?)))
            .collect()
    }
    /// Stop supervisors whose job no longer wants their process, apply other
    /// edits in place, and start those that are missing. `busy` names jobs whose
    /// one-shot run is still finishing.
    pub fn reconcile(
        &mut self,
        store: &Store,
        jobs: &[Job],
        busy: impl Fn(&str) -> bool,
        now: DateTime<Utc>,
    ) -> BTreeMap<String, String> {
        for (id, supervisor) in &self.running {
            let reason = match jobs.iter().find(|job| job.id == *id) {
                None => Some("definition removed or invalid"),
                Some(job) if !job.enabled => Some("paused"),
                // Applies any edit that keeps the process.
                Some(job) if !supervisor.control.apply(job) => Some("definition changed"),
                // The supervisor ends its own window; this covers a backoff wait.
                Some(job) if !job.supervised_at(now) => Some("run window ended"),
                Some(_) => None,
            };
            if let Some(reason) = reason {
                let _ = supervisor.control.stop.set(reason.into());
            }
        }
        let mut errors = BTreeMap::new();
        for job in jobs {
            if job.supervised_at(now)
                && !self.contains(&job.id)
                && !busy(&job.id)
                && let Err(e) = self.start(store, job)
            {
                errors.insert(format!("job:{}", job.id), format!("{e:#}"));
            }
        }
        errors
    }
    fn start(&mut self, store: &Store, job: &Job) -> Result<()> {
        let registry = store.transaction("registry")?;
        // The scan may be stale. Re-read under the registry lock, which `remove` and
        // edits also hold, so no process starts for a removed or paused definition.
        if !store.has_job(&job.id)? {
            return Ok(());
        }
        let job = store.job(&job.id)?;
        job.validate()?;
        if !job.supervised_at(Utc::now()) {
            return Ok(());
        }
        let lock = match store.lock(&format!("run-{}", job.id)) {
            Ok(lock) => lock,
            // A run started before the job became continuous; start once it ends.
            Err(e) if lock_contention(&e) => return Ok(()),
            Err(e) => return Err(e),
        };
        drop(registry);
        let id = job.id.clone();
        let control = Arc::new(Control::new(job));
        let (local, shared) = (store.clone(), control.clone());
        let held = self.investigations_held.clone();
        let thread = thread::spawn(move || supervise(&local, lock, shared, held));
        self.running.insert(id, Supervisor { control, thread });
        Ok(())
    }
    pub fn reap(&mut self) -> Vec<(String, Result<()>)> {
        let ids: Vec<_> = self
            .running
            .iter()
            .filter(|(_, s)| s.thread.is_finished())
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .map(|id| {
                let result = join(self.running.remove(&id).unwrap());
                (id, result)
            })
            .collect()
    }
    /// Stop every supervised process and wait for each to be recorded.
    pub fn finish(&mut self, reason: &str) -> Vec<(String, Result<()>)> {
        for supervisor in self.running.values() {
            let _ = supervisor.control.stop.set(reason.into());
        }
        std::mem::take(&mut self.running)
            .into_iter()
            .map(|(id, s)| (id, join(s)))
            .collect()
    }
}
fn join(supervisor: Supervisor) -> Result<()> {
    supervisor
        .thread
        .join()
        .map_err(|_| anyhow::anyhow!("supervisor thread panicked"))?
}
impl Drop for Supervisors {
    fn drop(&mut self) {
        self.finish("scheduler stopped");
    }
}

/// Why the current process must end now, if it must.
fn halt(control: &Control) -> Option<Outcome> {
    let reason = if let Some(reason) = control.stop.get() {
        reason.as_str()
    } else if STOP.load(Ordering::Relaxed) {
        "scheduler stopped"
    } else if control.until().is_some_and(|until| Utc::now() >= until) {
        "run window ended"
    } else {
        return None;
    };
    Some(Outcome::stopped(reason))
}

/// 1, 2, 4 … seconds after consecutive early exits, capped at five minutes.
fn backoff(early_exits: u32) -> Duration {
    Duration::from_secs(1u64 << early_exits.saturating_sub(1).min(9)).min(MAX_BACKOFF)
}

/// Early exits in a row, counting this exit unless the process ran steadily.
fn early_exits_after(previous: u32, ran: Duration) -> u32 {
    if ran >= STEADY { 0 } else { previous + 1 }
}

/// Run the job's process until something stops it, restarting it whenever it exits.
/// Each process lifetime is one run record. Holding the job's run lock throughout,
/// including while its investigation finishes, keeps manual runs, removal and a
/// second scheduler out. No investigation starts once `held` is set.
fn supervise(
    store: &Store,
    _lock: Lock,
    control: Arc<Control>,
    held: Arc<AtomicBool>,
) -> Result<()> {
    let id = control.job().id;
    // Covers a job whose definition was unusable when the scheduler started.
    stop_orphan(store, &id)?;
    // Serializes recording an investigation's outcome with retention, so pruning
    // never deletes a run directory while that outcome is being written.
    let records = Arc::new(Mutex::new(()));
    let mut investigation: Option<JoinHandle<Result<()>>> = None;
    let result = (|| -> Result<()> {
        let mut early_exits = 0;
        while halt(&control).is_none() {
            let started = Instant::now();
            let mut record = run_once(store, &control.job(), &control, started)?;
            let settings = store.settings()?;
            if investigation.as_ref().is_some_and(JoinHandle::is_finished) {
                join_investigation(investigation.take())?;
            }
            // At most one investigation per job runs at a time, alongside the
            // restart. A failure while one runs is not investigated.
            if investigation.is_none() {
                // Announced before checking the hold, so a scheduler that holds
                // investigations and then sees none running never misses this one.
                control.investigating.store(true, Ordering::SeqCst);
                // The latest definition chooses the investigator.
                let job = control.job();
                let claimed = if held.load(Ordering::SeqCst) {
                    Ok(None)
                } else {
                    runner::claim_investigation(store, &job, &mut record)
                };
                match claimed {
                    Ok(Some(claimed)) => {
                        let mut investigated = record.clone();
                        let (local, records, control) =
                            (store.clone(), records.clone(), control.clone());
                        let limit = settings.log_limit_bytes;
                        investigation = Some(thread::spawn(move || {
                            let result =
                                runner::investigate(&local, &job, &investigated, &claimed, limit)
                                    .and_then(|outcome| {
                                        let _records =
                                            records.lock().unwrap_or_else(|e| e.into_inner());
                                        investigated.investigation = Some(Box::new(outcome));
                                        local.record(&investigated)
                                    });
                            control.investigating.store(false, Ordering::SeqCst);
                            result
                        }));
                    }
                    unclaimed => {
                        control.investigating.store(false, Ordering::SeqCst);
                        unclaimed?;
                    }
                }
            }
            {
                let _records = records.lock().unwrap_or_else(|e| e.into_inner());
                store.prune(&id, settings.retained_runs)?;
            }
            if let Err(error) = crate::deploy::prune_while_run_locked(store, &id) {
                eprintln!("vardr: warning: failed to prune old releases for {id}: {error:#}");
            }
            if record.status == "stopped" {
                return Ok(());
            }
            early_exits = early_exits_after(early_exits, started.elapsed());
            let delay = backoff(early_exits);
            control.set_problem((early_exits >= CRASH_LOOP).then(|| {
                format!(
                    "exited {early_exits} times in a row soon after starting (last: {}); restarting in {}s",
                    record.error.as_deref().unwrap_or(&record.status),
                    delay.as_secs()
                )
            }));
            let resume = Instant::now() + delay;
            while Instant::now() < resume {
                if halt(&control).is_some() {
                    return Ok(());
                }
                thread::sleep(CHECK);
            }
        }
        Ok(())
    })();
    match (result, join_investigation(investigation)) {
        (Ok(()), other) | (other, Ok(())) => other,
        (Err(run), Err(investigation)) => Err(run.context(format!("{investigation:#}"))),
    }
}

fn join_investigation(thread: Option<JoinHandle<Result<()>>>) -> Result<()> {
    let Some(thread) = thread else {
        return Ok(());
    };
    thread
        .join()
        .map_err(|_| anyhow::anyhow!("investigation thread panicked"))?
        .context("investigation could not be recorded")
}

fn run_once(store: &Store, job: &Job, control: &Control, started: Instant) -> Result<Run> {
    let Target::Command { argv, env } = &job.target else {
        bail!("continuous jobs need a command target");
    };
    let settings = store.settings()?;
    let mut record = runner::new_record(job);
    store.record(&record)?;
    let dir = store.run_dir(&job.id, &record.id)?;
    reject_symlinks(&dir)?;
    let mut recorded = false;
    let outcome = process::supervise(
        argv,
        &job.cwd,
        env,
        (&dir.join(OUTPUT), &dir.join(PREVIOUS_OUTPUT)),
        settings.log_limit_bytes,
        Supervision {
            // Recorded before supervision starts, so a scheduler killed from here
            // on leaves a trace its successor can stop. A process that already
            // exited has no identity and needs none.
            spawned: &mut |pid| {
                control.active.store(true, Ordering::Relaxed);
                if let Some(process) = process::identity(pid)? {
                    record_supervised(store, &job.id, Some(process))
                        .context("could not record the process for recovery")?;
                    recorded = true;
                }
                Ok(())
            },
            check: &mut || {
                if started.elapsed() >= STEADY {
                    control.set_problem(None);
                }
                halt(control)
            },
            grace: STOP_GRACE,
        },
    );
    control.active.store(false, Ordering::Relaxed);
    // The process group is gone whether or not supervision succeeded.
    let cleared = if recorded {
        record_supervised(store, &job.id, None)
    } else {
        Ok(())
    };
    let outcome = outcome.unwrap_or_else(|e| Outcome::failed(format!("{e:#}")));
    record.status = outcome.status;
    record.error = outcome.error;
    record.finished_at = Some(Utc::now());
    store.record(&record)?;
    cleared?;
    Ok(record)
}

/// Record or clear the job's running process. Only the holder of the job's run
/// lock writes it; the state lock keeps the other state fields intact.
fn record_supervised(store: &Store, id: &str, process: Option<SupervisedProcess>) -> Result<()> {
    let _state = store.transaction(&format!("state-{id}"))?;
    let mut state = store.state(id)?;
    state.supervised = process;
    store.save_state(id, &state)
}

/// Stop the process that a scheduler killed without cleanup left running for this
/// job, if one is recorded, and forget it. The caller holds the job's run lock.
pub(crate) fn stop_orphan(store: &Store, id: &str) -> Result<()> {
    let Some(saved) = store.state(id)?.supervised else {
        return Ok(());
    };
    process::stop_orphan(&saved, STOP_GRACE).with_context(|| {
        format!("could not stop the process a previous scheduler left running for {id}")
    })?;
    record_supervised(store, id, None)
}

/// Delete a job with its state and history. A continuous job is paused first, and
/// removed once the scheduler has stopped its process.
pub fn remove(store: &Store, id: &str, revision: Option<u64>) -> Result<()> {
    if store.job(id).and_then(|job| job.validate()).is_err() {
        // Removal reports a missing or unreadable definition itself, finishes
        // an interrupted removal, and deletes definitions that no longer
        // validate (the scheduler already stops any supervisor for them).
        return store.remove(id, revision);
    }
    // Decide and pause under the registry lock, so no concurrent edit slips between.
    let mut continuous = false;
    let paused = store.update(id, |job| {
        if job.schedule.is_continuous() {
            continuous = true;
            ensure!(
                revision.is_none_or(|expected| expected == job.revision),
                "job changed since it was read; refresh before deleting it"
            );
            job.enabled = false;
        }
        Ok(())
    })?;
    if !continuous {
        return store.remove(id, revision);
    }
    let deadline = Instant::now() + REMOVE_WAIT;
    loop {
        match store.remove(id, Some(paused.revision)) {
            Err(e) if lock_contention(&e) => {
                ensure!(
                    !STOP.load(Ordering::Relaxed),
                    "interrupted while waiting for {id} to stop; it stays paused"
                );
                ensure!(
                    store.job(id)?.revision == paused.revision,
                    "{id} changed while waiting for it to stop; refresh before deleting it"
                );
                if Instant::now() >= deadline {
                    return Err(e).context(format!(
                        "{id} is paused, but its process or a failure investigation is still finishing; remove it again shortly"
                    ));
                }
                thread::sleep(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_from_one_second_to_five_minutes() {
        let delays: Vec<_> = (0..=10).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(delays, [1, 1, 2, 4, 8, 16, 32, 64, 128, 256, 300]);
        assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
    }

    #[test]
    fn a_steady_run_resets_the_early_exit_count() {
        let quick = Duration::from_secs(2);
        let early = (0..CRASH_LOOP).fold(0, |n, _| early_exits_after(n, quick));
        assert_eq!(early, CRASH_LOOP);
        assert_eq!(early_exits_after(early, STEADY), 0);
        // After a steady run, a crash loop again needs CRASH_LOOP early exits.
        assert_eq!(early_exits_after(0, quick), 1);
    }
}
