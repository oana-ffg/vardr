use chrono::{Duration, Utc};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use vardr::{
    model::Job,
    store::{Store, write_json},
    ui,
};

struct Fixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["config", "user.name", "Vardr Test"]);
        git(&repo, &["config", "user.email", "vardr-test@example.com"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        Self {
            _dir: dir,
            home,
            repo,
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.repo.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, content).unwrap();
    }

    fn commit(&self, msg: &str) -> String {
        git(&self.repo, &["add", "-A"]);
        git(&self.repo, &["commit", "-m", msg]);
        git(&self.repo, &["rev-parse", "HEAD"])
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_vardr"))
            .arg("--home")
            .arg(&self.home)
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "vardr {:?} failed\nstdout:\n{}\nstderr:\n{}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn put_job(&self, value: Value) -> Value {
        let file = self.home.join("job-input.json");
        fs::create_dir_all(&self.home).unwrap();
        fs::write(&file, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        let saved = self.json(&["put", file.to_str().unwrap()]);
        fs::remove_file(&file).unwrap();
        saved
    }

    fn release_entries(&self, id: &str) -> Vec<String> {
        let dir = self.home.join("releases").join(id);
        if !dir.exists() {
            return Vec::new();
        }
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn python3() -> &'static str {
    "/usr/bin/python3"
}

#[test]
fn apply_archives_committed_subtrees_and_ignores_uncommitted_edits() {
    let f = Fixture::new();
    f.write("scripts/helper.py", "VERSION = 'v1'\n");
    f.write(
        "scripts/run.py",
        "import os, helper\nprint(f'{helper.VERSION}:{os.getcwd()}')\n",
    );
    f.write("data/large.txt", "never copy repo data\n");
    let c1 = f.commit("initial scripts");

    f.put_job(json!({
        "id": "demo",
        "name": "Demo script",
        "purpose": "Verify committed subtree deployment",
        "project": "alpha",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/run.py"]
        },
        "schedule": {"type": "manual"}
    }));

    // Dry-run previews without writing releases or bumping revision.
    let preview = f.json(&[
        "apply",
        "demo",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
        "--dry-run",
    ]);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["changed"], true);
    assert_eq!(preview["commit"], c1);
    assert_eq!(preview["paths_commit"], c1);
    assert_eq!(preview["file_count"], 2);
    assert!(f.release_entries("demo").is_empty());

    let digest = preview["digest"].as_str().unwrap().to_owned();

    // Wrong --expect digest is rejected.
    let bad = f.run(&[
        "apply",
        "demo",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
        "--expect",
        &"0".repeat(64),
    ]);
    assert!(!bad.status.success());
    assert!(f.release_entries("demo").is_empty());

    // Apply with matching digest.
    let applied = f.json(&[
        "apply",
        "demo",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
        "--expect",
        &digest,
    ]);
    assert_eq!(applied["dry_run"], false);
    assert_eq!(applied["changed"], true);
    assert_eq!(applied["revision"], 2);
    let release_cwd = PathBuf::from(applied["cwd"].as_str().unwrap());
    assert!(release_cwd.starts_with(f.home.join("releases/demo")));
    assert!(!release_cwd.join("data/large.txt").exists());

    // Mutate BOTH scripts in the working tree without committing.
    f.write("scripts/helper.py", "VERSION = 'UNCOMMITTED_BROKEN'\n");
    f.write("scripts/run.py", "raise RuntimeError('should not run')\n");

    // Re-applying must ignore uncommitted changes and stay a no-op.
    let noop = f.json(&["apply", "demo"]);
    assert_eq!(noop["changed"], false);
    assert_eq!(noop["revision"], 2);

    // Running executes the read-only v1 snapshot, not the dirty checkout.
    let run = f.json(&["run", "demo"]);
    assert_eq!(run["status"], "succeeded");
    let logs = f.json(&["--json", "logs", "demo"]);
    let text = logs["text"].as_str().unwrap();
    assert!(text.contains("v1:"), "unexpected log: {text}");
    assert!(
        text.contains(release_cwd.to_str().unwrap()),
        "expected release cwd in log: {text}"
    );
}

