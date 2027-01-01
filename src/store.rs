use crate::model::*;
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

/// Release flock explicitly: a concurrent fork can inherit the open file description,
/// so closing this process's descriptor alone need not release the lock on Linux.
pub struct Lock(File);
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// Where a command's data lives.
pub enum Home {
    Ready(PathBuf),
    /// Pre-0.5.0 data, or an unfinished move, that `vardr migrate` must complete first.
    NeedsMigration {
        from: PathBuf,
        to: PathBuf,
    },
}

/// Present from just before a migration moves data until its scheduler is replaced.
pub const MIGRATION_RECORD: &str = "migration.json";

fn project_data(qualifier: &str, organization: &str) -> Result<PathBuf> {
    Ok(
        directories::ProjectDirs::from(qualifier, organization, "vardr")
            .context("home directory required")?
            .data_local_dir()
            .to_owned(),
    )
}

/// Compares locations that may not exist yet.
fn same_location(a: &Path, b: &Path) -> bool {
    let resolve = |path: &Path| {
        path.canonicalize()
            .ok()
            .or_else(|| Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?)))
            .unwrap_or_else(|| path.to_owned())
    };
    resolve(a) == resolve(b)
}

/// Resolve `--home`/`VARDR_HOME`, or the default. Never start an empty installation
/// beside unmigrated data: that would hide existing jobs and could install a second
/// scheduler.
pub fn resolve_home(explicit: Option<PathBuf>) -> Result<Home> {
    let home = project_data("com", "firefungames")?;
    // The pre-0.5.0 macOS default. Other platforms derive one path from either identity.
    let legacy = Some(project_data("dev", "vardr")?).filter(|legacy| *legacy != home);
    let root = match explicit {
        Some(root) => {
            if let Some(legacy) = &legacy {
                ensure!(
                    !same_location(&root, legacy),
                    "{} is Vardr's data directory from before 0.5.0; `vardr migrate` without --home or VARDR_HOME moves it to {}",
                    root.display(),
                    home.display()
                );
            }
            root
        }
        // After migration a regular file marks the legacy path; see `migration`.
        None => match legacy {
            Some(legacy) if fs::symlink_metadata(&legacy).is_ok_and(|m| !m.is_file()) => {
                // A migration interrupted before its swap leaves its note at `home`.
                let interrupted = legacy.join(MIGRATION_RECORD).exists()
                    && fs::symlink_metadata(&home).is_ok_and(|m| m.is_file());
                ensure!(
                    interrupted || fs::symlink_metadata(&home).is_err(),
                    "Vardr data exists at both {} and {}; keep only one before continuing",
                    legacy.display(),
                    home.display()
                );
                return Ok(Home::NeedsMigration {
                    from: legacy,
                    to: home,
                });
            }
            _ => home,
        },
    };
    Ok(if root.join(MIGRATION_RECORD).exists() {
        Home::NeedsMigration {
            from: root.clone(),
            to: root,
        }
    } else {
        Home::Ready(root)
    })
}

enum Baseline {
    Reset,
    Keep,
}

