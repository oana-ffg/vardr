use chrono::{Duration, Utc};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration as StdDuration, Instant},
};
use vardr::{
    model::{Job, Settings},
    store::{Store, write_json},
    ui,
};

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let repo = root.join("repo");
        init_repo(&repo);
        Self {
            _dir: dir,
            root,
            home,
            repo,
        }
    }

    fn write(&self, rel: &str, content: &str) {
        write_file(&self.repo, rel, content);
    }

    fn commit(&self, msg: &str) -> String {
        commit_all(&self.repo, msg)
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
        let file = self.home.join(format!("job-{}.json", uuid::Uuid::new_v4()));
        fs::create_dir_all(&self.home).unwrap();
        fs::write(&file, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        let saved = self.json(&["put", file.to_str().unwrap()]);
        fs::remove_file(&file).unwrap();
        saved
    }

    fn put_job_raw(&self, value: Value) -> std::process::Output {
        let file = self.home.join(format!("job-{}.json", uuid::Uuid::new_v4()));
        fs::create_dir_all(&self.home).unwrap();
        fs::write(&file, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        let out = self.run(&["put", file.to_str().unwrap()]);
        let _ = fs::remove_file(&file);
        out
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

fn init_repo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-b", "main"]);
    git(repo, &["config", "user.name", "Vardr Test"]);
    git(repo, &["config", "user.email", "vardr-test@example.com"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
}

fn write_file(repo: &Path, rel: &str, content: &str) {
    let path = repo.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, content).unwrap();
}

fn commit_all(repo: &Path, msg: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-m", msg]);
    git(repo, &["rev-parse", "HEAD"])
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

struct SchedulerGuard(std::process::Child);
impl Drop for SchedulerGuard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGTERM);
            }
            let _ = self.0.wait();
        }
    }
}