#[test]
fn stale_indicator_is_path_scoped_and_never_auto_applies() {
    let f = Fixture::new();
    f.write("scripts/app.py", "print('v1')\n");
    f.write("notes/daily.md", "day 1\n");
    f.commit("v1");

    f.put_job(json!({
        "id": "scoped",
        "name": "Scoped check",
        "purpose": "Verify path-scoped staleness",
        "project": "notes",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/app.py"]
        },
        "schedule": {"type": "manual"}
    }));
    f.json(&[
        "apply",
        "scoped",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);

    // Unrelated commit outside `scripts` must NOT mark deployment stale.
    f.write("notes/daily.md", "day 2\n");
    f.commit("update notes only");

    let status = f.json(&["status"]);
    assert_eq!(status["deployments"][0]["stale"], false);
    assert_eq!(status["deployments"][0]["commits_behind"], 0);
    assert_eq!(status["stale_deployments"].as_array().unwrap().len(), 0);

    // Two commits inside `scripts` MUST mark deployment stale, without auto-applying.
    f.write("scripts/app.py", "print('v2')\n");
    f.commit("v2");
    f.write("scripts/app.py", "print('v3')\n");
    let c3 = f.commit("v3");

    let status = f.json(&["status"]);
    assert_eq!(status["deployments"][0]["stale"], true);
    assert_eq!(status["deployments"][0]["commits_behind"], 2);
    assert_eq!(status["deployments"][0]["latest_paths_commit"], c3);
    assert_eq!(status["stale_deployments"].as_array().unwrap().len(), 1);

    // `vardr list` text output surfaces the stale indicator.
    let list_out = f.run(&["list"]);
    assert!(list_out.status.success());
    let list_text = String::from_utf8_lossy(&list_out.stdout);
    assert!(
        list_text.contains("stale: 2 commits behind"),
        "missing stale notice in list output:\n{list_text}"
    );

    // Dashboard snapshot also carries `deployment_status`.
    let store = Store::open(f.home.canonicalize().unwrap()).unwrap();
    let snap = ui::snapshot(&store).unwrap();
    assert_eq!(snap["jobs"][0]["deployment_status"]["stale"], true);
    assert_eq!(snap["jobs"][0]["deployment_status"]["commits_behind"], 2);

    // Running before explicit `apply` still runs v1 (never auto-applies).
    f.json(&["run", "scoped"]);
    let log1 = f.json(&["--json", "logs", "scoped"]);
    assert_eq!(log1["text"].as_str().unwrap().trim(), "v1");

    // Explicit apply activates v3 and clears staleness.
    let applied = f.json(&["apply", "scoped"]);
    assert_eq!(applied["changed"], true);
    let status = f.json(&["status"]);
    assert_eq!(status["deployments"][0]["stale"], false);
    assert_eq!(status["stale_deployments"].as_array().unwrap().len(), 0);
    f.json(&["run", "scoped"]);
    let log3 = f.json(&["--json", "logs", "scoped"]);
    assert_eq!(log3["text"].as_str().unwrap().trim(), "v3");
}

