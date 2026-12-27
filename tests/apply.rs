use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    process::Command,
};

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("source tree");
        let home = root.parent().unwrap().join("data");
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(root.join("lib/message"), "first").unwrap();
        fs::write(root.join("private"), "not included").unwrap();
        fs::write(
            root.join("task"),
            "#!/bin/sh\ncat \"$(dirname \"$0\")/lib/message\"; echo \" $1 $MARK\"",
        )
        .unwrap();
        fs::set_permissions(root.join("task"), fs::Permissions::from_mode(0o755)).unwrap();
        let fixture = Self {
            _temp: temp,
            root,
            home,
        };
        let job = json!({
            "id":"sample","name":"Example","purpose":"Exercise applied scripts",
            "cwd":fixture.root,"target":{"type":"command","argv":["./task","argument"],"env":{"MARK":"kept"}},
            "schedule":{"type":"interval","seconds":10},"catch_up":true
        });
        fixture.put(&job);
        fixture
    }

    fn put(&self, job: &Value) {
        let path = self.root.join("job.json");
        fs::write(&path, job.to_string()).unwrap();
        self.ok(&["put", path.to_str().unwrap()]);
    }

    fn invoke(&self, args: &[&str], success: bool) -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_vardr"))
            .arg("--home")
            .arg(&self.home)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), success, "{args:?} {out:?}");
        let bytes = if success { out.stdout } else { out.stderr };
        if bytes.is_empty() {
            return Value::Null;
        }
        serde_json::from_slice(&bytes).unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        self.invoke(args, true)
    }

    fn job(&self) -> Value {
        self.ok(&["show", "sample"])
    }
}

const FIRST: &[&str] = &[
    "apply",
    "sample",
    "--script",
    "task",
    "--include",
    "lib/message",
];

#[test]
fn explicit_apply_is_atomic_repeatable_and_reversible() {
    let f = Fixture::new();
    let before = f.job();
    let preview = f.ok(&[FIRST, &["--dry-run"]].concat());
    assert_eq!(before, f.job());
    assert!(!f.home.join("deployments").exists());
    let first = preview["digest"].as_str().unwrap();
    let published = f.ok(&[FIRST, &["--expect", first]].concat());
    assert_eq!(published["revision"], 2);
    let active = f.job();
    let script = PathBuf::from(active["target"]["argv"][0].as_str().unwrap());
    assert!(!script.parent().unwrap().join("private").exists());
    assert_eq!(active["cwd"], before["cwd"]);
    assert_eq!(active["schedule"], before["schedule"]);
    assert_eq!(f.ok(&["apply", "sample"])["changed"], false);
    assert_eq!(active, f.job());

    fs::write(f.root.join("lib/message"), "second").unwrap();
    f.invoke(&["apply", "sample", "--expect", first], false);
    assert_eq!(active, f.job());
    f.ok(&["run", "sample"]);
    assert!(
        f.ok(&["logs", "sample"])
            .to_string()
            .contains("first argument kept")
    );
    let next = f.ok(&["apply", "sample"]);
    assert_eq!(next["previous"], first);
    assert_ne!(next["digest"], first);
    assert_eq!(
        fs::read_to_string(script.parent().unwrap().join("lib/message")).unwrap(),
        "first"
    );
    fs::rename(f.root.join("task"), f.root.join("draft")).unwrap();
    f.invoke(&["apply", "sample"], false);
    f.ok(&["run", "sample"]);
    assert!(
        f.ok(&["logs", "sample"])
            .to_string()
            .contains("second argument kept")
    );
    f.ok(&["apply", "sample", "--restore", first]);
    assert_eq!(active["target"], f.job()["target"]);
    f.ok(&["run", "sample"]);
    assert!(
        f.ok(&["logs", "sample"])
            .to_string()
            .contains("first argument kept")
    );
}

