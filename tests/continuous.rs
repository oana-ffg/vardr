//! Continuous jobs, exercised through the real CLI and a running scheduler.
use chrono::Utc;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Output},
    thread,
    time::{Duration, Instant},
};
use vardr::{
    model::{Run, Settings},
    store::{Store, read_json, write_json},
};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_vardr")
}

struct Home {
    _temp: tempfile::TempDir,
    root: PathBuf,
    cwd: PathBuf,
    store: Store,
}
impl Home {
    fn new(log_limit_bytes: u64) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        let root = cwd.join("data");
        let store = Store::open(root.clone()).unwrap();
        let mut settings = Settings::default();
        settings.updates.automatic = false;
        settings.log_limit_bytes = log_limit_bytes;
        write_json(&root.join("config.json"), &settings).unwrap();
        Self {
            _temp: temp,
            root,
            cwd,
            store,
        }
    }
    fn cli(&self, args: &[&str]) -> Output {
        Command::new(bin())
            .arg("--home")
            .arg(&self.root)
            .args(args)
            .output()
            .unwrap()
    }
    fn ok(&self, args: &[&str]) -> Value {
        let output = self.cli(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap_or(Value::Null)
    }
    fn put(&self, job: Value) -> Value {
        let path = self.cwd.join("job.json");
        std::fs::write(&path, serde_json::to_vec(&job).unwrap()).unwrap();
        self.ok(&["put", path.to_str().unwrap()])
    }
    fn serve(&self) -> Scheduler {
        let child = Command::new(bin())
            .arg("--home")
            .arg(&self.root)
            .arg("serve")
            .spawn()
            .unwrap();
        Scheduler(Some(child))
    }
    fn runs(&self, id: &str) -> Vec<Run> {
        self.store.runs(id).unwrap()
    }
    fn logs(&self, id: &str) -> String {
        String::from_utf8(self.cli(&["logs", id]).stdout).unwrap()
    }
    fn service_errors(&self) -> Value {
        read_json::<Value>(&self.root.join("service.json"))
            .map(|state| state["errors"].clone())
            .unwrap_or(Value::Null)
    }
}

/// Stops its scheduler with SIGTERM, as launchd does.
struct Scheduler(Option<Child>);
impl Scheduler {
    fn stop(&mut self) {
        if let Some(mut child) = self.0.take() {
            unsafe {
                libc::kill(child.id() as i32, libc::SIGTERM);
            }
            assert!(child.wait().unwrap().success());
        }
    }
}
impl Drop for Scheduler {
    fn drop(&mut self) {
        self.stop();
    }
}