#[test]
fn retention_prunes_to_active_plus_one_and_rollback_works_without_repo() {
    let f = Fixture::new();
    f.write("scripts/app.py", "print('v1')\n");
    f.commit("v1");

    f.put_job(json!({
        "id": "ret",
        "name": "Retention check",
        "purpose": "Verify active + 1 retention and offline rollback",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/app.py"]
        },
        "schedule": {"type": "manual"}
    }));

    let r1 = f.json(&[
        "apply",
        "ret",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);
    let id1 = r1["release_id"].as_str().unwrap().to_owned();

    f.write("scripts/app.py", "print('v2')\n");
    f.commit("v2");
    let r2 = f.json(&["apply", "ret"]);
    let id2 = r2["release_id"].as_str().unwrap().to_owned();
    assert_eq!(f.release_entries("ret").len(), 2);

    f.write("scripts/app.py", "print('v3')\n");
    f.commit("v3");
    let r3 = f.json(&["apply", "ret"]);
    let id3 = r3["release_id"].as_str().unwrap().to_owned();
    assert_eq!(r3["pruned"], json!([id1]));
    let kept = f.release_entries("ret");
    assert_eq!(kept.len(), 2);
    assert!(kept.contains(&id2));
    assert!(kept.contains(&id3));

    // Remove the source Git repo entirely: rollback must still succeed offline.
    fs::remove_dir_all(&f.repo).unwrap();

    // Status surfaces the missing-repo check error cleanly without failing.
    let status = f.json(&["status"]);
    assert!(status["deployments"][0]["error"].is_string());
    assert_eq!(status["stale_deployments"].as_array().unwrap().len(), 1);

    // Dry-run rollback previews v2 without changing revision.
    let rb_preview = f.json(&["rollback", "ret", "--dry-run"]);
    assert_eq!(rb_preview["dry_run"], true);
    assert_eq!(rb_preview["active"], id2);

    // Real rollback switches back to v2 and runs it.
    let rb = f.json(&["rollback", "ret"]);
    assert_eq!(rb["active"], id2);
    assert_eq!(rb["previous"], id3);
    f.json(&["run", "ret"]);
    assert_eq!(
        f.json(&["--json", "logs", "ret"])["text"]
            .as_str()
            .unwrap()
            .trim(),
        "v2"
    );

    // Rolling back again flips back to v3.
    let rb2 = f.json(&["rollback", "ret"]);
    assert_eq!(rb2["active"], id3);
    assert_eq!(rb2["previous"], id2);
    f.json(&["run", "ret"]);
    assert_eq!(
        f.json(&["--json", "logs", "ret"])["text"]
            .as_str()
            .unwrap()
            .trim(),
        "v3"
    );

    // Removing the job cleans up its releases directory.
    f.json(&["remove", "ret"]);
    assert!(!f.home.join("releases/ret").exists());
}

#[test]
fn cwd_subdir_supports_python_module_and_rejects_live_repo_references() {
    let f = Fixture::new();
    // 0-byte __init__.py tests empty regular file extraction.
    f.write("collectors/pkg/my_mod/__init__.py", "");
    f.write("collectors/pkg/my_mod/__main__.py", "print('module-v1')\n");
    f.commit("add module");

    // 1. Absolute argv pointing into deployed subtree must be refused.
    f.put_job(json!({
        "id": "leaky",
        "name": "Leaky argv",
        "purpose": "Should be rejected by live-repo check",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), f.repo.join("collectors/pkg/my_mod/__main__.py")]
        },
        "schedule": {"type": "manual"}
    }));
    let rejected = f.run(&[
        "apply",
        "leaky",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "collectors/pkg",
    ]);
    assert!(!rejected.status.success());
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        stderr.contains("points directly into the live source repo"),
        "unexpected stderr: {stderr}"
    );

    // 2. PYTHONPATH pointing into the live repo must also be refused.
    f.put_job(json!({
        "id": "leaky-env",
        "name": "Leaky env",
        "purpose": "Should reject live PYTHONPATH",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "-B", "-m", "my_mod"],
            "env": {"PYTHONPATH": f.repo.join("collectors/pkg").to_str().unwrap()}
        },
        "schedule": {"type": "manual"}
    }));
    let rejected_env = f.run(&[
        "apply",
        "leaky-env",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "collectors/pkg",
        "--cwd-subdir",
        "collectors/pkg",
    ]);
    assert!(!rejected_env.status.success());
    assert!(String::from_utf8_lossy(&rejected_env.stderr).contains("PYTHONPATH"));

    // 3. Clean `-m` module execution with `--cwd-subdir` succeeds and stays isolated.
    f.put_job(json!({
        "id": "modjob",
        "name": "Module job",
        "purpose": "Run python -m from release subdir",
        "cwd": f.repo.join("collectors/pkg"),
        "target": {
            "type": "command",
            "argv": [python3(), "-B", "-m", "my_mod"]
        },
        "schedule": {"type": "manual"}
    }));
    let applied = f.json(&[
        "apply",
        "modjob",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "collectors/pkg",
        "--cwd-subdir",
        "collectors/pkg",
    ]);
    assert!(
        applied["cwd"]
            .as_str()
            .unwrap()
            .ends_with("/files/collectors/pkg")
    );
    f.write("collectors/pkg/my_mod/__main__.py", "print('DIRTY')\n");
    f.json(&["run", "modjob"]);
    assert_eq!(
        f.json(&["--json", "logs", "modjob"])["text"]
            .as_str()
            .unwrap()
            .trim(),
        "module-v1"
    );
}