#[test]
fn scheduled_interpreter_uses_snapshot_after_sources_change() {
    let f = Fixture::new();
    let mut job = f.job();
    job["cwd"] = json!("/");
    job["target"]["argv"] = json!(["/bin/sh", f.root.join("task"), "argument"]);
    f.put(&job);
    // Make the first occurrence due without waiting for a real interval.
    let mut due = f.job();
    due["updated_at"] = json!(chrono::Utc::now() - chrono::Duration::seconds(15));
    fs::write(f.home.join("jobs/sample.json"), due.to_string()).unwrap();
    f.ok(&[FIRST, &["--root", f.root.to_str().unwrap()]].concat());
    fs::write(f.root.join("task"), "exit 9").unwrap();
    fs::write(f.root.join("lib/message"), "draft").unwrap();
    fs::write(
        f.home.join("config.json"),
        r#"{"updates":{"automatic":false}}"#,
    )
    .unwrap();
    assert_eq!(f.job()["updated_at"], due["updated_at"]);
    f.ok(&["serve", "--once"]);
    assert_eq!(f.ok(&["history", "sample"])[0]["status"], "succeeded");
    assert!(
        f.ok(&["logs", "sample"])
            .to_string()
            .contains("first argument kept")
    );
}

#[test]
fn unsafe_missing_or_ambiguous_inputs_do_not_change_the_job() {
    let f = Fixture::new();
    let before = f.job();
    symlink(f.root.join("private"), f.root.join("link")).unwrap();
    symlink(f.root.join("lib"), f.root.join("redirect")).unwrap();
    for file in [
        "missing",
        "lib",
        "../outside",
        "/etc/passwd",
        "link",
        "redirect/message",
        "task",
    ] {
        f.invoke(
            &["apply", "sample", "--script", "task", "--include", file],
            false,
        );
    }
    f.invoke(&["apply", "sample", "--script", "private"], false);
    assert_eq!(f.job(), before);
    let mut job = before;
    job["target"]["argv"] = json!(["./task", "task"]);
    f.put(&job);
    f.invoke(FIRST, false);
    assert!(!f.home.join("deployments").exists());
}

#[test]
fn an_apply_cannot_overwrite_a_concurrent_pause() {
    let f = Fixture::new();
    let store = vardr::store::Store::open(f.home.clone()).unwrap();
    let before = store.job("sample").unwrap();
    let paused = f.ok(&["pause", "sample"]);
    assert!(
        store
            .switch_script("sample", before.revision, 0, &f.root.join("different"))
            .is_err()
    );
    assert_eq!(f.job(), paused);
}

#[test]
fn symlinked_working_directory_and_path_lookup_are_distinct() {
    let f = Fixture::new();
    let alias = f.root.with_file_name("link");
    symlink(&f.root, &alias).unwrap();
    let mut job = f.job();
    job["cwd"] = json!(alias);
    job["target"]["argv"] = json!(["task"]);
    f.put(&job);
    f.invoke(FIRST, false);
    for args in [
        json!(["./task"]),
        json!([alias.join("task")]),
        json!(["/bin/sh", "task"]),
    ] {
        let mut job = f.job();
        job["target"]["argv"] = args;
        f.put(&job);
        assert!(
            f.ok(&[FIRST, &["--dry-run"]].concat())["changed"]
                .as_bool()
                .unwrap()
        );
    }
    f.ok(FIRST);
    f.ok(&["run", "sample"]);
    assert!(
        f.ok(&["logs", "sample"])["text"]
            .as_str()
            .unwrap()
            .contains("first")
    );
}

#[test]
fn rollback_checks_integrity_and_script_identity() {
    let f = Fixture::new();
    let initial = f.ok(FIRST);
    let first = initial["digest"].as_str().unwrap();
    let entry = PathBuf::from(f.job()["target"]["argv"][0].as_str().unwrap());
    let preview = f.ok(&["apply", "sample", "--script", "task", "--dry-run"]);
    assert_eq!(preview["source"]["include"], json!([]));
    assert_eq!(f.job()["revision"], 2);
    f.ok(&["apply", "sample", "--script", "task"]);
    let active = f.job();
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&entry, "changed").unwrap();
    f.invoke(&["apply", "sample", "--restore", first], false);
    assert_eq!(active, f.job());

    let mut different = active;
    different["target"]["argv"] = json!(["/bin/sh", "private"]);
    f.put(&different);
    f.ok(&["apply", "sample", "--script", "private"]);
    let error = f.invoke(
        &[
            "apply",
            "sample",
            "--restore",
            preview["digest"].as_str().unwrap(),
        ],
        false,
    );
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .contains("different script")
    );
}