fn until(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

/// Prints its PID, then runs until SIGTERM, which it acknowledges on stdout.
fn watcher(id: &str, cwd: &Path) -> Value {
    json!({
        "id": id, "name": "Watcher", "purpose": "Stay running until Vardr stops it",
        "cwd": cwd,
        "target": {"type":"command","argv":["/bin/sh","-c",
            "trap 'echo got-term; exit 0' TERM; echo started $$; while :; do sleep 0.1; done"]},
        "schedule": {"type":"continuous"}
    })
}

fn latest(home: &Home, id: &str) -> Option<Run> {
    home.runs(id).into_iter().next()
}

fn is_running(home: &Home, id: &str) -> bool {
    if !latest(home, id).is_some_and(|run| run.status == "running") {
        return false;
    }
    // `logs` falls back to an earlier run before the new process creates its log file.
    let logs = home.logs(id);
    !logs.starts_with("Showing run ") && logs.contains("started ")
}

fn stopped_because(home: &Home, id: &str, reason: &str) -> bool {
    latest(home, id).is_some_and(|run| {
        run.status == "stopped" && run.error.as_deref() == Some(reason) && run.finished_at.is_some()
    })
}

/// The PID the current process of a `watcher` job printed when it started.
fn watcher_pid(home: &Home, id: &str) -> i32 {
    let logs = home.logs(id);
    let (_, rest) = logs.rsplit_once("started ").expect("a started watcher");
    rest.split_whitespace().next().unwrap().parse().unwrap()
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Waits for an edit to replace the process `old` with a new one running
/// `definition`, as run number `runs`; returns the new PID.
fn restarted_after(home: &Home, id: &str, runs: usize, old: i32, definition: &Value) -> i32 {
    until(
        "an edit to restart the process",
        Duration::from_secs(20),
        || {
            let all = home.runs(id);
            all.len() == runs
                && all[1].status == "stopped"
                && all[1].error.as_deref() == Some("definition changed")
                && is_running(home, id)
        },
    );
    assert_eq!(
        latest(home, id).unwrap().job_revision,
        definition["revision"]
    );
    let pid = watcher_pid(home, id);
    assert_ne!(pid, old);
    assert!(!alive(old));
    pid
}

#[test]
fn continuous_job_follows_pause_resume_edit_and_remove_without_using_concurrency() {
    let home = Home::new(1_048_576);
    // Non-command targets and malformed windows are rejected before saving.
    let mut agent = watcher("agent", &home.cwd);
    agent["target"] = json!({"type":"codex"});
    agent["prompt"] = json!("Watch forever");
    let path = home.cwd.join("agent.json");
    std::fs::write(&path, agent.to_string()).unwrap();
    let rejected = home.cli(&["put", path.to_str().unwrap()]);
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("continuous jobs need a command target")
    );

    home.put(watcher("watcher", &home.cwd));
    for bad in [
        &["--for", "7"][..],
        &["--for", "0d"],
        &["--until", "2000-01-01T00:00:00Z"],
    ] {
        let mut args = vec!["schedule", "watcher", "--continuous"];
        args.extend_from_slice(bad);
        assert!(!home.cli(&args).status.success(), "{bad:?}");
    }
    // An occurrence job due now still runs at the default concurrency of one.
    let mut interval: Value = home.put(json!({
        "id":"tick", "name":"Tick", "purpose":"Prove continuous jobs leave concurrency free",
        "cwd":home.cwd, "target":{"type":"command","argv":["/bin/echo","tick"]},
        "schedule":{"type":"interval","seconds":10}
    }));
    interval["updated_at"] = json!(Utc::now() - chrono::Duration::seconds(15));
    write_json(&home.root.join("jobs/tick.json"), &interval).unwrap();

    let _scheduler = home.serve();
    until("the watcher to start", Duration::from_secs(20), || {
        is_running(&home, "watcher")
    });
    until("the interval job", Duration::from_secs(20), || {
        latest(&home, "tick").is_some_and(|run| run.status == "succeeded")
    });
    assert!(is_running(&home, "watcher"));
    let error = String::from_utf8(home.cli(&["run", "watcher"]).stderr).unwrap();
    assert!(error.contains("is continuous"), "{error}");

    home.ok(&["pause", "watcher"]);
    until("pause to stop the process", Duration::from_secs(20), || {
        stopped_because(&home, "watcher", "paused")
    });
    assert!(home.logs("watcher").contains("got-term"), "SIGTERM first");
    thread::sleep(Duration::from_secs(3));
    assert_eq!(home.runs("watcher").len(), 1, "a paused job stays stopped");

    home.ok(&["resume", "watcher"]);
    until(
        "resume to start a new process",
        Duration::from_secs(20),
        || home.runs("watcher").len() == 2 && is_running(&home, "watcher"),
    );
    let pid = watcher_pid(&home, "watcher");
    let resumed_revision = latest(&home, "watcher").unwrap().job_revision;
    // A new run window and new metadata apply to the running process.
    let edited = home.ok(&["schedule", "watcher", "--continuous", "--for", "1h"]);
    let window = edited["schedule"]["until"].as_str().unwrap();
    let window: chrono::DateTime<Utc> = window.parse().unwrap();
    assert!(
        (window - Utc::now() - chrono::Duration::hours(1))
            .num_seconds()
            .abs()
            < 60
    );
    let mut renamed = edited.clone();
    renamed["name"] = json!("Renamed watcher");
    renamed["purpose"] = json!("Keep running through metadata edits");
    let renamed = home.put(renamed);
    // The scheduler checks definitions every two seconds.
    thread::sleep(Duration::from_secs(5));
    assert_eq!(home.runs("watcher").len(), 2, "no restart for these edits");
    assert!(is_running(&home, "watcher"));
    assert_eq!(watcher_pid(&home, "watcher"), pid);
    assert_eq!(
        latest(&home, "watcher").unwrap().job_revision,
        resumed_revision
    );

    // A new environment or working directory needs a new process.
    let mut changed = renamed.clone();
    changed["target"]["env"] = json!({"MODE":"changed"});
    let changed = home.put(changed);
    let pid = restarted_after(&home, "watcher", 3, pid, &changed);
    let elsewhere = home.cwd.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let mut moved = changed.clone();
    moved["cwd"] = json!(elsewhere);
    let moved = home.put(moved);
    restarted_after(&home, "watcher", 4, pid, &moved);

    let started = Instant::now();
    assert_eq!(
        home.ok(&["remove", "watcher"]),
        json!({"removed":"watcher"})
    );
    assert!(started.elapsed() < Duration::from_secs(18));
    assert!(!home.root.join("jobs/watcher.json").exists());
    assert!(!home.root.join("runs/watcher").exists());
    // The process ended before its history was deleted, and nothing recreated it.
    thread::sleep(Duration::from_secs(3));
    assert!(!home.root.join("runs/watcher").exists());
}

#[test]
fn crashing_job_restarts_with_backoff_reports_a_loop_and_investigates_once() {
    let home = Home::new(1_048_576);
    home.put(json!({
        "id":"crasher", "name":"Crasher", "purpose":"Exit immediately to exercise restarts",
        "cwd":home.cwd,
        "target":{"type":"command","argv":["/bin/sh","-c","echo attempt; exit 3"]},
        "schedule":{"type":"continuous"},
        "investigation":{"enabled":true,"cooldown_seconds":3600,
            "target":{"type":"command","argv":["/bin/sh","-c","cat >/dev/null; echo diagnosed"]}}
    }));
    // A clean exit restarts too, and is never investigated.
    home.put(json!({
        "id":"quitter", "name":"Quitter", "purpose":"Exit cleanly to exercise restarts",
        "cwd":home.cwd,
        "target":{"type":"command","argv":["/bin/echo","done"]},
        "schedule":{"type":"continuous"},
        "investigation":{"enabled":true,"cooldown_seconds":0,
            "target":{"type":"command","argv":["/bin/sh","-c","cat >/dev/null; echo diagnosed"]}}
    }));
    let _scheduler = home.serve();
    until("a reported crash loop", Duration::from_secs(30), || {
        home.service_errors()["job:crasher"]
            .as_str()
            .is_some_and(|e| e.contains("exited 3 times in a row"))
    });
    // Waiting out a restart backoff is not running.
    until(
        "running to leave out jobs waiting to restart",
        Duration::from_secs(20),
        || {
            let state = read_json::<Value>(&home.root.join("service.json")).unwrap();
            state["errors"].get("job:crasher").is_some()
                && !state["running"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("crasher"))
        },
    );
    let runs = home.runs("crasher");
    assert!(runs.len() >= 3);
    let failed: Vec<_> = runs.iter().filter(|run| run.status == "failed").collect();
    assert!(failed.len() >= 3);
    // Backoff: 1 s, then 2 s between the first three starts.
    let mut starts: Vec<_> = failed.iter().map(|run| run.started_at).collect();
    starts.sort();
    assert!(
        (starts[2] - starts[0]).num_milliseconds() >= 2900,
        "{starts:?}"
    );
    // The first failure is investigated; the cooldown covers later ones.
    until("the investigation", Duration::from_secs(20), || {
        home.runs("crasher").iter().any(|run| {
            run.investigation
                .as_ref()
                .is_some_and(|i| i.status == "succeeded")
        })
    });
    let statuses: Vec<_> = home
        .runs("crasher")
        .iter()
        .filter_map(|run| Some(run.investigation.as_ref()?.status.clone()))
        .collect();
    assert_eq!(statuses.iter().filter(|s| *s == "succeeded").count(), 1);
    assert!(statuses.iter().any(|s| s == "cooldown"), "{statuses:?}");

    let quits = home.runs("quitter");
    assert!(quits.len() >= 3, "{}", quits.len());
    assert!(quits.iter().all(|run| run.investigation.is_none()));
    assert!(
        quits
            .iter()
            .filter(|run| run.finished_at.is_some())
            .all(|run| run.status == "succeeded")
    );

    home.ok(&["pause", "quitter"]);
    home.ok(&["pause", "crasher"]);
    until(
        "the crash loop report to clear",
        Duration::from_secs(20),
        || {
            home.service_errors().get("job:crasher").is_none()
                && read_json::<Value>(&home.root.join("service.json")).unwrap()["running"]
                    == json!([])
        },
    );
}

#[test]
fn run_window_and_scheduler_restarts_keep_their_meaning() {
    let home = Home::new(4096);
    // Fill more than two log limits before waiting, so the log rotates.
    let mut job = watcher("window", &home.cwd);
    job["target"]["argv"][2] = json!(
        "trap 'echo got-term; exit 0' TERM; seq 1 5000; echo started $$; while :; do sleep 0.1; done"
    );
    home.put(job);
    let mut scheduler = home.serve();
    until("the job to start", Duration::from_secs(20), || {
        is_running(&home, "window")
    });
    let logs = home.logs("window");
    assert!(logs.starts_with("[Vardr: this log rotated"), "{logs}");
    assert!(logs.len() < 8400, "{}", logs.len());
    assert!(logs.contains("\n5000\nstarted"));

    // Scheduler shutdown stops the process gracefully; a restart resumes it.
    scheduler.stop();
    assert!(stopped_because(&home, "window", "scheduler stopped"));
    assert!(home.logs("window").contains("got-term"));
    let mut scheduler = home.serve();
    until(
        "the restarted scheduler to resume the job",
        Duration::from_secs(20),
        || home.runs("window").len() == 2 && is_running(&home, "window"),
    );

    // A window ends at its wall-clock deadline and survives scheduler restarts.
    let ends = Utc::now() + chrono::Duration::seconds(5);
    home.ok(&[
        "schedule",
        "window",
        "--continuous",
        "--until",
        &ends.to_rfc3339(),
    ]);
    until("the window to end", Duration::from_secs(30), || {
        stopped_because(&home, "window", "run window ended")
    });
    let finished = latest(&home, "window").unwrap().finished_at.unwrap();
    assert!(finished >= ends, "{finished} before {ends}");
    let count = home.runs("window").len();
    scheduler.stop();
    let _scheduler = home.serve();
    thread::sleep(Duration::from_secs(4));
    assert_eq!(
        home.runs("window").len(),
        count,
        "an ended window stays ended"
    );
    let resumed = home.cli(&["resume", "window"]);
    assert!(String::from_utf8_lossy(&resumed.stderr).contains("run window ended"));
}

#[test]
fn a_killed_scheduler_leaves_no_duplicate_process() {
    let home = Home::new(1_048_576);
    let mut job = watcher("orphan", &home.cwd);
    // Marks go to files: the output pipe dies with a killed scheduler. The shell
    // reports its terminated `sleep` there, so it ignores SIGPIPE to reach its trap.
    job["target"]["argv"][2] = json!(
        r#"trap '' PIPE; trap 'echo $$ >> "$MARKS/terms"; exit 0' TERM; echo $$ >> "$MARKS/pids"; echo started $$; while :; do sleep 0.1; done"#
    );
    job["target"]["env"] = json!({ "MARKS": home.cwd });
    home.put(job);
    let marks = |name: &str| -> Vec<i32> {
        std::fs::read_to_string(home.cwd.join(name))
            .unwrap_or_default()
            .lines()
            .map(|line| line.parse().unwrap())
            .collect()
    };
    let state = || read_json::<Value>(&home.root.join("state/orphan.json")).unwrap();

    let mut killed = home.serve();
    until("the watcher to start", Duration::from_secs(20), || {
        is_running(&home, "orphan")
    });
    let old = watcher_pid(&home, "orphan");
    assert_eq!(state()["supervised"]["pid"], json!(old));
    let mut child = killed.0.take().unwrap();
    unsafe {
        libc::kill(child.id() as i32, libc::SIGKILL);
    }
    child.wait().unwrap();
    thread::sleep(Duration::from_millis(500));
    assert!(alive(old), "SIGKILL bypasses the scheduler's cleanup");

    // The next scheduler stops the orphan gracefully before starting a new process.
    let mut scheduler = home.serve();
    until(
        "the restarted scheduler to replace the orphan",
        Duration::from_secs(30),
        || marks("pids").len() == 2 && is_running(&home, "orphan"),
    );
    assert_eq!(marks("terms"), [old]);
    until("the orphan to exit", Duration::from_secs(5), || !alive(old));
    let new = watcher_pid(&home, "orphan");
    assert_eq!(marks("pids"), [old, new]);
    assert_eq!(state()["supervised"]["pid"], json!(new));
    let runs = home.runs("orphan");
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].status, "interrupted");
    thread::sleep(Duration::from_secs(3));
    assert_eq!(marks("pids").len(), 2, "exactly one process");
    assert!(alive(new));

    // A clean stop leaves nothing to recover.
    scheduler.stop();
    assert!(stopped_because(&home, "orphan", "scheduler stopped"));
    assert!(state().get("supervised").is_none());
    assert_eq!(marks("terms"), [old, new]);

    // Removing the job while no scheduler runs stops an orphan rather than
    // forgetting it with the job's state.
    let mut killed = home.serve();
    until("the third process", Duration::from_secs(20), || {
        marks("pids").len() == 3 && is_running(&home, "orphan")
    });
    let last = watcher_pid(&home, "orphan");
    let mut child = killed.0.take().unwrap();
    unsafe {
        libc::kill(child.id() as i32, libc::SIGKILL);
    }
    child.wait().unwrap();
    assert!(alive(last));
    assert_eq!(home.ok(&["remove", "orphan"]), json!({"removed":"orphan"}));
    assert_eq!(marks("terms"), [old, new, last]);
    until("the orphan to exit", Duration::from_secs(5), || {
        !alive(last)
    });
}