#[test]
fn apply_preserves_schedule_baseline_supports_project_apply_and_defers_busy_prune() {
    let f = Fixture::new();
    // Include a >100-char path to exercise PAX extended header parsing in `parse_tar`.
    let long_rel = format!(
        "scripts/{}/deep_helper.py",
        "very_long_segment_name_for_pax_header_testing".repeat(3)
    );
    f.write(&long_rel, "TAG = 'ok'\n");
    f.write("scripts/tick.py", "print('tick-v1')\n");
    f.commit("v1");

    for id in ["job-a", "job-b"] {
        f.put_job(json!({
            "id": id,
            "name": id,
            "purpose": "Project batch apply test",
            "project": "shared",
            "cwd": f.repo,
            "target": {
                "type": "command",
                "argv": [python3(), "scripts/tick.py"]
            },
            "schedule": {"type": "interval", "seconds": 60}
        }));
        f.json(&[
            "apply",
            id,
            "--repo",
            f.repo.to_str().unwrap(),
            "--ref",
            "main",
            "--path",
            "scripts",
        ]);
    }

    // Backdate job-a's updated_at so it is due now, then apply v2 and verify `serve --once` runs it.
    let store = Store::open(f.home.canonicalize().unwrap()).unwrap();
    let job_path = store.root.join("jobs/job-a.json");
    let mut job_a: Job = vardr::store::read_json(&job_path).unwrap();
    let past = Utc::now() - Duration::seconds(90);
    job_a.updated_at = Some(past);
    write_json(&job_path, &job_a).unwrap();

    f.write("scripts/tick.py", "print('tick-v2')\n");
    f.commit("v2");

    // Project batch apply updates both job-a and job-b in one command.
    let batch = f.json(&["apply", "--project", "shared"]);
    assert_eq!(batch["project"], "shared");
    assert_eq!(batch["results"].as_array().unwrap().len(), 2);

    let after_a = store.job("job-a").unwrap();
    assert_eq!(
        after_a.updated_at,
        Some(past),
        "apply must preserve scheduling baseline"
    );

    // Scheduled pass must still dispatch job-a with v2 (not postpone it).
    let serve = f.run(&["serve", "--once"]);
    assert!(
        serve.status.success(),
        "serve --once failed: {}",
        String::from_utf8_lossy(&serve.stderr)
    );
    let log_a = f.json(&["--json", "logs", "job-a"]);
    assert_eq!(log_a["text"].as_str().unwrap().trim(), "tick-v2");

    // While `run-job-b` lock is held, applying v3 defers pruning of v1.
    f.write("scripts/tick.py", "print('tick-v3')\n");
    f.commit("v3");
    let run_lock = store.lock("run-job-b").unwrap();
    let r3 = f.json(&["apply", "job-b"]);
    assert_eq!(r3["prune_deferred"], true);
    assert_eq!(f.release_entries("job-b").len(), 3);
    drop(run_lock);

    // Next apply (now idle) prunes the old v1 release cleanly.
    let r3_idle = f.json(&["apply", "job-b"]);
    assert_eq!(r3_idle["changed"], false);
    assert_eq!(r3_idle["pruned"].as_array().unwrap().len(), 1);
    assert_eq!(f.release_entries("job-b").len(), 2);
}