#[derive(Clone)]
pub struct Store {
    pub root: PathBuf,
}
impl Store {
    pub fn open(root: PathBuf) -> Result<Self> {
        ensure!(root.is_absolute(), "data directory must be absolute");
        reject_symlinks(&root)?;
        for sub in ["jobs", "runs", "locks", "state"] {
            reject_symlinks(&root.join(sub))?;
            fs::create_dir_all(root.join(sub))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self { root })
    }
    pub fn settings(&self) -> Result<Settings> {
        let p = self.root.join("config.json");
        let s: Settings = if p.exists() {
            read_json(&p).with_context(|| format!("invalid settings in {}", p.display()))?
        } else {
            Settings::default()
        };
        s.validate()
            .with_context(|| format!("invalid settings in {}", p.display()))?;
        Ok(s)
    }
    pub fn jobs(&self) -> Result<JobInventory> {
        let mut inventory = JobInventory::default();
        for entry in fs::read_dir(self.root.join("jobs"))? {
            let p = entry?.path();
            if p.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let result = (|| -> Result<Job> {
                let job: Job = read_json(&p)?;
                job.validate()?;
                ensure!(
                    p.file_stem().unwrap() == job.id.as_str(),
                    "job ID does not match filename"
                );
                Ok(job)
            })();
            match result {
                Ok(job) => inventory.jobs.push(job),
                Err(e) => {
                    inventory.errors.insert(
                        p.file_name().unwrap().to_string_lossy().into_owned(),
                        format!("{e:#}"),
                    );
                }
            }
        }
        inventory.jobs.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(inventory)
    }
    fn job_path(&self, id: &str) -> Result<PathBuf> {
        validate_id(id)?;
        Ok(self.root.join("jobs").join(format!("{id}.json")))
    }
    pub fn job(&self, id: &str) -> Result<Job> {
        let path = self.job_path(id)?;
        // `try_exists` leaves an unreadable file as an error. Treating it as missing
        // would hide a permissions problem behind "no job named".
        match path.try_exists() {
            Ok(true) => {
                let job: Job = read_json(&path)?;
                ensure!(job.id == id, "job ID does not match filename");
                Ok(job)
            }
            Ok(false) => bail!("{}", missing_job(id)),
            Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
        }
    }
    /// Callers that write per-job files check this under the registry lock or the
    /// job's state lock. `remove` holds both while deleting, so a removed job's files
    /// are never recreated.
    pub fn has_job(&self, id: &str) -> Result<bool> {
        Ok(self.job_path(id)?.try_exists()?)
    }
    /// The last revision of a removed job. A job recreated with its ID continues
    /// from there, so a stale edit or pending dispatch of the removed job, which
    /// carries its revision, never matches the replacement.
    fn removed_revision(&self, id: &str) -> Result<u64> {
        let path = self.root.join("removed").join(format!("{id}.json"));
        // An unreadable record must fail rather than count as absent.
        Ok(if path.try_exists()? {
            read_json::<Removed>(&path)?.revision
        } else {
            0
        })
    }
    /// Delete a job with its schedule state and run history; refused while it runs.
    /// With `revision`, also refused unless the definition is still that revision, so
    /// a dashboard never deletes a job changed since it was displayed. Also finishes an interrupted removal whose definition is already gone. Two
    /// things stay: the last revision, in `removed/`, and the lock files, since a
    /// waiter may still hold one open and unlinking it would let a recreated job with
    /// the same ID take a second, independent lock.
    pub fn remove(&self, id: &str, revision: Option<u64>) -> Result<()> {
        let path = self.job_path(id)?;
        let _registry = self.transaction("registry")?;
        let _run = self
            .lock(&format!("run-{id}"))
            .with_context(|| format!("{id} is running; remove it after the run finishes"))?;
        let _state = self.transaction(&format!("state-{id}"))?;
        let state = self.root.join("state").join(format!("{id}.json"));
        let runs = self.root.join("runs").join(id);
        let releases = self.root.join("releases").join(id);
        ensure!(
            path.try_exists()?
                || state.try_exists()?
                || runs.try_exists()?
                || releases.try_exists()?,
            "{}",
            missing_job(id)
        );
        let exists = path.try_exists()?;
        // An expected revision only matches a definition; it cannot finish an
        // interrupted removal.
        ensure!(exists || revision.is_none(), "{}", missing_job(id));
        if exists {
            // Only the revision is needed, so a definition that no longer validates
            // can still be removed.
            let current = read_json::<Removed>(&path)
                .with_context(|| {
                    format!(
                        "cannot read the revision of {id}; fix or delete {} by hand",
                        path.display()
                    )
                })?
                .revision;
            ensure!(
                revision.is_none_or(|expected| expected == current),
                "job changed since it was read; refresh before deleting it"
            );
            let revision = current.max(self.removed_revision(id)?);
            // The record must survive a crash that the deletions below survive,
            // including the entry of a newly created `removed/` in the data root.
            let removed = self.root.join("removed");
            reject_symlinks(&removed)?;
            fs::create_dir_all(&removed)?;
            sync_parent(&removed)?;
            write_json(&removed.join(format!("{id}.json")), &Removed { revision })?;
        }
        // A scheduler killed without cleanup can leave a continuous job's process
        // running, recorded only in this state; stop it rather than forget it.
        let saved = self
            .state(id)
            .with_context(|| {
                format!(
                    "cannot read the state of {id}; fix or delete {} by hand",
                    state.display()
                )
            })?
            .supervised;
        if let Some(saved) = saved {
            crate::process::stop_orphan(&saved, crate::process::STOP_GRACE)?;
        }
        // The definition goes first: without it nothing schedules the job, whereas
        // a job without its state could replay occurrences it already ran.
        for file in [&path, &state] {
            reject_symlinks(file)?;
            match fs::remove_file(file) {
                Ok(()) => sync_parent(file)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        reject_symlinks(&runs)?;
        if runs.try_exists()? {
            fs::remove_dir_all(&runs)?;
            sync_parent(&runs)?;
        }
        remove_readonly_tree(&releases)?;
        Ok(())
    }
    pub fn save(&self, job: Job) -> Result<Job> {
        job.validate()?;
        let _lock = self.transaction("registry")?;
        self.save_locked(job, Baseline::Reset)
    }
    /// Apply a field edit (pause, resume, reschedule, investigate) to the current
    /// definition while holding the registry lock. Concurrent edits serialize
    /// instead of failing as revision conflicts, and an edit that changes nothing
    /// keeps the revision and the scheduling baseline (`updated_at`).
    ///
    /// `edit` must not call back into the store. The registry lock is not reentrant.
    pub fn update(&self, id: &str, edit: impl FnOnce(&mut Job) -> Result<()>) -> Result<Job> {
        let _lock = self.transaction("registry")?;
        let current = self.job(id)?;
        let mut job = current.clone();
        edit(&mut job)?;
        ensure!(
            job.id == current.id,
            "field edits cannot change the automation ID"
        );
        if serde_json::to_value(&job)? == serde_json::to_value(&current)? {
            return Ok(current);
        }
        job.validate()?;
        self.save_locked(job, Baseline::Reset)
    }
    /// Deploying or rolling back code must not postpone the next occurrence or
    /// discard overdue work. Keep this separate from general edits so a changed
    /// schedule cannot inherit the old schedule's cursor.
    pub fn switch_deployment(
        &self,
        id: &str,
        revision: u64,
        cwd: PathBuf,
        deployment: Deployment,
    ) -> Result<Job> {
        let _lock = self.transaction("registry")?;
        let mut job = self.job(id)?;
        job.validate()?;
        ensure!(
            job.id == id && job.revision == revision,
            "job changed during apply"
        );
        ensure!(
            matches!(job.target, Target::Command { .. }),
            "deployments require a command job"
        );
        ensure!(cwd.is_absolute(), "expected an absolute release directory");
        deployment.validate()?;
        if job.cwd == cwd && job.deployment.as_ref() == Some(&deployment) {
            return Ok(job);
        }
        job.cwd = cwd;
        job.deployment = Some(deployment);
        self.save_locked(job, Baseline::Keep)
    }
    fn save_locked(&self, mut job: Job, baseline: Baseline) -> Result<Job> {
        let path = self.root.join("jobs").join(format!("{}.json", job.id));
        let previous: Option<Job> = if path.try_exists()? {
            Some(read_json(&path)?)
        } else {
            None
        };
        let releases_root = self.root.join("releases");
        let cleaned_cwd = clean_lexical(&job.cwd);
        if let Some(dep) = &job.deployment {
            let mut expected = releases_root.join(&job.id).join(&dep.active).join("files");
            if let Some(subdir) = &dep.cwd_subdir {
                expected = expected.join(subdir);
            }
            ensure!(
                job.cwd == expected,
                "job cwd ({}) does not match active deployment release ({}); clear `deployment` and restore `cwd` to switch back to direct mode",
                job.cwd.display(),
                expected.display()
            );
            let deployment_unchanged = previous
                .as_ref()
                .is_some_and(|p| p.cwd == job.cwd && p.deployment == job.deployment);
            ensure!(
                deployment_unchanged || expected.is_dir(),
                "active deployment release directory ({}) does not exist; re-apply or return to direct mode",
                expected.display()
            );
        } else if cleaned_cwd.starts_with(&releases_root) {
            let hint = previous
                .as_ref()
                .and_then(|p| p.deployment.as_ref())
                .and_then(|d| d.original_cwd.as_ref())
                .map(|orig| format!(" (e.g. {})", orig.display()))
                .unwrap_or_default();
            bail!(
                "job cwd ({}) is inside Vardr's managed releases directory; restore `cwd`{hint} when clearing `deployment` to return to direct mode",
                job.cwd.display()
            );
        }
        ensure!(
            job.revision == previous.as_ref().map_or(0, |x| x.revision),
            "job changed since it was read; fetch it again before saving"
        );
        job.revision = match &previous {
            Some(previous) => previous.revision,
            None => self.removed_revision(&job.id)?,
        } + 1;
        if matches!(baseline, Baseline::Reset) {
            job.updated_at = Some(Utc::now());
        }
        // The scheduler uses updated_at as a floor after a definition change. This avoids
        // a second state-file write, and prevents stale cursors from replaying old work.
        write_json(&path, &job)?;
        Ok(job)
    }
    pub fn state(&self, id: &str) -> Result<RuntimeState> {
        validate_id(id)?;
        let p = self.root.join("state").join(format!("{id}.json"));
        // An unreadable cursor must not pass for a job that never ran.
        if p.try_exists()
            .with_context(|| format!("cannot read {}", p.display()))?
        {
            read_json(&p)
        } else {
            Ok(RuntimeState::default())
        }
    }
    /// Advisory liveness does not need to survive a power cut. Keep this
    /// non-durable path restricted to service.json; all other records stay durable.
    pub(crate) fn report_service(&self, state: &ServiceState) -> Result<()> {
        write_json_atomically(&self.root.join("service.json"), state, false)
    }
    pub fn save_state(&self, id: &str, state: &RuntimeState) -> Result<()> {
        validate_id(id)?;
        write_json(&self.root.join("state").join(format!("{id}.json")), state)
    }
    pub fn run_dir(&self, job: &str, run: &str) -> Result<PathBuf> {
        validate_id(job)?;
        validate_id(run)?;
        Ok(self.root.join("runs").join(job).join(run))
    }
    pub fn record(&self, run: &Run) -> Result<()> {
        let dir = self.run_dir(&run.job_id, &run.id)?;
        fs::create_dir_all(&dir)?;
        write_json(&dir.join("run.json"), run)
    }
    pub fn runs(&self, id: &str) -> Result<Vec<Run>> {
        validate_id(id)?;
        let path = self.root.join("runs").join(id);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let mut runs = Vec::new();
        for entry in fs::read_dir(path)? {
            let path = entry?.path().join("run.json");
            if path.exists() {
                runs.push(read_json::<Run>(&path)?);
            }
        }
        runs.sort_by_key(|a| std::cmp::Reverse(a.started_at));
        Ok(runs)
    }
    pub fn prune(&self, id: &str, keep: usize) -> Result<()> {
        for run in self
            .runs(id)?
            .into_iter()
            .filter(|r| {
                r.finished_at.is_some()
                    && !r
                        .investigation
                        .as_ref()
                        .is_some_and(|i| i.status == "running")
            })
            .skip(keep)
        {
            let dir = self.run_dir(id, &run.id)?;
            reject_symlinks(&dir)?;
            fs::remove_dir_all(dir)?;
        }
        Ok(())
    }
    fn lock_file(&self, name: &str) -> Result<File> {
        #[cfg(test)]
        metrics::update(|m| m.locks += 1);
        validate_id(name)?;
        let p = self.root.join("locks").join(format!("{name}.lock"));
        reject_symlinks(&p)?;
        Ok(OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(p)?)
    }
    pub fn lock(&self, name: &str) -> Result<Lock> {
        let file = self.lock_file(name)?;
        fs2::FileExt::try_lock_exclusive(&file)
            .with_context(|| format!("{name} is already running or being changed"))?;
        Ok(Lock(file))
    }
    pub fn transaction(&self, name: &str) -> Result<Lock> {
        let file = self.lock_file(name)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match fs2::FileExt::try_lock_exclusive(&file) {
                Ok(()) => return Ok(Lock(file)),
                Err(e)
                    if e.raw_os_error() == fs2::lock_contended_error().raw_os_error()
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                Err(e) => {
                    let contended = e.raw_os_error() == fs2::lock_contended_error().raw_os_error();
                    let message = if contended {
                        format!("timed out acquiring {name}")
                    } else {
                        format!("could not acquire {name}")
                    };
                    return Err(e).context(message);
                }
            }
        }
    }
    pub fn is_locked(&self, name: &str) -> Result<bool> {
        let file = self.lock_file(name)?;
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => {
                fs2::FileExt::unlock(&file)?;
                Ok(false)
            }
            Err(e) if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() => Ok(true),
            Err(e) => Err(e.into()),
        }
    }
}