#[test]
fn dashboard_refuses_runs_and_stale_deletes_and_once_skips_continuous_jobs() {
    use reqwest::blocking::Client;
    use std::io::{BufRead, BufReader};
    let home = Home::new(1_048_576);
    let saved = home.put(watcher("watcher", &home.cwd));
    // A single `--once` pass never starts a continuous process.
    home.ok(&["serve", "--once"]);
    assert!(home.runs("watcher").is_empty());

    let mut child = Command::new(bin())
        .arg("--home")
        .arg(&home.root)
        .args(["ui", "--port", "0"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let _dashboard = Scheduler(Some(child));
    let url = line.trim().strip_prefix("Vardr dashboard: ").unwrap();
    let token = url.split("token=").nth(1).unwrap();
    let base = url.split("/?").next().unwrap();
    let client = Client::new();
    let post = |path: &str, body: Value| {
        let response = client
            .post(format!("{base}{path}"))
            .header("X-Vardr-Token", token)
            .header("Host", base.trim_start_matches("http://"))
            .json(&body)
            .send()
            .unwrap();
        (
            response.status().as_u16(),
            response.json::<Value>().unwrap(),
        )
    };
    let (status, body) = post("/api/run", json!({"id":"watcher"}));
    assert_eq!(status, 400);
    assert!(
        body["error"].as_str().unwrap().contains("is continuous"),
        "{body}"
    );

    // A stale revision is refused without pausing the job.
    let revision = saved["revision"].as_u64().unwrap();
    let (status, body) = post(
        "/api/remove",
        json!({"id":"watcher","revision":revision + 1}),
    );
    assert_eq!(status, 400);
    assert!(
        body["error"].as_str().unwrap().contains("changed"),
        "{body}"
    );
    assert_eq!(home.ok(&["show", "watcher"])["enabled"], true);
    let (status, body) = post("/api/remove", json!({"id":"watcher","revision":revision}));
    assert_eq!((status, body), (200, json!({"removed":"watcher"})));
    assert!(!home.root.join("jobs/watcher.json").exists());
}

#[test]
fn remove_deletes_an_enabled_continuous_job_whose_definition_no_longer_validates() {
    let home = Home::new(1_048_576);
    let mut saved = home.put(watcher("broken-watcher", &home.cwd));
    let revision = saved["revision"].as_u64().unwrap();
    // Valid JSON, enabled and continuous, but fails `Job::validate()`.
    saved["purpose"] = json!("");
    write_json(&home.root.join("jobs/broken-watcher.json"), &saved).unwrap();

    // Dashboard/bridge revision checks still apply.
    let stale = vardr::supervisor::remove(&home.store, "broken-watcher", Some(revision + 1))
        .unwrap_err()
        .to_string();
    assert!(stale.contains("changed since"), "{stale}");
    assert!(home.root.join("jobs/broken-watcher.json").exists());

    assert_eq!(
        home.ok(&["remove", "broken-watcher"]),
        json!({"removed": "broken-watcher"})
    );
    assert!(!home.root.join("jobs/broken-watcher.json").exists());
    // Recreating with the same ID continues its revision counter.
    let recreated = home.put(watcher("broken-watcher", &home.cwd));
    assert_eq!(recreated["revision"].as_u64().unwrap(), revision + 1);
}
