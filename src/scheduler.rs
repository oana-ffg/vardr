use crate::{
    desktop_app,
    model::*,
    process::STOP,
    runner::{self, Workers},
    store::{self, Store},
    supervisor::{self, Supervisors},
    updates::{self, Automatic},
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

/// Seconds an occurrence may wait to start. After that it is skipped without
/// `catch_up`, and reported as overdue for as long as it waits.
const LATE_AFTER: i64 = 60;
// Worker errors are keyed by plain job ID. IDs cannot contain a colon, so a job
// named `updater` or `scheduler` cannot share these.
const SCHEDULER_ERROR: &str = "service:scheduler";
const UPDATER_ERROR: &str = "service:updater";
const APP_UPDATER_ERROR: &str = "service:app-updater";

/// Returns true after an idle automatic update, so main restarts the new binary.
pub fn serve(store: &Store, once: bool) -> Result<bool> {
    let _service_lock = store.transaction("service").map_err(|error| {
        if store::lock_contention(&error) {
            error.context(format!(
                "another `vardr serve` already owns {}; stop it first",
                store.root.display()
            ))
        } else {
            error
        }
    })?;
    let result = serve_loop(store, once);
    if let Err(error) = &result {
        // A bounded last-error record survives a failed startup under launchd.
        let _ = report(
            store,
            &[],
            &BTreeMap::from([("fatal".into(), format!("{error:#}"))]),
            0,
        );
    }
    result
}
fn report(
    store: &Store,
    running: &[String],
    errors: &BTreeMap<String, String>,
    pid: u32,
) -> Result<()> {
    store.report_service(&ServiceState {
        updated_at: Some(Utc::now()),
        pid,
        running: running.to_vec(),
        errors: errors.clone(),
    })
}
fn serve_loop(store: &Store, once: bool) -> Result<bool> {
    serve_loop_with_wait(store, once, || {
        thread::sleep(Duration::from_secs(2));
        true
    })
}
fn serve_loop_with_wait(store: &Store, once: bool, mut wait: impl FnMut() -> bool) -> Result<bool> {
    let mut errors = recover_interrupted(store)?;
    let mut workers = Workers::default();
    let mut supervisors = Supervisors::default();
    let mut last_heartbeat = Instant::now() - crate::heartbeat::INTERVAL;
    let mut last_reported = None;
    // An update is installed: dispatch nothing new, and restart once idle.
    let mut restart_for_update = false;
    // Checked at startup, which includes the restart after the scheduler's own update, and
    // again after each daily check that finds the scheduler current.
    let mut app_update = AppUpdate::default();
    if !once {
        app_update.start(store, &mut errors);
    }
    loop {
        app_update.reap(&mut errors);
        for (id, result) in workers.reap() {
            record_result(&mut errors, id, result.map(|_| ()));
        }
        for (id, result) in supervisors.reap() {
            record_result(&mut errors, id, result);
        }
        let stopped = STOP.load(Ordering::Relaxed);
        if stopped && workers.tasks.is_empty() && supervisors.is_empty() {
            break;
        }
        if !stopped {
            errors.retain(|key, _| !key.starts_with("job:"));
            match scan(
                store,
                &mut workers,
                &mut supervisors,
                once,
                !restart_for_update,
            ) {
                Ok(job_errors) => {
                    errors.remove(SCHEDULER_ERROR);
                    errors.extend(job_errors);
                }
                Err(e) => {
                    errors.insert(SCHEDULER_ERROR.into(), format!("{e:#}"));
                }
            }
            errors.extend(
                supervisors
                    .problems()
                    .into_iter()
                    .map(|(id, problem)| (format!("job:{id}"), problem)),
            );
            // Continuous jobs never leave the scheduler idle, so they do not hold
            // back an update; they restart under the new binary. Their running
            // investigations do, as one-shot runs and their investigations do. So does
            // the app's update: a restarted scheduler would start a second one.
            let idle =
                workers.tasks.is_empty() && !supervisors.investigating() && !app_update.running();
            if idle && !restart_for_update && !once {
                let checked = updates::automatic(store);
                if let Ok(Automatic::Installed) = checked {
                    // An investigation may have started during the download.
                    // Let it finish rather than wait for it while blocked.
                    restart_for_update = true;
                    supervisors.hold_investigations();
                }
                if let Ok(Automatic::UpToDate) = checked {
                    app_update.start(store, &mut errors);
                }
                record_update_check(&mut errors, checked);
            }
            if restart_for_update && workers.tasks.is_empty() && !supervisors.investigating() {
                for (id, result) in supervisors.finish("scheduler restarting to apply an update") {
                    record_result(&mut errors, id, result);
                }
                report(store, &[], &errors, 0)?;
                return Ok(true);
            }
        }
        let running: Vec<_> = workers
            .tasks
            .keys()
            .chain(supervisors.active_ids())
            .cloned()
            .collect();
        let summary = (running.clone(), errors.clone());
        if last_heartbeat.elapsed() >= crate::heartbeat::INTERVAL
            || last_reported.as_ref() != Some(&summary)
        {
            report(store, &running, &errors, std::process::id())?;
            last_heartbeat = Instant::now();
            last_reported = Some(summary);
        }
        if once {
            for (id, result) in workers.finish() {
                match result {
                    Ok(None) => {}
                    Ok(Some(run))
                        if matches!(
                            run.status.as_str(),
                            "succeeded" | "dispatched" | "skipped"
                        ) => {}
                    Ok(Some(run)) => {
                        errors.insert(id, format!("automation {}", run.status));
                    }
                    Err(e) => {
                        errors.insert(id, format!("{e:#}"));
                    }
                }
            }
            report(store, &[], &errors, 0)?;
            anyhow::ensure!(
                errors.is_empty(),
                "scheduler errors: {}",
                serde_json::to_string(&errors)?
            );
            return Ok(false);
        }
        if !wait() {
            break;
        }
    }
    for (id, result) in supervisors.finish("scheduler stopped") {
        record_result(&mut errors, id, result);
    }
    report(store, &[], &errors, 0)?;
    Ok(false)
}
/// A worker or supervisor's error stays reported until that job next ends cleanly.
fn record_result(errors: &mut BTreeMap<String, String>, id: String, result: Result<()>) {
    match result {
        Ok(()) => {
            errors.remove(&id);
        }
        Err(e) => {
            errors.insert(id, format!("{e:#}"));
        }
    }
}
/// The desktop app's own update, run beside the scheduler because it can take minutes.
#[derive(Default)]
struct AppUpdate(Option<thread::JoinHandle<Result<()>>>);

impl AppUpdate {
    fn running(&self) -> bool {
        self.0.is_some()
    }

    fn start(&mut self, store: &Store, errors: &mut BTreeMap<String, String>) {
        if self.running() {
            return;
        }
        let current = semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .expect("the package version is semantic");
        match desktop_app::outdated(store, &current) {
            Ok(Some(executable)) => {
                let store = store.clone();
                self.0 = Some(thread::spawn(move || {
                    desktop_app::update(&store, &executable, &current)
                }));
            }
            checked => record_result(errors, APP_UPDATER_ERROR.into(), checked.map(|_| ())),
        }
    }

    fn reap(&mut self, errors: &mut BTreeMap<String, String>) {
        if let Some(update) = self.0.take_if(|update| update.is_finished()) {
            let result = update
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("the app update thread panicked")));
            record_result(errors, APP_UPDATER_ERROR.into(), result);
        }
    }
}