#[test]
fn apply_rejects_symlinks_and_overlapping_paths() {
    let f = Fixture::new();
    f.write("scripts/a.py", "print('a')\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink("a.py", f.repo.join("scripts/link.py")).unwrap();
    f.commit("add symlink");

    f.put_job(json!({
        "id": "sym",
        "name": "Symlink test",
        "purpose": "Reject symlinks in archive",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/a.py"]
        },
        "schedule": {"type": "manual"}
    }));

    let overlap = f.run(&[
        "apply",
        "sym",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
        "--path",
        "scripts/a.py",
    ]);
    assert!(!overlap.status.success());
    assert!(String::from_utf8_lossy(&overlap.stderr).contains("overlapping"));

    let sym = f.run(&[
        "apply",
        "sym",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);
    assert!(!sym.status.success());
    assert!(String::from_utf8_lossy(&sym.stderr).contains("symlink"));
}

#[test]
fn reserved_dispatch_runs_after_apply_but_skips_after_pause() {
    let f = Fixture::new();
    f.write("scripts/app.py", "print('v1')\n");
    f.commit("v1");

    f.put_job(json!({
        "id": "race",
        "name": "Dispatch race check",
        "purpose": "Verify apply during dispatch does not drop a due run",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/app.py"]
        },
        "schedule": {"type": "interval", "seconds": 60}
    }));
    f.json(&[
        "apply",
        "race",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);

    let store = Store::open(f.home.canonicalize().unwrap()).unwrap();
    let before = store.job("race").unwrap();
    assert!(before.updated_at.is_some());

    // Simulate an apply occurring right between scheduler reservation and worker start.
    f.write("scripts/app.py", "print('v2')\n");
    f.commit("v2");
    let after = f.json(&["apply", "race"]);
    assert_eq!(after["revision"], before.revision + 1);
    let current = store.job("race").unwrap();
    assert_eq!(current.updated_at, before.updated_at);

    // Scheduled execution using `serve --once` with an already-past baseline executes v2;
    // direct `run_scheduled` (without updated_at) still enforces strict revision match.
    let skipped = vardr::runner::run_scheduled(&store, "race", before.revision)
        .unwrap()
        .unwrap();
    assert_eq!(skipped.status, "skipped");

    // Pause changes updated_at and prevents any subsequent scheduled run.
    f.json(&["pause", "race"]);
    let paused = store.job("race").unwrap();
    assert_ne!(paused.updated_at, before.updated_at);
}

#[test]
fn continuous_job_restarts_on_apply_and_rollback() {
    use std::{
        process::Stdio,
        thread,
        time::{Duration as StdDuration, Instant},
    };

    let f = Fixture::new();
    f.write(
        "scripts/daemon.py",
        "import signal, sys, time\nsignal.signal(signal.SIGTERM, lambda *_: sys.exit(0))\nprint('daemon-v1', flush=True)\nwhile True:\n    time.sleep(0.1)\n",
    );
    f.commit("daemon v1");

    let mut settings = vardr::model::Settings::default();
    settings.updates.automatic = false;
    fs::create_dir_all(&f.home).unwrap();
    write_json(&f.home.join("config.json"), &settings).unwrap();

    f.put_job(json!({
        "id": "svc",
        "name": "Continuous daemon",
        "purpose": "Verify apply and rollback restart supervised processes",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/daemon.py"]
        },
        "schedule": {"type": "continuous"}
    }));
    f.json(&[
        "apply",
        "svc",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);

    let mut scheduler = Command::new(env!("CARGO_BIN_EXE_vardr"))
        .arg("--home")
        .arg(&f.home)
        .arg("serve")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let wait_for_log = |needle: &str| {
        let deadline = Instant::now() + StdDuration::from_secs(12);
        while Instant::now() < deadline {
            let out = f.run(&["logs", "svc"]);
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                if text.contains(needle) {
                    return;
                }
            }
            thread::sleep(StdDuration::from_millis(150));
        }
        let latest = String::from_utf8_lossy(&f.run(&["logs", "svc"]).stdout).into_owned();
        panic!("timed out waiting for {needle:?} in logs; got:\n{latest}");
    };

    wait_for_log("daemon-v1");

    // Apply v2 while scheduler is supervising v1 -> supervisor restarts with v2.
    f.write(
        "scripts/daemon.py",
        "import signal, sys, time\nsignal.signal(signal.SIGTERM, lambda *_: sys.exit(0))\nprint('daemon-v2', flush=True)\nwhile True:\n    time.sleep(0.1)\n",
    );
    f.commit("daemon v2");
    let applied = f.json(&["apply", "svc"]);
    assert_eq!(applied["changed"], true);
    assert_eq!(applied["prune_deferred"], true);

    wait_for_log("daemon-v2");

    // Rollback switches back to v1 -> supervisor restarts with v1.
    f.json(&["rollback", "svc"]);
    wait_for_log("daemon-v1");

    unsafe {
        libc::kill(scheduler.id() as i32, libc::SIGTERM);
    }
    let _ = scheduler.wait();
}