/// What `Store::remove` keeps of a job: enough to never reuse its revisions.
#[derive(serde::Deserialize, Serialize)]
struct Removed {
    revision: u64,
}

fn sync_parent(path: &Path) -> Result<()> {
    File::open(path.parent().context("missing parent directory")?)?.sync_all()?;
    #[cfg(test)]
    metrics::update(|m| m.syncs += 1);
    Ok(())
}

fn missing_job(id: &str) -> String {
    format!("no job named {id}; `vardr list` shows the saved ones")
}

pub(crate) fn lock_contention(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.raw_os_error() == fs2::lock_contended_error().raw_os_error())
    })
}

pub fn reject_symlinks(path: &Path) -> Result<()> {
    // Canonicalize the caller's data root before using it; still refuse redirections
    // introduced under that root, including a symlink in a missing leaf's ancestors.
    for p in path.ancestors() {
        if let Ok(metadata) = fs::symlink_metadata(p) {
            ensure!(
                !metadata.file_type().is_symlink(),
                "refusing symlink: {}",
                p.display()
            );
        }
    }
    Ok(())
}
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    #[cfg(test)]
    metrics::update(|m| *m.reads.entry(path.to_owned()).or_default() += 1);
    reject_symlinks(path)?;
    let mut data = Vec::new();
    File::open(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut data)
        .with_context(|| format!("cannot read {}", path.display()))?;
    ensure!(data.len() <= 4 * 1024 * 1024, "JSON file too large");
    serde_json::from_slice(&data).with_context(|| format!("invalid JSON in {}", path.display()))
}
pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    write_json_atomically(path, value, true)
}