/// An update error stays reported until a later check succeeds.
fn record_update_check(errors: &mut BTreeMap<String, String>, checked: Result<Automatic>) {
    match checked {
        Ok(Automatic::NotDue) => (),
        Ok(Automatic::UpToDate | Automatic::Installed) => {
            errors.remove(UPDATER_ERROR);
        }
        Err(e) => {
            errors.insert(UPDATER_ERROR.into(), format!("{e:#}"));
        }
    }
}
/// One pass over the job definitions: dispatch due occurrences if `dispatch`, and,
/// unless this is a `--once` pass, keep continuous jobs running.
fn scan(
    store: &Store,
    workers: &mut Workers,
    supervisors: &mut Supervisors,
    once: bool,
    dispatch: bool,
) -> Result<BTreeMap<String, String>> {
    let inventory = store.jobs()?;
    let mut errors: BTreeMap<_, _> = inventory
        .errors
        .into_iter()
        .map(|(id, e)| (format!("job:{id}"), e))
        .collect();
    if !once {
        errors.extend(supervisors.reconcile(
            store,
            &inventory.jobs,
            |id| workers.tasks.contains_key(id),
            Utc::now(),
        ));
    }
    if dispatch {
        let occurrences: Vec<_> = inventory
            .jobs
            .into_iter()
            .filter(|j| !j.schedule.is_continuous() && !supervisors.contains(&j.id))
            .collect();
        errors.extend(dispatch_due(store, workers, occurrences)?);
    }
    Ok(errors)
}
/// An unreserved occurrence due by `until`. Dispatch passes `until == now`.
pub(crate) fn due_by(
    job: &Job,
    state: &RuntimeState,
    now: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
    let baseline = job.updated_at.unwrap_or(now);
    let watermark = state.watermark.map_or(baseline, |w| w.max(baseline));
    job.schedule.due(watermark, until)
}
#[derive(Serialize)]
pub struct Overdue {
    pub id: String,
    /// The latest occurrence that should have started by now.
    pub due_at: DateTime<Utc>,
}
#[derive(Default, Serialize)]
pub struct OverdueCheck {
    pub overdue: Vec<Overdue>,
    /// Jobs whose definition or schedule state could not be read, and why.
    pub unchecked: BTreeMap<String, String>,
}
/// Enabled jobs with an occurrence that has waited over `LATE_AFTER` seconds to
/// start. Reads the definitions and cursors itself, so it also holds while the
/// scheduler is stopped, stuck or not dispatching. A job in `running` is left out:
/// its next occurrence waits for the current run by design.
pub fn overdue(store: &Store, running: &[String]) -> Result<OverdueCheck> {
    let inventory = store.jobs()?;
    let now = Utc::now();
    let until = now - chrono::Duration::seconds(LATE_AFTER);
    let mut check = OverdueCheck {
        unchecked: inventory.errors,
        ..Default::default()
    };
    for job in inventory.jobs {
        let has_occurrences =
            !matches!(job.schedule, Schedule::Manual | Schedule::Continuous { .. });
        if !job.enabled || !has_occurrences || running.contains(&job.id) {
            continue;
        }
        let due = store
            .state(&job.id)
            .and_then(|state| due_by(&job, &state, now, until));
        match due {
            Ok(Some(due_at)) => check.overdue.push(Overdue { id: job.id, due_at }),
            Ok(None) => (),
            Err(e) => {
                check.unchecked.insert(job.id, format!("{e:#}"));
            }
        }
    }
    Ok(check)
}
fn dispatch_due(
    store: &Store,
    workers: &mut Workers,
    jobs: Vec<Job>,
) -> Result<BTreeMap<String, String>> {
    let settings = store.settings()?;
    let now = Utc::now();
    let mut errors = BTreeMap::new();
    let mut candidates = Vec::new();
    for job in jobs.into_iter().filter(|j| {
        j.enabled && j.schedule != Schedule::Manual && !workers.tasks.contains_key(&j.id)
    }) {
        let result = (|| -> Result<Option<chrono::DateTime<Utc>>> {
            if due_by(&job, &store.state(&job.id)?, now, now)?.is_none() {
                return Ok(None);
            }
            // Only due jobs need a transaction. Always re-read under the lock:
            // another runner may have changed the cursor since the first read.
            let _state_lock = store.transaction(&format!("state-{}", job.id))?;
            if !store.has_job(&job.id)? {
                return Ok(None);
            }
            let mut state = store.state(&job.id)?;
            if let Some(due) = due_by(&job, &state, now, now)? {
                if !job.catch_up && (now - due).num_seconds() > LATE_AFTER {
                    state.watermark = Some(due);
                    store.save_state(&job.id, &state)?;
                } else {
                    return Ok(Some(due));
                }
            }
            Ok(None)
        })();
        match result {
            Ok(Some(due)) => candidates.push((due, job.id, job.revision, job.updated_at)),
            Ok(None) => (),
            Err(e) => {
                errors.insert(format!("job:{}", job.id), format!("{e:#}"));
            }
        }
    }
    candidates.sort();
    for (due, id, revision, updated_at) in candidates {
        if workers.tasks.len() >= settings.max_concurrency {
            break;
        }
        let reservation = (|| -> Result<bool> {
            let _state_lock = store.transaction(&format!("state-{id}"))?;
            if !store.has_job(&id)? {
                return Ok(false);
            }
            let mut state = store.state(&id)?;
            // Persist intent first. Crashes never replay a possibly side-effecting run.
            state.watermark = Some(due);
            store.save_state(&id, &state)?;
            Ok(true)
        })();
        match reservation {
            Ok(true) => (),
            Ok(false) => continue,
            Err(e) => {
                errors.insert(format!("job:{id}"), format!("{e:#}"));
                continue;
            }
        }
        let local = store.clone();
        workers.tasks.insert(
            id.clone(),
            thread::spawn(move || runner::run_scheduled_at(&local, &id, revision, updated_at)),
        );
    }
    Ok(errors)
}
fn recover_interrupted(store: &Store) -> Result<BTreeMap<String, String>> {
    let mut errors = BTreeMap::new();
    for job in store.jobs()?.jobs {
        let id = &job.id;
        let Ok(_lock) = store.lock(&format!("run-{id}")) else {
            continue;
        };
        let result = (|| -> Result<()> {
            // Before a new process can start beside it.
            supervisor::stop_orphan(store, id)?;
            for mut run in store.runs(id)? {
                let investigation_running = run
                    .investigation
                    .as_ref()
                    .is_some_and(|i| i.status == "running");
                if run.status != "running" && !investigation_running {
                    continue;
                }
                if run.status == "running" {
                    run.status = "interrupted".into();
                    run.finished_at = Some(Utc::now());
                    run.error = Some(
                        "runner ended without a completion record; inspect effects before retrying"
                            .into(),
                    );
                }
                if investigation_running {
                    run.investigation = Some(Box::new(Outcome {
                        status: "interrupted".into(),
                        error: Some("investigation ended without a completion record".into()),
                        remote: None,
                    }));
                }
                store.record(&run)?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            errors.insert(format!("recovery:{id}"), format!("{e:#}"));
        }
    }
    Ok(errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{metrics, write_json};

    #[test]
    fn update_errors_clear_only_after_a_successful_check() {
        let mut errors = BTreeMap::from([("updater".to_string(), "a job's error".to_string())]);
        record_update_check(&mut errors, Err(anyhow::anyhow!("offline")));
        record_update_check(&mut errors, Ok(Automatic::NotDue));
        assert_eq!(errors[UPDATER_ERROR], "offline");
        record_update_check(&mut errors, Ok(Automatic::UpToDate));
        assert_eq!(errors.keys().collect::<Vec<_>>(), ["updater"]);
    }

    #[test]
    fn app_update_errors_are_reported_until_a_later_check_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().canonicalize().unwrap().join("data")).unwrap();
        let app = store.root.join("Vardr.app/Contents/MacOS/vardr-desktop");
        std::fs::create_dir_all(app.parent().unwrap()).unwrap();
        std::fs::write(&app, "not executable").unwrap();
        let info = |version: &str| {
            let plist = format!(
                "<plist version=\"1.0\"><dict><key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>"
            );
            std::fs::write(store.root.join("Vardr.app/Contents/Info.plist"), plist).unwrap();
        };
        info("0.0.1");
        desktop_app::DesktopApp {
            executable: Some(app),
            ..Default::default()
        }
        .save(&store)
        .unwrap();
        let mut errors = BTreeMap::new();
        let mut update = AppUpdate::default();
        update.start(&store, &mut errors);
        while update.0.is_some() {
            update.reap(&mut errors);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            errors[APP_UPDATER_ERROR].contains("cannot start"),
            "{errors:?}"
        );
        info(env!("CARGO_PKG_VERSION"));
        update.start(&store, &mut errors);
        assert!(errors.is_empty() && update.0.is_none());
    }

    #[test]
    fn idle_heartbeat_performs_no_syncs() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().canonicalize().unwrap().join("data")).unwrap();
        let mut settings = Settings::default();
        settings.updates.automatic = true;
        write_json(&store.root.join("config.json"), &settings).unwrap();
        write_json(
            &store.root.join("updates.json"),
            &updates::UpdateState {
                last_attempt: Some(Utc::now()),
                ..Default::default()
            },
        )
        .unwrap();
        for n in 0..20 {
            let job: Job = serde_json::from_value(serde_json::json!({
                "id":format!("idle-{n}"), "name":"Idle", "purpose":"Measure idle scheduler IO",
                "cwd":store.root, "target":{"type":"command","argv":["/bin/true"]},
                "schedule":{"type":"interval","seconds":3600}
            }))
            .unwrap();
            let job = store.save(job).unwrap();
            store.save_state(&job.id, &RuntimeState::default()).unwrap();
        }
        let mut waits = 0;
        let mut measured_start = Instant::now();
        serve_loop_with_wait(&store, false, || {
            waits += 1;
            if waits == 1 {
                metrics::take();
                measured_start = Instant::now();
            }
            if waits == 17 {
                let counts = metrics::take();
                let reads = |part: &str| {
                    counts.reads.iter()
                        .filter(|(p, _)| p.parent().unwrap().ends_with(part))
                        .map(|(_, n)| n).sum::<usize>()
                };
                let file_reads = |name: &str| {
                    counts.reads.get(&store.root.join(name)).copied().unwrap_or(0)
                };
                eprintln!(
                    "Idle window ({:.3}s): job_reads={}, state_reads={}, config_reads={}, update_reads={}, locks={}, JSON_replacements={}, sync_all_calls={}, timer_waits=16",
                    measured_start.elapsed().as_secs_f64(), reads("jobs"), reads("state"),
                    file_reads("config.json"), file_reads("updates.json"), counts.locks, counts.writes, counts.syncs
                );
                assert_eq!(counts.locks, 0, "non-due jobs need no locks");
                assert!(counts.writes >= 1, "the idle window must include a heartbeat");
                assert_eq!(counts.syncs, 0);
                return false;
            }
            thread::sleep(Duration::from_secs(2));
            true
        })
        .unwrap();
    }

    #[test]
    fn scheduler_observes_edits_state_errors_and_removals() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().canonicalize().unwrap().join("data")).unwrap();
        let mut workers = Workers::default();
        let job: Job = serde_json::from_value(serde_json::json!({
            "id":"edited", "name":"Edit", "purpose":"Exercise idle dispatch",
            "cwd":store.root, "target":{"type":"command","argv":["/bin/echo","reloaded"]},
            "schedule":{"type":"interval","seconds":3600}
        }))
        .unwrap();
        let mut job = store.save(job).unwrap();
        let mut supervisors = Supervisors::default();
        let mut scan =
            |workers: &mut Workers| scan(&store, workers, &mut supervisors, false, true).unwrap();
        assert!(scan(&mut workers).is_empty());
        assert!(workers.tasks.is_empty());
        let path = store.root.join("jobs/edited.json");
        std::fs::write(&path, b"bad JSON").unwrap();
        assert!(scan(&mut workers).contains_key("job:edited.json"));
        assert!(workers.tasks.is_empty());
        // Repair with a due schedule, without restarting the scheduler.
        job.schedule = Schedule::Interval { seconds: 10 };
        job.updated_at = Some(Utc::now() - chrono::Duration::seconds(20));
        write_json(&path, &job).unwrap();
        // An externally advanced cursor must suppress that occurrence.
        store
            .save_state(
                &job.id,
                &RuntimeState {
                    watermark: Some(Utc::now()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(scan(&mut workers).is_empty());
        assert!(workers.tasks.is_empty());
        // A broken state must surface instead of dispatching from an assumed cursor.
        let state = store.root.join("state/edited.json");
        std::fs::write(&state, b"bad JSON").unwrap();
        assert!(scan(&mut workers).contains_key("job:edited"));
        // Removing the state restores the default and dispatches the due job.
        std::fs::remove_file(&state).unwrap();
        assert!(scan(&mut workers).is_empty());
        let results = workers.finish();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results
                .into_iter()
                .next()
                .unwrap()
                .1
                .unwrap()
                .unwrap()
                .status,
            "succeeded"
        );
        assert!(scan(&mut workers).is_empty());
        assert!(
            workers.tasks.is_empty(),
            "the reservation must prevent a replay"
        );
        store.remove(&job.id, None).unwrap();
        assert!(scan(&mut workers).is_empty());
    }
}