#[test]
fn legacy_direct_run_mode_stays_unchanged_and_independent_of_snapshot_mode() {
    let f = Fixture::new();
    f.write("scripts/direct.py", "print('direct-v1')\n");
    f.write("scripts/snap.py", "print('snap-v1')\n");
    f.commit("initial");

    // Legacy direct-run job (no deployment field).
    let direct = f.put_job(json!({
        "id": "direct-job",
        "name": "Direct mode job",
        "purpose": "Continue running directly in configured cwd",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/direct.py"]
        },
        "schedule": {"type": "manual"}
    }));
    assert!(direct.get("deployment").is_none());

    // Snapshot-mode job in the same Vardr home.
    f.put_job(json!({
        "id": "snap-job",
        "name": "Snapshot mode job",
        "purpose": "Opted into immutable committed snapshots",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/snap.py"]
        },
        "schedule": {"type": "manual"}
    }));
    f.json(&[
        "apply",
        "snap-job",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);

    // Live edit in working tree affects direct-job immediately, never snap-job.
    f.write("scripts/direct.py", "print('direct-live-edit')\n");
    f.write("scripts/snap.py", "print('snap-live-edit')\n");

    f.json(&["run", "direct-job"]);
    assert_eq!(
        f.json(&["--json", "logs", "direct-job"])["text"]
            .as_str()
            .unwrap()
            .trim(),
        "direct-live-edit"
    );

    f.json(&["run", "snap-job"]);
    assert_eq!(
        f.json(&["--json", "logs", "snap-job"])["text"]
            .as_str()
            .unwrap()
            .trim(),
        "snap-v1"
    );

    // Direct job preserves its config untouched without any `deployment` key or stale warning.
    let shown = f.json(&["show", "direct-job"]);
    assert!(shown.get("deployment").is_none());
    assert_eq!(shown["cwd"], f.repo.to_str().unwrap());

    let listed = f.json(&["--json", "list"]);
    assert!(listed["deployments"].get("direct-job").is_none());
    assert!(listed["deployments"].get("snap-job").is_some());

    let store = Store::open(f.home.canonicalize().unwrap()).unwrap();
    let snap = ui::snapshot(&store).unwrap();
    let direct_entry = snap["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["job"]["id"] == "direct-job")
        .unwrap();
    assert!(direct_entry["deployment_status"].is_null());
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
    assert_eq!(applied["original_cwd"], f.repo.to_str().unwrap());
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
fn stale_indicator_is_path_scoped_handles_divergence_and_never_auto_applies() {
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

    // `vardr list --json` also exposes staleness (L4).
    let list_json = f.json(&["--json", "list"]);
    assert_eq!(list_json["deployments"]["scoped"]["stale"], true);
    assert_eq!(list_json["deployments"]["scoped"]["commits_behind"], 2);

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

    // Moving `main` backwards (L3) must report "diverged", NOT "0 commits behind".
    git(&f.repo, &["reset", "--hard", "HEAD~1"]);
    let div_status = f.json(&["status"]);
    assert_eq!(div_status["deployments"][0]["stale"], true);
    assert!(div_status["deployments"][0].get("commits_behind").is_none());
    let div_list = String::from_utf8_lossy(&f.run(&["list"]).stdout).into_owned();
    assert!(
        div_list.contains("stale: diverged"),
        "expected diverged notice, got:\n{div_list}"
    );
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

    // Plant a leftover .staging-* directory (L2) to confirm prune cleans it up safely.
    let stale_stage = f.home.join("releases/ret/.staging-abandoned");
    fs::create_dir_all(&stale_stage).unwrap();

    f.write("scripts/app.py", "print('v2')\n");
    f.commit("v2");
    let r2 = f.json(&["apply", "ret"]);
    let id2 = r2["release_id"].as_str().unwrap().to_owned();
    assert!(!stale_stage.exists());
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
fn cwd_subdir_and_live_repo_checks_catch_standalone_embedded_and_mismatched_paths() {
    let f = Fixture::new();
    // 0-byte __init__.py tests empty regular file extraction.
    f.write("collectors/pkg/my_mod/__init__.py", "");
    f.write("collectors/pkg/my_mod/__main__.py", "print('module-v1')\n");
    f.write("scripts/a.py", "print('a')\n");
    f.commit("add module and script");

    // 1. Standalone absolute argv pointing into deployed subtree must be refused.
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
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("points directly into the live source")
    );

    // 2. Embedded path in `sh -c "..."` and `--flag=/repo/...` must be refused (H4).
    f.put_job(json!({
        "id": "leaky-sh",
        "name": "Leaky shell",
        "purpose": "Reject embedded shell repo path",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": ["/bin/sh", "-c", format!("{} {}/scripts/a.py", python3(), f.repo.display())]
        },
        "schedule": {"type": "manual"}
    }));
    let rejected_sh = f.run(&[
        "apply",
        "leaky-sh",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);
    assert!(!rejected_sh.status.success());
    assert!(
        String::from_utf8_lossy(&rejected_sh.stderr).contains("live source repo reference"),
        "stderr: {}",
        String::from_utf8_lossy(&rejected_sh.stderr)
    );

    f.put_job(json!({
        "id": "leaky-flag",
        "name": "Leaky flag",
        "purpose": "Reject embedded --flag=/repo/... path",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/a.py", format!("--config={}/scripts/a.py", f.repo.display())]
        },
        "schedule": {"type": "manual"}
    }));
    let rejected_flag = f.run(&[
        "apply",
        "leaky-flag",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);
    assert!(!rejected_flag.status.success());
    assert!(String::from_utf8_lossy(&rejected_flag.stderr).contains("live source repo reference"));

    // 3. Relative argv that exists in current cwd (/repo/scripts) but not release root is rejected (M4).
    f.put_job(json!({
        "id": "missing-subdir",
        "name": "Missing subdir",
        "purpose": "Catch forgotten --cwd-subdir on first apply",
        "cwd": f.repo.join("scripts"),
        "target": {
            "type": "command",
            "argv": [python3(), "a.py"]
        },
        "schedule": {"type": "manual"}
    }));
    let rejected_sub = f.run(&[
        "apply",
        "missing-subdir",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);
    assert!(!rejected_sub.status.success());
    assert!(
        String::from_utf8_lossy(&rejected_sub.stderr).contains("pass --cwd-subdir"),
        "stderr: {}",
        String::from_utf8_lossy(&rejected_sub.stderr)
    );

    // 4. PYTHONPATH pointing into the live repo must also be refused.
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

    // 5. Clean `-m` module execution with `--cwd-subdir` succeeds and stays isolated.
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
fn git_fidelity_ignores_export_ignore_and_git_dir_and_rejects_submodules() {
    let f = Fixture::new();
    // Create a second repo to test inherited GIT_DIR/GIT_WORK_TREE injection (M2).
    let decoy = f.root.join("decoy");
    init_repo(&decoy);
    write_file(&decoy, "scripts/app.py", "print('DECOY')\n");
    commit_all(&decoy, "decoy");

    // Add .gitattributes with export-ignore and export-subst (M1).
    f.write(
        ".gitattributes",
        "scripts/ignored_helper.py export-ignore\nscripts/app.py export-subst\n",
    );
    f.write("scripts/ignored_helper.py", "TAG = 'kept'\n");
    f.write(
        "scripts/app.py",
        "import ignored_helper\nprint(ignored_helper.TAG, '$Format:%H$')\n",
    );
    f.commit("with gitattributes");

    f.put_job(json!({
        "id": "fid",
        "name": "Git fidelity test",
        "purpose": "Verify export-ignore/export-subst/GIT_DIR immunity",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/app.py"]
        },
        "schedule": {"type": "manual"}
    }));

    // Run `vardr apply` with GIT_DIR and GIT_WORK_TREE pointing at `decoy`!
    let out = Command::new(env!("CARGO_BIN_EXE_vardr"))
        .arg("--home")
        .arg(&f.home)
        .env("GIT_DIR", decoy.join(".git"))
        .env("GIT_WORK_TREE", &decoy)
        .args([
            "apply",
            "fid",
            "--repo",
            f.repo.to_str().unwrap(),
            "--ref",
            "main",
            "--path",
            "scripts",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "apply with GIT_DIR failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    f.json(&["run", "fid"]);
    let log = f.json(&["--json", "logs", "fid"])["text"]
        .as_str()
        .unwrap()
        .trim()
        .to_owned();
    assert_eq!(log, "kept $Format:%H$");

    // Add a gitlink (mode 160000 submodule) under scripts/ -> must be rejected (M1).
    let head_sha = git(&f.repo, &["rev-parse", "HEAD"]);
    git(
        &f.repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head_sha},scripts/submod"),
        ],
    );
    git(&f.repo, &["commit", "-m", "add gitlink"]);
    let sub_out = f.run(&["apply", "fid"]);
    assert!(!sub_out.status.success());
    assert!(
        String::from_utf8_lossy(&sub_out.stderr).contains("submodule"),
        "stderr: {}",
        String::from_utf8_lossy(&sub_out.stderr)
    );
}

#[test]
fn damaged_release_republishes_cwd_mismatch_rejected_and_rollback_preserves_moved_repo() {
    let f = Fixture::new();
    f.write("scripts/app.py", "print('v1')\n");
    f.commit("v1");

    f.put_job(json!({
        "id": "guard",
        "name": "Integrity and metadata guards",
        "purpose": "Verify M3, M5, M6",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/app.py"]
        },
        "schedule": {"type": "manual"}
    }));

    let r1 = f.json(&[
        "apply",
        "guard",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);
    let release_cwd = PathBuf::from(r1["cwd"].as_str().unwrap());

    // M3: Damage the active release by deleting scripts/app.py.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            release_cwd.join("scripts"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
    fs::remove_file(release_cwd.join("scripts/app.py")).unwrap();

    // Re-running `apply` must detect damage, republish, and make `run` succeed again.
    let repaired = f.json(&["apply", "guard"]);
    assert_eq!(repaired["changed"], true);
    f.json(&["run", "guard"]);
    assert_eq!(
        f.json(&["--json", "logs", "guard"])["text"]
            .as_str()
            .unwrap()
            .trim(),
        "v1"
    );

    // M5: `put` with cwd disagreeing with `deployment` must be rejected.
    let mut bad_job = f.json(&["show", "guard"]);
    bad_job["cwd"] = json!(f.repo);
    let bad_put = f.put_job_raw(bad_job.clone());
    assert!(!bad_put.status.success());
    assert!(
        String::from_utf8_lossy(&bad_put.stderr).contains("does not match active deployment"),
        "stderr: {}",
        String::from_utf8_lossy(&bad_put.stderr)
    );

    // M6: Move repo, apply v2 from new location, then rollback -> repo stays the new location!
    f.write("scripts/app.py", "print('v2')\n");
    f.commit("v2");
    let moved_repo = f.root.join("repo-moved");
    fs::rename(&f.repo, &moved_repo).unwrap();
    f.json(&["apply", "guard", "--repo", moved_repo.to_str().unwrap()]);
    f.json(&["rollback", "guard"]);
    let after_rb = f.json(&["show", "guard"]);
    assert_eq!(after_rb["deployment"]["repo"], moved_repo.to_str().unwrap());
    // Re-applying after rollback uses the moved repo cleanly.
    let reapplied = f.json(&["apply", "guard"]);
    assert_eq!(reapplied["changed"], true);

    // M5 (opt-out): Clearing `deployment` and restoring `cwd` returns cleanly to direct mode.
    let mut direct_again = f.json(&["show", "guard"]);
    direct_again.as_object_mut().unwrap().remove("deployment");
    direct_again["cwd"] = json!(moved_repo);
    let restored = f.put_job(direct_again);
    assert!(restored.get("deployment").is_none());
}

#[test]
fn project_apply_reports_partial_success_and_run_cleans_up_deferred_prune() {
    let f = Fixture::new();
    let other_repo = f.root.join("other-repo");
    init_repo(&other_repo);
    write_file(&other_repo, "scripts/b.py", "print('b-v1')\n");
    commit_all(&other_repo, "b v1");

    // Include a >100-char path as well.
    let long_rel = format!(
        "scripts/{}/deep_helper.py",
        "very_long_segment_name_for_path_testing".repeat(3)
    );
    f.write(&long_rel, "TAG = 'ok'\n");
    f.write("scripts/tick.py", "print('tick-v1')\n");
    f.commit("v1");

    f.put_job(json!({
        "id": "job-a",
        "name": "Job A",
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
        "job-a",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);

    f.put_job(json!({
        "id": "job-b",
        "name": "Job B",
        "purpose": "Second project job",
        "project": "shared",
        "cwd": &other_repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/b.py"]
        },
        "schedule": {"type": "manual"}
    }));
    f.json(&[
        "apply",
        "job-b",
        "--repo",
        other_repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);

    // Backdate job-a's updated_at so it is due now, then apply v2 and verify `serve --once` runs it.
    let store = Store::open(f.home.canonicalize().unwrap()).unwrap();
    let job_path = store.root.join("jobs/job-a.json");
    let mut job_a: Job = vardr::store::read_json(&job_path).unwrap();
    let past = Utc::now() - Duration::seconds(90);
    job_a.updated_at = Some(past);
    write_json(&job_path, &job_a).unwrap();

    f.write("scripts/tick.py", "print('tick-v2')\n");
    f.commit("v2");

    // Break job-b's source repo to test M7 partial success reporting in `--project`.
    fs::remove_dir_all(&other_repo).unwrap();
    let batch_out = f.run(&["apply", "--project", "shared"]);
    assert!(
        !batch_out.status.success(),
        "project apply must exit non-zero when one job fails"
    );
    let batch: Value = serde_json::from_slice(&batch_out.stdout).unwrap();
    let results = batch["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    let res_a = results.iter().find(|r| r["id"] == "job-a").unwrap();
    let res_b = results.iter().find(|r| r["id"] == "job-b").unwrap();
    assert_eq!(res_a["report"]["changed"], true);
    assert!(res_b["error"].is_string());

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
    assert_eq!(
        f.json(&["--json", "logs", "job-a"])["text"]
            .as_str()
            .unwrap()
            .trim(),
        "tick-v2"
    );

    // H3: While `run-job-a` lock is held, applying v3 defers pruning; then a normal `run`
    // automatically cleans up v1 once the run finishes (without needing another `apply`).
    f.write("scripts/tick.py", "print('tick-v3')\n");
    f.commit("v3");
    let run_lock = store.lock("run-job-a").unwrap();
    let r3 = f.json(&["apply", "job-a"]);
    assert_eq!(r3["prune_deferred"], true);
    assert_eq!(f.release_entries("job-a").len(), 3);
    drop(run_lock);

    f.json(&["run", "job-a"]);
    assert_eq!(
        f.release_entries("job-a").len(),
        2,
        "finished run must prune deferred old release"
    );
}

#[test]
fn apply_rejects_symlinks_overlapping_paths_and_missing_paths() {
    let f = Fixture::new();
    f.write("scripts/a.py", "print('a')\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink("a.py", f.repo.join("scripts/link.py")).unwrap();
    f.commit("add symlink");

    f.put_job(json!({
        "id": "sym",
        "name": "Symlink test",
        "purpose": "Reject symlinks, overlapping paths, and missing paths",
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

    let missing = f.run(&[
        "apply",
        "sym",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts/a.py",
        "--path",
        "does-not-exist",
    ]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("matched no tracked files"));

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
fn concurrent_applies_never_prune_active_release() {
    let f = Fixture::new();
    f.write("scripts/app.py", "print('v1')\n");
    f.commit("v1");

    f.put_job(json!({
        "id": "conc",
        "name": "Concurrent apply test",
        "purpose": "Verify H1 apply lock prevents stale prune",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/app.py"]
        },
        "schedule": {"type": "manual"}
    }));
    f.json(&[
        "apply",
        "conc",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);

    f.write("scripts/app.py", "print('v2')\n");
    f.commit("v2");

    // Launch two concurrent applies against the same job (H1).
    let bin = env!("CARGO_BIN_EXE_vardr");
    let home = f.home.clone();
    let h1 = thread::spawn(move || {
        Command::new(bin)
            .arg("--home")
            .arg(&home)
            .args(["apply", "conc"])
            .output()
            .unwrap()
    });
    let home2 = f.home.clone();
    let h2 = thread::spawn(move || {
        Command::new(bin)
            .arg("--home")
            .arg(&home2)
            .args(["apply", "conc"])
            .output()
            .unwrap()
    });
    let o1 = h1.join().unwrap();
    let o2 = h2.join().unwrap();
    assert!(
        o1.status.success(),
        "{}",
        String::from_utf8_lossy(&o1.stderr)
    );
    assert!(
        o2.status.success(),
        "{}",
        String::from_utf8_lossy(&o2.stderr)
    );

    // Active release must still exist and run cleanly.
    f.json(&["run", "conc"]);
    assert_eq!(
        f.json(&["--json", "logs", "conc"])["text"]
            .as_str()
            .unwrap()
            .trim(),
        "v2"
    );
    assert_eq!(f.release_entries("conc").len(), 2);
}

#[test]
fn continuous_job_restarts_and_prunes_old_releases_on_apply_and_rollback() {
    let f = Fixture::new();
    let make_daemon = |tag: &str| {
        format!(
            "import signal, sys, time\nsignal.signal(signal.SIGTERM, lambda *_: sys.exit(0))\nprint('{tag}', flush=True)\nwhile True:\n    time.sleep(0.1)\n"
        )
    };
    f.write("scripts/daemon.py", &make_daemon("daemon-v1"));
    f.commit("daemon v1");

    let mut settings = Settings::default();
    settings.updates.automatic = false;
    fs::create_dir_all(&f.home).unwrap();
    write_json(&f.home.join("config.json"), &settings).unwrap();

    f.put_job(json!({
        "id": "svc",
        "name": "Continuous daemon",
        "purpose": "Verify apply, rollback, and H3 automatic release pruning for continuous jobs",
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

    let _scheduler = SchedulerGuard(
        Command::new(env!("CARGO_BIN_EXE_vardr"))
            .arg("--home")
            .arg(&f.home)
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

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

    // Apply v2 and v3 while supervised -> supervisor must restart AND prune v1 (H3)!
    f.write("scripts/daemon.py", &make_daemon("daemon-v2"));
    f.commit("daemon v2");
    let a2 = f.json(&["apply", "svc"]);
    assert_eq!(a2["changed"], true);
    assert_eq!(a2["prune_deferred"], true);
    wait_for_log("daemon-v2");

    f.write("scripts/daemon.py", &make_daemon("daemon-v3"));
    f.commit("daemon v3");
    let a3 = f.json(&["apply", "svc"]);
    assert_eq!(a3["changed"], true);
    wait_for_log("daemon-v3");

    // Wait briefly for the post-exit prune to finish deleting v1.
    let deadline = Instant::now() + StdDuration::from_secs(5);
    while f.release_entries("svc").len() > 2 && Instant::now() < deadline {
        thread::sleep(StdDuration::from_millis(100));
    }
    assert_eq!(
        f.release_entries("svc").len(),
        2,
        "continuous job must retain only active + 1 rollback release, found: {:?}",
        f.release_entries("svc")
    );

    // Rollback switches back to v2 -> supervisor restarts with v2.
    f.json(&["rollback", "svc"]);
    wait_for_log("daemon-v2");
}

#[test]
fn m5_clearing_deployment_without_restoring_cwd_is_rejected_and_missing_release_rejected() {
    let f = Fixture::new();
    f.write("scripts/a.py", "print('ok')\n");
    f.commit("v1");

    f.put_job(json!({
        "id": "optout",
        "name": "Opt-out safety",
        "purpose": "Verify M5 opt-out guard",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/a.py"]
        },
        "schedule": {"type": "manual"}
    }));
    f.json(&[
        "apply",
        "optout",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);

    // Clearing `deployment` while leaving `cwd` under `releases/` must be rejected with original_cwd hint.
    let saved = f.json(&["show", "optout"]);
    let mut bad = saved.clone();
    bad.as_object_mut().unwrap().remove("deployment");
    let out = f.put_job_raw(bad);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("managed releases directory") && stderr.contains(f.repo.to_str().unwrap()),
        "expected managed releases error naming original_cwd, got: {stderr}"
    );

    // Removing the job and trying to re-import its old JSON (whose release is gone) must also fail.
    f.json(&["remove", "optout"]);
    let mut reimport = saved;
    reimport["revision"] = json!(0);
    let out2 = f.put_job_raw(reimport);
    assert!(!out2.status.success());
    assert!(
        String::from_utf8_lossy(&out2.stderr).contains("does not exist"),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
}

#[test]
fn h4_rejects_all_embedded_live_path_forms_while_allowing_non_deployed_subpaths() {
    let f = Fixture::new();
    f.write("scripts/a.py", "print('a')\n");
    f.write("data/input.json", "{}\n");
    f.commit("v1");

    let repo = f.repo.display();
    let bad_argvs: Vec<(&str, Vec<String>, &str)> = vec![
        (
            "cd-and",
            vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("cd {repo} && {} scripts/a.py", python3()),
            ],
            "scripts",
        ),
        (
            "env-c",
            vec![
                "/usr/bin/env".into(),
                "-C".into(),
                format!("{repo}"),
                python3().into(),
                "scripts/a.py".into(),
            ],
            "scripts",
        ),
        (
            "cd-scripts-no-space",
            vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("cd {repo}/scripts&&{} a.py", python3()),
            ],
            "scripts",
        ),
        (
            "pipe-no-space",
            vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("{} {repo}/scripts/a.py|cat", python3()),
            ],
            "scripts/a.py",
        ),
        (
            "double-slash",
            vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("{} {repo}//scripts/a.py", python3()),
            ],
            "scripts",
        ),
        (
            "file-uri",
            vec![
                python3().into(),
                "scripts/a.py".into(),
                format!("file://{repo}/scripts/a.py"),
            ],
            "scripts",
        ),
        (
            "short-opt",
            vec![
                python3().into(),
                format!("-I{repo}/scripts"),
                "scripts/a.py".into(),
            ],
            "scripts",
        ),
    ];

    for (id, argv, path) in bad_argvs {
        f.put_job(json!({
            "id": id,
            "name": id,
            "purpose": "H4 rejection case",
            "cwd": f.repo,
            "target": {"type": "command", "argv": argv},
            "schedule": {"type": "manual"}
        }));
        let out = f.run(&[
            "apply",
            id,
            "--repo",
            f.repo.to_str().unwrap(),
            "--ref",
            "main",
            "--path",
            path,
        ]);
        assert!(
            !out.status.success(),
            "case {id} unexpectedly succeeded:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // Legitimate non-deployed data subpath inside the repo MUST still be allowed.
    f.put_job(json!({
        "id": "data-arg-ok",
        "name": "External data arg",
        "purpose": "Non-deployed data path under repo stays allowed",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/a.py", format!("{repo}/data/input.json")]
        },
        "schedule": {"type": "manual"}
    }));
    let ok = f.json(&[
        "apply",
        "data-arg-ok",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);
    assert_eq!(ok["changed"], true);
}

#[test]
fn m3_repair_refuses_while_running_and_m4_dot_and_module_checks_work() {
    let f = Fixture::new();
    f.write("scripts/a.py", "import sys\nprint('ok', sys.argv[1:])\n");
    f.write("src/pkg/__init__.py", "");
    f.write("src/pkg/cli.py", "print('pkg-cli')\n");
    f.commit("v1");

    // M4: `.` argument MUST NOT be falsely rejected on first apply.
    f.put_job(json!({
        "id": "dot-arg",
        "name": "Dot arg job",
        "purpose": "Allow `.` relative argument on first apply",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/a.py", "."]
        },
        "schedule": {"type": "manual"}
    }));
    let applied = f.json(&[
        "apply",
        "dot-arg",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);
    assert_eq!(applied["changed"], true);
    let release_cwd = PathBuf::from(applied["cwd"].as_str().unwrap());

    // M4: `python3 -m pkg.cli` from cwd `/repo/src` without `--cwd-subdir src` MUST be rejected.
    f.put_job(json!({
        "id": "dotted-mod",
        "name": "Dotted module",
        "purpose": "Reject -m pkg.cli without --cwd-subdir",
        "cwd": f.repo.join("src"),
        "target": {
            "type": "command",
            "argv": [python3(), "-B", "-m", "pkg.cli"]
        },
        "schedule": {"type": "manual"}
    }));
    let bad_mod = f.run(&[
        "apply",
        "dotted-mod",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "src",
    ]);
    assert!(!bad_mod.status.success());
    assert!(String::from_utf8_lossy(&bad_mod.stderr).contains("--cwd-subdir"));

    // With `--cwd-subdir src`, it applies and runs cleanly.
    f.json(&[
        "apply",
        "dotted-mod",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "src",
        "--cwd-subdir",
        "src",
    ]);
    f.json(&["run", "dotted-mod"]);
    assert_eq!(
        f.json(&["--json", "logs", "dotted-mod"])["text"]
            .as_str()
            .unwrap()
            .trim(),
        "pkg-cli"
    );

    // M3: Damage active release of `dot-arg`, hold `run-dot-arg`, verify repair refuses cleanly.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            release_cwd.join("scripts"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
    fs::remove_file(release_cwd.join("scripts/a.py")).unwrap();

    let store = Store::open(f.home.canonicalize().unwrap()).unwrap();
    let run_lock = store.lock("run-dot-arg").unwrap();
    let busy_repair = f.run(&["apply", "dot-arg"]);
    assert!(!busy_repair.status.success());
    assert!(
        String::from_utf8_lossy(&busy_repair.stderr).contains("while job dot-arg is running"),
        "stderr: {}",
        String::from_utf8_lossy(&busy_repair.stderr)
    );
    drop(run_lock);

    // Once idle, repair succeeds atomically.
    let repaired = f.json(&["apply", "dot-arg"]);
    assert_eq!(repaired["changed"], true);
    f.json(&["run", "dot-arg"]);
    assert!(
        f.json(&["--json", "logs", "dot-arg"])["text"]
            .as_str()
            .unwrap()
            .contains("ok")
    );
}

#[test]
fn prune_error_keeps_successful_run_ok_and_git_replace_and_amend_divergence_handled() {
    let f = Fixture::new();
    f.write("scripts/a.py", "print('orig')\n");
    let c1 = f.commit("v1");

    // Nit: git replace ref must be ignored (--no-replace-objects).
    let fake_blob = Command::new("git")
        .arg("-C")
        .arg(&f.repo)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        fake_blob
            .stdin
            .as_ref()
            .unwrap()
            .write_all(b"print('REPLACED')\n")
            .unwrap();
    }
    let fake_out = fake_blob.wait_with_output().unwrap();
    let fake_oid = String::from_utf8_lossy(&fake_out.stdout).trim().to_owned();
    let real_oid = git(&f.repo, &["rev-parse", &format!("{c1}:scripts/a.py")]);
    git(&f.repo, &["replace", &real_oid, &fake_oid]);

    f.put_job(json!({
        "id": "pwarn",
        "name": "Prune warning and git replace",
        "purpose": "Verify prune failure does not fail run and --no-replace-objects works",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "scripts/a.py"]
        },
        "schedule": {"type": "manual"}
    }));
    f.json(&[
        "apply",
        "pwarn",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "scripts",
    ]);

    // Plant a symlink inside `.trash-bad` so `prune_while_run_locked` returns an error.
    let trash_bad = f.home.join("releases/pwarn/.trash-bad");
    fs::create_dir_all(&trash_bad).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("/tmp", trash_bad.join("link")).unwrap();

    // `vardr run` MUST still succeed (exit 0, status "succeeded") and execute `orig` (not REPLACED).
    let run = f.json(&["run", "pwarn"]);
    assert_eq!(run["status"], "succeeded");
    assert_eq!(
        f.json(&["--json", "logs", "pwarn"])["text"]
            .as_str()
            .unwrap()
            .trim(),
        "orig"
    );

    // L3: Rewriting history (`git commit --amend`) must report diverged (commits_behind: null), not "1 behind".
    f.write("scripts/a.py", "print('amended')\n");
    git(&f.repo, &["add", "-A"]);
    git(&f.repo, &["commit", "--amend", "-m", "amended v1"]);
    let st = f.json(&["status"]);
    assert_eq!(st["deployments"][0]["stale"], true);
    assert!(st["deployments"][0].get("commits_behind").is_none());
    let list_text = String::from_utf8_lossy(&f.run(&["list"]).stdout).into_owned();
    assert!(list_text.contains("stale: diverged"), "got:\n{list_text}");
}

#[test]
fn missing_release_still_allows_pause_and_continuous_missing_cwd_subdir_recovers_cleanly() {
    let f = Fixture::new();
    f.write(
        "sub/daemon.py",
        "import signal, sys, time\nsignal.signal(signal.SIGTERM, lambda *_: sys.exit(0))\nprint('alive', flush=True)\nwhile True:\n    time.sleep(0.1)\n",
    );
    f.commit("v1");

    let mut settings = Settings::default();
    settings.updates.automatic = false;
    fs::create_dir_all(&f.home).unwrap();
    write_json(&f.home.join("config.json"), &settings).unwrap();

    // 1. One-shot job whose release directory is deleted can still be paused and rescheduled.
    f.put_job(json!({
        "id": "gone-rel",
        "name": "Missing release job",
        "purpose": "Pause and schedule edits must still work when release is missing",
        "cwd": f.repo.join("sub"),
        "target": {
            "type": "command",
            "argv": [python3(), "daemon.py"]
        },
        "schedule": {"type": "interval", "seconds": 60}
    }));
    let applied = f.json(&[
        "apply",
        "gone-rel",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "sub",
        "--cwd-subdir",
        "sub",
    ]);
    let rel_id = applied["release_id"].as_str().unwrap();
    vardr::store::remove_readonly_tree(&f.home.join("releases/gone-rel").join(rel_id)).unwrap();

    let paused = f.json(&["pause", "gone-rel"]);
    assert_eq!(paused["enabled"], false);
    let resched = f.json(&["schedule", "gone-rel", "--every", "120"]);
    assert_eq!(resched["schedule"]["seconds"], 120);

    // Also verify `..` traversal in cwd cannot bypass M5 check, and `..` in argv is rejected (Nit 2 & 4).
    let mut dotdot_cwd = f.json(&["show", "gone-rel"]);
    dotdot_cwd.as_object_mut().unwrap().remove("deployment");
    dotdot_cwd["cwd"] = json!(f.home.join("jobs/../releases/gone-rel"));
    assert!(!f.put_job_raw(dotdot_cwd).status.success());

    f.put_job(json!({
        "id": "dotdot-arg",
        "name": "Dotdot arg",
        "purpose": "Reject .. climbing above release root",
        "cwd": f.repo,
        "target": {
            "type": "command",
            "argv": [python3(), "sub/daemon.py", ".."]
        },
        "schedule": {"type": "manual"}
    }));
    let dotdot_out = f.run(&[
        "apply",
        "dotdot-arg",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "sub",
    ]);
    assert!(!dotdot_out.status.success());
    assert!(
        String::from_utf8_lossy(&dotdot_out.stderr).contains("argv[2]"),
        "expected argv[2] rejection for .., got: {}",
        String::from_utf8_lossy(&dotdot_out.stderr)
    );

    // 2. Running continuous job whose `cwd_subdir` is deleted: repair refuses without leaving
    //    a `.staging-*` copy, `pause` succeeds, then `apply` repairs and `resume` starts it.
    f.put_job(json!({
        "id": "cont-fix",
        "name": "Continuous recovery",
        "purpose": "Pause then repair a continuous job with missing cwd_subdir",
        "cwd": f.repo.join("sub"),
        "target": {
            "type": "command",
            "argv": [python3(), "daemon.py"]
        },
        "schedule": {"type": "continuous"}
    }));
    let cont_applied = f.json(&[
        "apply",
        "cont-fix",
        "--repo",
        f.repo.to_str().unwrap(),
        "--ref",
        "main",
        "--path",
        "sub",
        "--cwd-subdir",
        "sub",
    ]);
    let cont_cwd = PathBuf::from(cont_applied["cwd"].as_str().unwrap());

    let _scheduler = SchedulerGuard(
        Command::new(env!("CARGO_BIN_EXE_vardr"))
            .arg("--home")
            .arg(&f.home)
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    let wait_for_alive = || {
        let deadline = Instant::now() + StdDuration::from_secs(12);
        while Instant::now() < deadline {
            let out = f.run(&["logs", "cont-fix"]);
            if out.status.success() && String::from_utf8_lossy(&out.stdout).contains("alive") {
                return;
            }
            thread::sleep(StdDuration::from_millis(150));
        }
        panic!("timed out waiting for continuous job to log alive");
    };
    wait_for_alive();

    // Delete `cwd_subdir` while the continuous process is running.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            cont_cwd.parent().unwrap(),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
    vardr::store::remove_readonly_tree(&cont_cwd).unwrap();

    // Repair refuses while running and leaves NO `.staging-*` leftover directory (Nit 1).
    let refused = f.run(&["apply", "cont-fix"]);
    assert!(!refused.status.success());
    assert!(
        !f.release_entries("cont-fix")
            .iter()
            .any(|name| name.starts_with(".staging-")),
        "refused repair leaked staging dir: {:?}",
        f.release_entries("cont-fix")
    );

    // Pause MUST succeed despite the missing `cwd_subdir`.
    let paused_cont = f.json(&["pause", "cont-fix"]);
    assert_eq!(paused_cont["enabled"], false);

    // Wait for supervisor to stop the continuous process and release `run-cont-fix`.
    let store = Store::open(f.home.canonicalize().unwrap()).unwrap();
    let deadline = Instant::now() + StdDuration::from_secs(10);
    while store.lock("run-cont-fix").is_err() && Instant::now() < deadline {
        thread::sleep(StdDuration::from_millis(150));
    }

    // Repair now succeeds and `cwd_subdir` is restored.
    let repaired = f.json(&["apply", "cont-fix"]);
    assert_eq!(repaired["changed"], true);
    assert!(cont_cwd.is_dir());

    // Resume restarts the continuous job cleanly.
    f.json(&["resume", "cont-fix"]);
    wait_for_alive();
}