pub(crate) fn clean_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Remove a directory tree that may contain read-only (`0500`/`0400`) release files,
/// refusing to traverse symlinks.
pub fn remove_readonly_tree(path: &Path) -> Result<()> {
    reject_symlinks(path)?;
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        !meta.file_type().is_symlink(),
        "refusing to follow symlink {}",
        path.display()
    );
    if meta.is_dir() {
        remove_dir_recursive(path)?;
    } else {
        fs::remove_file(path)?;
    }
    sync_parent(path)?;
    Ok(())
}

fn remove_dir_recursive(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    for entry in fs::read_dir(dir)? {
        let child = entry?.path();
        let meta = fs::symlink_metadata(&child)?;
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing to follow symlink {}",
            child.display()
        );
        if meta.is_dir() {
            remove_dir_recursive(&child)?;
        } else {
            fs::remove_file(&child)?;
        }
    }
    fs::remove_dir(dir)?;
    Ok(())
}
fn write_json_atomically(path: &Path, value: &impl Serialize, durable: bool) -> Result<()> {
    reject_symlinks(path)?;
    let parent = path.parent().context("missing parent directory")?;
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut tmp, value)?;
    tmp.write_all(b"\n")?;
    if durable {
        tmp.as_file().sync_all()?;
        #[cfg(test)]
        metrics::update(|m| m.syncs += 1);
    }
    #[cfg(test)]
    metrics::update(|m| m.writes += 1);
    tmp.persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("cannot write {}", path.display()))?;
    if durable {
        sync_parent(path)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod metrics {
    use std::{cell::RefCell, collections::BTreeMap, path::PathBuf};
    #[derive(Debug, Default)]
    pub struct Counts {
        pub reads: BTreeMap<PathBuf, usize>,
        pub locks: usize,
        pub writes: usize,
        pub syncs: usize,
    }
    thread_local! { static COUNTS: RefCell<Counts> = RefCell::default(); }
    pub fn update(f: impl FnOnce(&mut Counts)) {
        COUNTS.with(|m| f(&mut m.borrow_mut()));
    }
    pub fn take() -> Counts {
        COUNTS.with(|m| std::mem::take(&mut *m.borrow_mut()))
    }
}

#[cfg(test)]
mod durability_tests {
    use super::*;

    #[test]
    fn only_service_reports_skip_file_and_directory_syncs() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path().canonicalize().unwrap().join("data")).unwrap();
        metrics::take();
        store.report_service(&ServiceState::default()).unwrap();
        let counts = metrics::take();
        assert_eq!(counts.writes, 1);
        assert_eq!(counts.syncs, 0);
        read_json::<ServiceState>(&store.root.join("service.json")).unwrap();
        metrics::take();
        store.save_state("job", &RuntimeState::default()).unwrap();
        assert_eq!(metrics::take().syncs, 2);
        let run: Run = serde_json::from_value(serde_json::json!({
            "id":"run", "job_id":"job", "job_revision":1,
            "started_at":Utc::now(), "finished_at":null, "status":"running"
        }))
        .unwrap();
        store.record(&run).unwrap();
        assert_eq!(metrics::take().syncs, 2);
        let job: Job = serde_json::from_value(serde_json::json!({
            "id":"job", "name":"Durable job", "purpose":"Check job durability",
            "cwd":store.root, "target":{"type":"command","argv":["/bin/true"]},
            "schedule":{"type":"manual"}
        }))
        .unwrap();
        store.save(job).unwrap();
        assert_eq!(metrics::take().syncs, 2);
    }
}
