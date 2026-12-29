//! Explicit, optional, committed Git-subtree deployments for command jobs.
//!
//! `vardr apply` reads committed files straight from Git's object database
//! (`git ls-tree -r -z` + `git cat-file --batch`, bypassing `.gitattributes` filters
//! and dirty working trees), stages an immutable read-only release under
//! `<VARDR_HOME>/releases/<job-id>/<release-id>/files/`, switches the job's `cwd`
//! via a revision-checked save that preserves scheduling baselines, and retains the
//! active release plus one previous release for offline `vardr rollback`.
use crate::{
    model::{
        Deployment, DeploymentStatus, Job, Target, validate_git_ref, validate_hex,
        validate_rel_path, validate_release_id,
    },
    process,
    store::{Store, read_json, reject_symlinks, remove_readonly_tree, write_json},
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_BATCH_BYTES: u64 = 80 * 1024 * 1024;
const MAX_CONTENT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FILES: usize = 4096;
const GIT_EXTRACT_TIMEOUT: Duration = Duration::from_secs(30);
const GIT_QUERY_TIMEOUT: Duration = Duration::from_secs(10);
const GIT_STATUS_DEADLINE: Duration = Duration::from_secs(4);

#[derive(clap::Args, Debug, Clone)]
pub struct ApplyOptions {
    /// Automation ID to deploy. Required unless `--project` is given.
    #[arg(required_unless_present = "project", conflicts_with = "project")]
    pub id: Option<String>,
    /// Re-apply every already-deployed command job in this project.
    #[arg(
        long,
        conflicts_with_all = [
            "id",
            "repo",
            "ref",
            "paths",
            "cwd_subdir",
            "clear_cwd_subdir",
            "expect",
        ]
    )]
    pub project: Option<String>,
    /// Source Git repository root. Required on first apply; remembered afterwards.
    #[arg(long)]
    pub repo: Option<PathBuf>,
    /// Committed Git ref to snapshot (e.g. `main`). Required on first apply; remembered afterwards.
    #[arg(long = "ref")]
    pub r#ref: Option<String>,
    /// Relative file or directory path inside `--repo` to snapshot. Repeat for multiple subtrees.
    #[arg(long = "path")]
    pub paths: Vec<String>,
    /// Optional relative subdirectory inside the extracted release used as the job's working directory.
    #[arg(long, conflicts_with = "clear_cwd_subdir")]
    pub cwd_subdir: Option<PathBuf>,
    /// Reset a previously configured `--cwd-subdir` back to the release root.
    #[arg(long)]
    pub clear_cwd_subdir: bool,
    /// Preview commit, files, size, and digest without publishing or updating the job.
    #[arg(long)]
    pub dry_run: bool,
    /// Refuse to apply unless the snapshot digest matches this SHA-256 hex digest.
    #[arg(long)]
    pub expect: Option<String>,
}

#[derive(clap::Args, Debug, Clone)]
pub struct RollbackOptions {
    /// Automation ID to roll back to its previous retained release.
    pub id: String,
    /// Preview the rollback target without modifying the job.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    pub repo: PathBuf,
    pub r#ref: String,
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd_subdir: Option<PathBuf>,
    pub commit: String,
    pub paths_commit: String,
    pub digest: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ApplyReport {
    pub id: String,
    pub revision: u64,
    pub dry_run: bool,
    pub changed: bool,
    pub release_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_cwd: Option<PathBuf>,
    pub repo: PathBuf,
    pub r#ref: String,
    pub paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd_subdir: Option<PathBuf>,
    pub commit: String,
    pub paths_commit: String,
    pub digest: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub files: Vec<String>,
    pub cwd: PathBuf,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pruned: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub prune_deferred: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prune_warning: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProjectJobOutcome {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<ApplyReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProjectApplyReport {
    pub project: String,
    pub dry_run: bool,
    pub results: Vec<ProjectJobOutcome>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub inventory_errors: BTreeMap<String, String>,
}

impl ProjectApplyReport {
    pub fn has_failures(&self) -> bool {
        !self.inventory_errors.is_empty() || self.results.iter().any(|r| r.error.is_some())
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum ApplyOutput {
    Single(Box<ApplyReport>),
    Project(ProjectApplyReport),
}

impl ApplyOutput {
    pub fn has_failures(&self) -> bool {
        match self {
            Self::Single(_) => false,
            Self::Project(report) => report.has_failures(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct RollbackReport {
    pub id: String,
    pub revision: u64,
    pub dry_run: bool,
    pub active: String,
    pub previous: String,
    pub commit: String,
    pub paths_commit: String,
    pub digest: String,
    pub cwd: PathBuf,
}

#[derive(Clone, Debug)]
struct Spec {
    repo: PathBuf,
    repo_raw: PathBuf,
    r#ref: String,
    paths: Vec<String>,
    cwd_subdir: Option<PathBuf>,
}

struct TreeEntry {
    oid: String,
    mode: u32,
}

struct ArchivedFile {
    bytes: Vec<u8>,
    mode: u32,
}

struct ArchivedTree {
    files: BTreeMap<PathBuf, ArchivedFile>,
    total_bytes: u64,
}

/// Apply a single job or every already-deployed job in `--project`.
pub fn apply(store: &Store, options: ApplyOptions) -> Result<ApplyOutput> {
    if let Some(project) = &options.project {
        let inventory = store.jobs()?;
        let targets: Vec<_> = inventory
            .jobs
            .into_iter()
            .filter(|job| job.project == *project && job.deployment.is_some())
            .collect();
        ensure!(
            !targets.is_empty() || !inventory.errors.is_empty(),
            "no deployed jobs found in project {project:?}; apply each job once with --repo, --ref, and --path first"
        );
        let mut results = Vec::with_capacity(targets.len());
        for job in targets {
            let single = ApplyOptions {
                id: Some(job.id.clone()),
                project: None,
                repo: None,
                r#ref: None,
                paths: Vec::new(),
                cwd_subdir: None,
                clear_cwd_subdir: false,
                dry_run: options.dry_run,
                expect: None,
            };
            match apply_one(store, single) {
                Ok(report) => results.push(ProjectJobOutcome {
                    id: job.id,
                    report: Some(report),
                    error: None,
                }),
                Err(error) => results.push(ProjectJobOutcome {
                    id: job.id,
                    report: None,
                    error: Some(format!("{error:#}")),
                }),
            }
        }
        return Ok(ApplyOutput::Project(ProjectApplyReport {
            project: project.clone(),
            dry_run: options.dry_run,
            results,
            inventory_errors: inventory.errors,
        }));
    }
    Ok(ApplyOutput::Single(Box::new(apply_one(store, options)?)))
}

fn apply_one(store: &Store, options: ApplyOptions) -> Result<ApplyReport> {
    let id = options.id.as_deref().context("job ID is required")?;
    // Serialize concurrent apply/rollback/prune for this job (lock order: apply -> registry -> run).
    let _apply_lock = if options.dry_run {
        None
    } else {
        Some(store.transaction(&format!("apply-{id}"))?)
    };

    let job = store.job(id)?;
    job.validate()?;
    ensure!(job.id == id, "job ID mismatch");
    let Target::Command { argv, env } = &job.target else {
        bail!("apply requires a command job");
    };

    let existing = job.deployment.as_ref();
    let repo_raw = match (&options.repo, existing) {
        (Some(repo), _) => repo.clone(),
        (None, Some(dep)) => dep.repo.clone(),
        (None, None) => bail!("first apply requires --repo <git-repo-root>"),
    };
    let repo = verify_repo_root(&repo_raw)?;

    let git_ref = match (&options.r#ref, existing) {
        (Some(r), _) => r.clone(),
        (None, Some(dep)) => dep.r#ref.clone(),
        (None, None) => bail!("first apply requires --ref <git-ref> (e.g. --ref main)"),
    };
    validate_git_ref(&git_ref)?;

    let paths = if !options.paths.is_empty() {
        normalize_paths(&options.paths)?
    } else if let Some(dep) = existing {
        normalize_paths(&dep.paths)?
    } else {
        bail!("first apply requires at least one --path <relative-file-or-dir>");
    };

    let cwd_subdir = if options.clear_cwd_subdir {
        None
    } else if let Some(subdir) = &options.cwd_subdir {
        Some(normalize_subdir(subdir)?)
    } else {
        existing.and_then(|dep| dep.cwd_subdir.clone())
    };

    let spec = Spec {
        repo,
        repo_raw,
        r#ref: git_ref,
        paths,
        cwd_subdir,
    };

    let commit = resolve_commit(&spec.repo, &spec.r#ref, GIT_QUERY_TIMEOUT)?;
    let paths_commit = resolve_paths_commit(&spec.repo, &commit, &spec.paths, GIT_QUERY_TIMEOUT)?;
    let tree = extract_committed_tree(&spec.repo, &commit, &spec.paths)?;
    verify_cwd_subdir(&tree, spec.cwd_subdir.as_deref())?;

    let releases_base = store.root.join("releases").join(&job.id);
    reject_live_repo_references(&spec, &job.cwd, &releases_base, argv, env)?;
    if existing.is_none() {
        verify_relative_argv_present(&job.cwd, &releases_base, &spec, &tree, argv)?;
    }

    let digest = compute_digest(&spec.paths, spec.cwd_subdir.as_deref(), &tree)?;
    if let Some(expected) = &options.expect {
        ensure!(
            expected == &digest,
            "deployment digest mismatch: expected {expected}, got {digest}"
        );
    }

    let release_id = format!("{}-{}", &paths_commit[..12], &digest[..12]);
    validate_release_id(&release_id)?;

    let release_dir = releases_base.join(&release_id);
    let target_cwd = release_cwd(&release_dir, spec.cwd_subdir.as_deref());
    let file_names: Vec<String> = tree
        .files
        .keys()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let original_cwd = existing
        .and_then(|dep| dep.original_cwd.clone())
        .or_else(|| (!job.cwd.starts_with(&releases_base)).then(|| job.cwd.clone()));

    let intact = release_dir_intact(
        &release_dir,
        &spec.paths,
        spec.cwd_subdir.as_deref(),
        &digest,
    )
    .unwrap_or(false);
    let already_active = existing.is_some_and(|dep| {
        dep.active == release_id
            && dep.repo == spec.repo
            && dep.r#ref == spec.r#ref
            && dep.paths == spec.paths
            && dep.cwd_subdir == spec.cwd_subdir
            && dep.paths_commit == paths_commit
            && dep.digest == digest
            && job.cwd == target_cwd
            && intact
    });

    let previous = existing.and_then(|dep| {
        if dep.active == release_id {
            dep.previous.clone()
        } else {
            Some(dep.active.clone())
        }
    });

    if options.dry_run {
        return Ok(ApplyReport {
            id: job.id,
            revision: job.revision,
            dry_run: true,
            changed: !already_active,
            release_id,
            previous,
            original_cwd,
            repo: spec.repo,
            r#ref: spec.r#ref,
            paths: spec.paths,
            cwd_subdir: spec.cwd_subdir,
            commit,
            paths_commit,
            digest,
            file_count: tree.files.len(),
            total_bytes: tree.total_bytes,
            files: file_names,
            cwd: target_cwd,
            pruned: Vec::new(),
            prune_deferred: false,
            prune_warning: None,
        });
    }

    if already_active {
        let (pruned, prune_deferred, prune_warning) = prune_after_apply(store, &job.id);
        return Ok(ApplyReport {
            id: job.id,
            revision: job.revision,
            dry_run: false,
            changed: false,
            release_id,
            previous,
            original_cwd,
            repo: spec.repo,
            r#ref: spec.r#ref,
            paths: spec.paths,
            cwd_subdir: spec.cwd_subdir,
            commit,
            paths_commit,
            digest,
            file_count: tree.files.len(),
            total_bytes: tree.total_bytes,
            files: file_names,
            cwd: target_cwd,
            pruned,
            prune_deferred,
            prune_warning,
        });
    }

    let now = Utc::now();
    let manifest = ReleaseManifest {
        repo: spec.repo.clone(),
        r#ref: spec.r#ref.clone(),
        paths: spec.paths.clone(),
        cwd_subdir: spec.cwd_subdir.clone(),
        commit: commit.clone(),
        paths_commit: paths_commit.clone(),
        digest: digest.clone(),
        file_count: tree.files.len(),
        total_bytes: tree.total_bytes,
        created_at: now,
    };
    publish_release(
        store,
        &job.id,
        &releases_base,
        &release_dir,
        &manifest,
        &tree,
        intact,
    )?;

    let deployment = Deployment {
        repo: spec.repo.clone(),
        r#ref: spec.r#ref.clone(),
        paths: spec.paths.clone(),
        cwd_subdir: spec.cwd_subdir.clone(),
        active: release_id.clone(),
        commit: commit.clone(),
        paths_commit: paths_commit.clone(),
        digest: digest.clone(),
        previous: previous.clone(),
        original_cwd: original_cwd.clone(),
        deployed_at: now,
    };
    let updated = store.switch_deployment(&job.id, job.revision, target_cwd.clone(), deployment)?;
    let (pruned, prune_deferred, prune_warning) = prune_after_apply(store, &job.id);

    Ok(ApplyReport {
        id: updated.id,
        revision: updated.revision,
        dry_run: false,
        changed: true,
        release_id,
        previous,
        original_cwd,
        repo: spec.repo,
        r#ref: spec.r#ref,
        paths: spec.paths,
        cwd_subdir: spec.cwd_subdir,
        commit,
        paths_commit,
        digest,
        file_count: tree.files.len(),
        total_bytes: tree.total_bytes,
        files: file_names,
        cwd: target_cwd,
        pruned,
        prune_deferred,
        prune_warning,
    })
}

/// Switch a deployed job back to its retained previous release without reading the source Git repo.
pub fn rollback(store: &Store, options: RollbackOptions) -> Result<RollbackReport> {
    let _apply_lock = if options.dry_run {
        None
    } else {
        Some(store.transaction(&format!("apply-{}", options.id))?)
    };

    let job = store.job(&options.id)?;
    job.validate()?;
    ensure!(job.id == options.id, "job ID mismatch");
    ensure!(
        matches!(job.target, Target::Command { .. }),
        "rollback requires a command job"
    );
    let current = job
        .deployment
        .as_ref()
        .context("job has no deployment to roll back")?;
    let prev_id = current
        .previous
        .as_deref()
        .context("job has no retained previous release to roll back to")?;
    validate_release_id(prev_id)?;

    let releases_base = store.root.join("releases").join(&job.id);
    let prev_dir = releases_base.join(prev_id);
    reject_symlinks(&prev_dir)?;
    ensure!(
        prev_dir.is_dir(),
        "previous release {prev_id} is missing from {}",
        releases_base.display()
    );
    let manifest: ReleaseManifest = read_json(&prev_dir.join("release.json"))
        .with_context(|| format!("cannot read manifest for previous release {prev_id}"))?;
    ensure!(
        release_dir_intact(
            &prev_dir,
            &manifest.paths,
            manifest.cwd_subdir.as_deref(),
            &manifest.digest
        )?,
        "previous release {prev_id} failed integrity verification"
    );
    let target_cwd = release_cwd(&prev_dir, manifest.cwd_subdir.as_deref());

    if options.dry_run {
        return Ok(RollbackReport {
            id: job.id,
            revision: job.revision,
            dry_run: true,
            active: prev_id.to_owned(),
            previous: current.active.clone(),
            commit: manifest.commit,
            paths_commit: manifest.paths_commit,
            digest: manifest.digest,
            cwd: target_cwd,
        });
    }

    // Preserve the job's current source repo/ref/original_cwd so moving a repo and
    // re-applying isn't undone by rolling back to an earlier release.
    let swapped = Deployment {
        repo: current.repo.clone(),
        r#ref: current.r#ref.clone(),
        paths: manifest.paths,
        cwd_subdir: manifest.cwd_subdir,
        active: prev_id.to_owned(),
        commit: manifest.commit.clone(),
        paths_commit: manifest.paths_commit.clone(),
        digest: manifest.digest.clone(),
        previous: Some(current.active.clone()),
        original_cwd: current.original_cwd.clone(),
        deployed_at: Utc::now(),
    };
    let updated = store.switch_deployment(&job.id, job.revision, target_cwd.clone(), swapped)?;

    Ok(RollbackReport {
        id: updated.id,
        revision: updated.revision,
        dry_run: false,
        active: prev_id.to_owned(),
        previous: current.active.clone(),
        commit: manifest.commit,
        paths_commit: manifest.paths_commit,
        digest: manifest.digest,
        cwd: target_cwd,
    })
}

/// Opportunistically prune old releases for a job when the caller already holds `run-<id>`.
/// Uses non-blocking locks for `apply-<id>` and `registry` so it can never deadlock or stall
/// a runner/supervisor, and performs deletions after releasing all locks.
pub fn prune_while_run_locked(store: &Store, id: &str) -> Result<()> {
    let base = store.root.join("releases").join(id);
    if !base.try_exists()? {
        return Ok(());
    }
    let Ok(apply_lock) = store.lock(&format!("apply-{id}")) else {
        return Ok(());
    };
    let Ok(registry_lock) = store.lock("registry") else {
        return Ok(());
    };
    let (_, trashed) = match stage_prune_locked(store, id, &base) {
        Ok(result) => result,
        Err(err) => {
            drop(registry_lock);
            drop(apply_lock);
            return Err(err);
        }
    };
    drop(registry_lock);
    drop(apply_lock);
    delete_trashed(&trashed)?;
    Ok(())
}

/// Read-only staleness check across jobs, deduplicated by `(repo, ref, paths)` and
/// executed in parallel with a short bounded deadline per unique source query.
/// Never modifies repositories or auto-applies commits.
pub fn inspect_jobs(jobs: &[Job]) -> BTreeMap<String, DeploymentStatus> {
    type Key = (PathBuf, String, Vec<String>);
    let mut groups: BTreeMap<Key, Vec<&Job>> = BTreeMap::new();
    for job in jobs {
        if let Some(dep) = &job.deployment {
            groups
                .entry((dep.repo.clone(), dep.r#ref.clone(), dep.paths.clone()))
                .or_default()
                .push(job);
        }
    }
    if groups.is_empty() {
        return BTreeMap::new();
    }

    let group_results: Vec<Vec<(String, DeploymentStatus)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = groups
            .into_iter()
            .map(|((repo, git_ref, paths), group_jobs)| {
                let fallback_jobs: Vec<(String, Deployment)> = group_jobs
                    .iter()
                    .map(|j| (j.id.clone(), j.deployment.clone().unwrap()))
                    .collect();
                let handle =
                    scope.spawn(move || inspect_group(&repo, &git_ref, &paths, &group_jobs));
                (fallback_jobs, handle)
            })
            .collect();
        handles
            .into_iter()
            .map(|(fallback_jobs, handle)| {
                handle.join().unwrap_or_else(|_| {
                    fallback_jobs
                        .into_iter()
                        .map(|(id, dep)| {
                            (
                                id.clone(),
                                DeploymentStatus {
                                    id,
                                    active: dep.active,
                                    repo: dep.repo,
                                    r#ref: dep.r#ref,
                                    commit: dep.commit,
                                    paths_commit: dep.paths_commit,
                                    latest_commit: None,
                                    latest_paths_commit: None,
                                    stale: false,
                                    commits_behind: None,
                                    error: Some("deployment status check panicked".into()),
                                },
                            )
                        })
                        .collect()
                })
            })
            .collect()
    });

    let mut statuses = BTreeMap::new();
    for group in group_results {
        for (id, status) in group {
            statuses.insert(id, status);
        }
    }
    statuses
}

/// Inspect all deployed jobs in the store.
pub fn inspect_all(store: &Store) -> Result<Vec<DeploymentStatus>> {
    let inventory = store.jobs()?;
    Ok(inspect_jobs(&inventory.jobs).into_values().collect())
}

fn inspect_group(
    repo: &Path,
    git_ref: &str,
    paths: &[String],
    jobs: &[&Job],
) -> Vec<(String, DeploymentStatus)> {
    let deadline = Instant::now() + GIT_STATUS_DEADLINE;
    let remaining = || deadline.saturating_duration_since(Instant::now());

    let resolved = (|| -> Result<(String, String)> {
        let budget = remaining();
        ensure!(!budget.is_zero(), "status check timed out");
        let latest_commit = resolve_commit(repo, git_ref, budget)?;
        let budget = remaining();
        ensure!(!budget.is_zero(), "status check timed out");
        let latest_paths_commit = resolve_paths_commit(repo, &latest_commit, paths, budget)?;
        Ok((latest_commit, latest_paths_commit))
    })();

    let mut out = Vec::with_capacity(jobs.len());
    let mut behind_cache: BTreeMap<String, Option<u64>> = BTreeMap::new();

    for job in jobs {
        let dep = job.deployment.as_ref().expect("grouped by deployment");
        if !job.cwd.is_dir() {
            out.push((
                job.id.clone(),
                DeploymentStatus {
                    id: job.id.clone(),
                    active: dep.active.clone(),
                    repo: dep.repo.clone(),
                    r#ref: dep.r#ref.clone(),
                    commit: dep.commit.clone(),
                    paths_commit: dep.paths_commit.clone(),
                    latest_commit: None,
                    latest_paths_commit: None,
                    stale: false,
                    commits_behind: None,
                    error: Some(format!(
                        "active release directory is missing: {}",
                        job.cwd.display()
                    )),
                },
            ));
            continue;
        }
        let status = match &resolved {
            Ok((latest_commit, latest_paths_commit)) => {
                let stale = latest_paths_commit != &dep.paths_commit;
                let commits_behind = if !stale {
                    Some(0)
                } else if let Some(cached) = behind_cache.get(&dep.paths_commit) {
                    *cached
                } else {
                    let budget = remaining();
                    let count = if budget.is_zero() {
                        None
                    } else {
                        count_commits_behind(
                            repo,
                            &dep.paths_commit,
                            latest_paths_commit,
                            paths,
                            budget,
                        )
                    };
                    behind_cache.insert(dep.paths_commit.clone(), count);
                    count
                };
                DeploymentStatus {
                    id: job.id.clone(),
                    active: dep.active.clone(),
                    repo: dep.repo.clone(),
                    r#ref: dep.r#ref.clone(),
                    commit: dep.commit.clone(),
                    paths_commit: dep.paths_commit.clone(),
                    latest_commit: Some(latest_commit.clone()),
                    latest_paths_commit: Some(latest_paths_commit.clone()),
                    stale,
                    commits_behind,
                    error: None,
                }
            }
            Err(error) => DeploymentStatus {
                id: job.id.clone(),
                active: dep.active.clone(),
                repo: dep.repo.clone(),
                r#ref: dep.r#ref.clone(),
                commit: dep.commit.clone(),
                paths_commit: dep.paths_commit.clone(),
                latest_commit: None,
                latest_paths_commit: None,
                stale: false,
                commits_behind: None,
                error: Some(format!("{error:#}")),
            },
        };
        out.push((job.id.clone(), status));
    }
    out
}

fn release_cwd(release_dir: &Path, cwd_subdir: Option<&Path>) -> PathBuf {
    let files = release_dir.join("files");
    match cwd_subdir {
        Some(subdir) => files.join(subdir),
        None => files,
    }
}

/// Verify both the release manifest and every regular file under `files/` against `expected_digest`.
fn release_dir_intact(
    release_dir: &Path,
    paths: &[String],
    cwd_subdir: Option<&Path>,
    expected_digest: &str,
) -> Result<bool> {
    if !release_dir.try_exists()? {
        return Ok(false);
    }
    reject_symlinks(release_dir)?;
    let manifest_path = release_dir.join("release.json");
    if !manifest_path.try_exists()? {
        return Ok(false);
    }
    let manifest: ReleaseManifest = read_json(&manifest_path)?;
    if manifest.digest != expected_digest
        || manifest.paths != paths
        || manifest.cwd_subdir.as_deref() != cwd_subdir
    {
        return Ok(false);
    }
    let files_root = release_dir.join("files");
    reject_symlinks(&files_root)?;
    if !files_root.is_dir() {
        return Ok(false);
    }
    let cwd = release_cwd(release_dir, cwd_subdir);
    reject_symlinks(&cwd)?;
    if !cwd.is_dir() {
        return Ok(false);
    }

    let mut files = BTreeMap::new();
    let mut total_bytes = 0u64;
    if !collect_release_files(&files_root, &files_root, &mut files, &mut total_bytes)? {
        return Ok(false);
    }
    let tree = ArchivedTree { files, total_bytes };
    let actual_digest = compute_digest(paths, cwd_subdir, &tree)?;
    Ok(actual_digest == expected_digest)
}

fn collect_release_files(
    root: &Path,
    dir: &Path,
    files: &mut BTreeMap<PathBuf, ArchivedFile>,
    total_bytes: &mut u64,
) -> Result<bool> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Ok(false);
        }
        if meta.is_dir() {
            if !collect_release_files(root, &path, files, total_bytes)? {
                return Ok(false);
            }
        } else if meta.is_file() {
            if files.len() >= MAX_FILES {
                return Ok(false);
            }
            let bytes = fs::read(&path)?;
            let Some(sum) = total_bytes.checked_add(bytes.len() as u64) else {
                return Ok(false);
            };
            if sum > MAX_CONTENT_BYTES {
                return Ok(false);
            }
            *total_bytes = sum;
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 != 0 {
                    0o500
                } else {
                    0o400
                }
            };
            #[cfg(not(unix))]
            let mode = 0o400;
            let rel = path.strip_prefix(root)?.to_owned();
            files.insert(rel, ArchivedFile { bytes, mode });
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

fn normalize_paths(raw_paths: &[String]) -> Result<Vec<String>> {
    ensure!(
        !raw_paths.is_empty() && raw_paths.len() <= 256,
        "deployment requires 1–256 relative paths"
    );
    let mut set = BTreeSet::new();
    for raw in raw_paths {
        let trimmed = raw.trim_end_matches('/');
        ensure!(
            !trimmed.is_empty(),
            "deployment path cannot be empty or root: {raw:?}"
        );
        let path = Path::new(trimmed);
        validate_rel_path(path)?;
        let normalized = path
            .components()
            .map(|c| match c {
                Component::Normal(part) => part.to_str().context("path must be valid UTF-8"),
                _ => bail!("expected a relative path without traversal: {raw:?}"),
            })
            .collect::<Result<Vec<_>>>()?
            .join("/");
        set.insert(normalized);
    }
    let paths: Vec<String> = set.into_iter().collect();
    for (i, a) in paths.iter().enumerate() {
        let prefix = format!("{a}/");
        for b in &paths[i + 1..] {
            ensure!(
                !b.starts_with(&prefix),
                "overlapping deployment paths: {a:?} already includes {b:?}"
            );
        }
    }
    Ok(paths)
}

fn normalize_subdir(raw: &Path) -> Result<PathBuf> {
    let raw_str = raw.to_str().context("cwd_subdir must be valid UTF-8")?;
    let trimmed = raw_str.trim_end_matches('/');
    let path = Path::new(trimmed);
    validate_rel_path(path)?;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(part) => out.push(part),
            _ => bail!("invalid cwd_subdir: {}", raw.display()),
        }
    }
    Ok(out)
}

fn verify_cwd_subdir(tree: &ArchivedTree, cwd_subdir: Option<&Path>) -> Result<()> {
    let Some(subdir) = cwd_subdir else {
        return Ok(());
    };
    let exists_as_dir = tree
        .files
        .keys()
        .any(|file| file.parent().is_some_and(|p| p.starts_with(subdir)));
    ensure!(
        exists_as_dir,
        "--cwd-subdir {} does not exist as a directory in the snapshot paths",
        subdir.display()
    );
    ensure!(
        !tree.files.contains_key(subdir),
        "--cwd-subdir {} is a file, not a directory",
        subdir.display()
    );
    Ok(())
}

fn run_git(
    repo: &Path,
    args: &[String],
    input: Option<&str>,
    limit: u64,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let repo_str = repo
        .to_str()
        .context("Git repository path must be valid UTF-8")?;
    let mut argv = Vec::with_capacity(args.len() + 6);
    argv.push("git".into());
    argv.push("--no-optional-locks".into());
    argv.push("--no-replace-objects".into());
    argv.push("--literal-pathspecs".into());
    argv.push("-C".into());
    argv.push(repo_str.into());
    argv.extend(args.iter().cloned());
    let env = BTreeMap::from([("GIT_TERMINAL_PROMPT".into(), "0".into())]);
    // Strip all inherited GIT_* overrides (e.g. GIT_DIR, GIT_WORK_TREE, GIT_COMMON_DIR)
    // so hooks or caller shells can never redirect reads to another repository.
    let captured = process::capture_clean_env(&argv, repo, input, &["GIT_"], &env, limit, timeout)?;
    if captured.outcome.status != "succeeded" {
        bail!(
            "git {} failed in {} ({})",
            args.first().map_or("command", String::as_str),
            repo.display(),
            captured
                .outcome
                .error
                .unwrap_or_else(|| captured.outcome.status.clone())
        );
    }
    Ok(captured.stdout)
}

fn verify_repo_root(repo: &Path) -> Result<PathBuf> {
    let canonical = repo
        .canonicalize()
        .with_context(|| format!("cannot access Git repository {}", repo.display()))?;
    ensure!(
        canonical.is_dir(),
        "Git repository path is not a directory: {}",
        canonical.display()
    );
    let out = run_git(
        &canonical,
        &["rev-parse".into(), "--show-toplevel".into()],
        None,
        64 * 1024,
        GIT_QUERY_TIMEOUT,
    )
    .with_context(|| format!("{} is not a Git repository", canonical.display()))?;
    let top_raw = String::from_utf8(out)
        .context("git rev-parse returned non-UTF-8 path")?
        .trim()
        .to_owned();
    let toplevel = PathBuf::from(&top_raw)
        .canonicalize()
        .with_context(|| format!("cannot resolve Git toplevel {top_raw}"))?;
    ensure!(
        toplevel == canonical,
        "--repo must be the Git repository root ({}), not a subdirectory ({})",
        toplevel.display(),
        canonical.display()
    );
    Ok(canonical)
}

fn resolve_commit(repo: &Path, git_ref: &str, timeout: Duration) -> Result<String> {
    validate_git_ref(git_ref)?;
    let rev = format!("{git_ref}^{{commit}}");
    let out = run_git(
        repo,
        &[
            "rev-parse".into(),
            "--verify".into(),
            "--end-of-options".into(),
            rev,
        ],
        None,
        4096,
        timeout,
    )
    .with_context(|| format!("cannot resolve Git ref {git_ref:?} in {}", repo.display()))?;
    let sha = String::from_utf8(out)
        .context("git rev-parse returned non-UTF-8 commit SHA")?
        .trim()
        .to_owned();
    validate_hex(&sha, 40, 64, "Git commit SHA")?;
    Ok(sha)
}

fn resolve_paths_commit(
    repo: &Path,
    commit: &str,
    paths: &[String],
    timeout: Duration,
) -> Result<String> {
    let mut args = vec![
        "rev-list".into(),
        "-n".into(),
        "1".into(),
        commit.into(),
        "--".into(),
    ];
    args.extend(paths.iter().cloned());
    let out = run_git(repo, &args, None, 4096, timeout)?;
    let sha = String::from_utf8(out)
        .context("git rev-list returned non-UTF-8 commit SHA")?
        .trim()
        .to_owned();
    ensure!(
        !sha.is_empty(),
        "none of the selected paths exist in commit {commit}: {}",
        paths.join(", ")
    );
    validate_hex(&sha, 40, 64, "Git paths_commit SHA")?;
    Ok(sha)
}

fn count_commits_behind(
    repo: &Path,
    from_commit: &str,
    to_commit: &str,
    paths: &[String],
    timeout: Duration,
) -> Option<u64> {
    let mut args = vec![
        "rev-list".into(),
        "--left-right".into(),
        "--count".into(),
        format!("{from_commit}...{to_commit}"),
        "--".into(),
    ];
    args.extend(paths.iter().cloned());
    let out = run_git(repo, &args, None, 4096, timeout).ok()?;
    let text = String::from_utf8(out).ok()?;
    let mut parts = text.split_whitespace();
    let ahead: u64 = parts.next()?.parse().ok()?;
    let behind: u64 = parts.next()?.parse().ok()?;
    // Pure fast-forward has `ahead == 0 && behind > 0`. If `ahead > 0` (rewound or
    // rewritten history) or `behind == 0`, return `None` so callers report "diverged".
    (ahead == 0 && behind > 0).then_some(behind)
}

/// Extract exact committed blobs via `git ls-tree -r -z` + `git cat-file --batch`,
/// bypassing `.gitattributes` (`export-ignore`, `export-subst`, smudge/CRLF filters).
fn extract_committed_tree(repo: &Path, commit: &str, paths: &[String]) -> Result<ArchivedTree> {
    let mut ls_args = vec![
        "ls-tree".into(),
        "-r".into(),
        "-z".into(),
        commit.into(),
        "--".into(),
    ];
    ls_args.extend(paths.iter().cloned());
    let ls_out = run_git(repo, &ls_args, None, 8 * 1024 * 1024, GIT_EXTRACT_TIMEOUT)
        .with_context(|| format!("git ls-tree failed for commit {commit}"))?;

    let mut entries: BTreeMap<PathBuf, TreeEntry> = BTreeMap::new();
    for raw in ls_out.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let tab = raw
            .iter()
            .position(|&b| b == b'\t')
            .context("malformed git ls-tree entry")?;
        let meta = std::str::from_utf8(&raw[..tab]).context("non-UTF-8 git ls-tree metadata")?;
        let rel_str =
            std::str::from_utf8(&raw[tab + 1..]).context("non-UTF-8 path in git ls-tree")?;
        let mut parts = meta.split(' ');
        let mode_str = parts.next().context("missing mode in git ls-tree")?;
        let kind = parts.next().context("missing type in git ls-tree")?;
        let oid = parts.next().context("missing object ID in git ls-tree")?;
        ensure!(parts.next().is_none(), "unexpected git ls-tree metadata");

        if mode_str == "160000" || kind == "commit" {
            bail!("git submodules are not allowed in deployments: {rel_str}");
        }
        if mode_str == "120000" {
            bail!("symlinks are not allowed in deployments: {rel_str}");
        }
        ensure!(
            kind == "blob" && matches!(mode_str, "100644" | "100755"),
            "unsupported git tree entry ({mode_str} {kind}) in deployment: {rel_str}"
        );
        validate_hex(oid, 40, 64, "git blob OID")?;
        let path = PathBuf::from(rel_str);
        validate_rel_path(&path)?;
        ensure!(
            entries.len() < MAX_FILES,
            "deployment exceeds maximum of {MAX_FILES} files"
        );
        let mode = if mode_str == "100755" { 0o500 } else { 0o400 };
        ensure!(
            entries
                .insert(
                    path.clone(),
                    TreeEntry {
                        oid: oid.to_owned(),
                        mode,
                    },
                )
                .is_none(),
            "duplicate file in git tree: {}",
            path.display()
        );
    }

    ensure!(
        !entries.is_empty(),
        "selected paths matched no tracked files in commit {commit}"
    );
    for requested in paths {
        let prefix = format!("{requested}/");
        ensure!(
            entries.keys().any(|p| {
                let s = p.to_string_lossy();
                s == *requested || s.starts_with(&prefix)
            }),
            "deployment path {requested:?} matched no tracked files in commit {commit}"
        );
    }
    for file in entries.keys() {
        for ancestor in file.ancestors().skip(1) {
            if !ancestor.as_os_str().is_empty() {
                ensure!(
                    !entries.contains_key(ancestor),
                    "git tree file {} collides with parent file {}",
                    file.display(),
                    ancestor.display()
                );
            }
        }
    }

    // Deduplicate identical blob OIDs when streaming through `git cat-file --batch`.
    let mut unique_oids: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for entry in entries.values() {
        if seen.insert(entry.oid.clone()) {
            unique_oids.push(entry.oid.clone());
        }
    }
    let mut batch_input = String::with_capacity(unique_oids.len() * 41);
    for oid in &unique_oids {
        batch_input.push_str(oid);
        batch_input.push('\n');
    }
    let batch_out = run_git(
        repo,
        &["cat-file".into(), "--batch".into()],
        Some(&batch_input),
        MAX_BATCH_BYTES,
        GIT_EXTRACT_TIMEOUT,
    )
    .with_context(|| format!("git cat-file --batch failed for commit {commit}"))?;

    let blobs = parse_cat_file_batch(&unique_oids, &batch_out)?;

    let mut files = BTreeMap::new();
    let mut total_bytes = 0u64;
    for (path, entry) in entries {
        let bytes = blobs
            .get(&entry.oid)
            .with_context(|| format!("missing blob {} for {}", entry.oid, path.display()))?
            .clone();
        total_bytes = total_bytes
            .checked_add(bytes.len() as u64)
            .filter(|&n| n <= MAX_CONTENT_BYTES)
            .context("deployment exceeds 64 MiB limit")?;
        files.insert(
            path,
            ArchivedFile {
                bytes,
                mode: entry.mode,
            },
        );
    }

    Ok(ArchivedTree { files, total_bytes })
}

fn parse_cat_file_batch(oids: &[String], bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut pos = 0usize;
    let mut blobs = BTreeMap::new();
    let mut unique_bytes = 0u64;
    for expected_oid in oids {
        let nl = bytes[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .context("truncated git cat-file --batch header")?;
        let header = std::str::from_utf8(&bytes[pos..pos + nl])
            .context("non-UTF-8 git cat-file --batch header")?;
        pos += nl + 1;
        let mut parts = header.split(' ');
        let got_oid = parts.next().context("missing OID in cat-file output")?;
        let kind = parts.next().context("missing type in cat-file output")?;
        let size_str = parts.next().context("missing size in cat-file output")?;
        ensure!(
            parts.next().is_none() && got_oid == expected_oid && kind == "blob",
            "unexpected git cat-file header: {header:?}"
        );
        let size: u64 = size_str.parse().context("invalid blob size in cat-file")?;
        unique_bytes = unique_bytes
            .checked_add(size)
            .filter(|&n| n <= MAX_CONTENT_BYTES)
            .context("deployment exceeds 64 MiB limit")?;
        let size_usize = usize::try_from(size).context("blob size overflows usize")?;
        ensure!(
            pos + size_usize < bytes.len() && bytes[pos + size_usize] == b'\n',
            "truncated git cat-file --batch payload for {expected_oid}"
        );
        blobs.insert(expected_oid.clone(), bytes[pos..pos + size_usize].to_vec());
        pos += size_usize + 1;
    }
    ensure!(pos == bytes.len(), "trailing bytes in git cat-file output");
    Ok(blobs)
}

fn compute_digest(
    paths: &[String],
    cwd_subdir: Option<&Path>,
    tree: &ArchivedTree,
) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(b"vardr-git-release-v1\0");
    hash.update(serde_json::to_vec(paths)?);
    hash.update(b"\0");
    if let Some(subdir) = cwd_subdir {
        hash.update(subdir.to_string_lossy().as_bytes());
    }
    hash.update(b"\0");
    for (path, file) in &tree.files {
        hash.update(path.to_string_lossy().as_bytes());
        hash.update(b"\0");
        hash.update(file.mode.to_be_bytes());
        hash.update(Sha256::digest(&file.bytes));
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// Refuse to deploy when `argv` (standalone or embedded, e.g. `sh -c "..."` or `--flag=/repo/...`)
/// or module-search env vars still point directly at deployed files inside the live source repo.
fn reject_live_repo_references(
    spec: &Spec,
    current_cwd: &Path,
    releases_base: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let cwd_in_releases = current_cwd.starts_with(releases_base);
    let mut repo_roots = vec![spec.repo.to_string_lossy().trim_end_matches('/').to_owned()];
    if spec.repo_raw.is_absolute() {
        let raw_clean = clean_lexical(&spec.repo_raw)
            .to_string_lossy()
            .trim_end_matches('/')
            .to_owned();
        if !repo_roots.contains(&raw_clean) {
            repo_roots.push(raw_clean);
        }
    }

    for (index, arg) in argv.iter().enumerate() {
        if arg.is_empty() {
            continue;
        }
        let arg_path = Path::new(arg);
        let candidate = if arg_path.is_absolute() {
            Some(arg_path.to_owned())
        } else if !cwd_in_releases
            && arg_path
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            Some(current_cwd.join(arg_path))
        } else {
            None
        };
        if let Some(candidate) = candidate {
            if resolve_candidate(&candidate).as_deref() == Some(spec.repo.as_path()) {
                bail!(
                    "argv[{index}] ({arg}) points directly to the live source repository root; avoid switching back into the live checkout before running `vardr apply`"
                );
            }
            if let Some(rel) = path_inside_deployed_subtrees(&candidate, &spec.repo, &spec.paths) {
                let suggested = match &spec.cwd_subdir {
                    Some(sub) => rel.strip_prefix(sub).unwrap_or(&rel).to_owned(),
                    None => rel,
                };
                bail!(
                    "argv[{index}] ({arg}) points directly into the live source repo's deployed files; update it to a release-relative path (e.g. {:?}) before running `vardr apply`",
                    suggested.to_string_lossy()
                );
            }
        }
        if let Some(embedded) = find_embedded_repo_path(arg, &repo_roots, &spec.paths) {
            bail!(
                "argv[{index}] contains a live source repo reference ({embedded:?}); use a release-relative path before running `vardr apply`"
            );
        }
    }

    for var in ["PYTHONPATH", "NODE_PATH"] {
        if let Some(value) = env.get(var) {
            for entry in value.split(':').filter(|s| !s.is_empty()) {
                let path = Path::new(entry);
                if path.is_absolute()
                    && let Some(resolved) = resolve_candidate(path)
                    && (resolved == spec.repo
                        || path_inside_deployed_subtrees(&resolved, &spec.repo, &spec.paths)
                            .is_some())
                {
                    bail!(
                        "environment variable {var} includes {entry:?}, which points into the live source repo; remove or point it outside the deployed code tree before applying"
                    );
                }
            }
        }
    }

    Ok(())
}

/// On first apply, ensure any relative `argv` entry that currently resolves to an existing
/// file or directory under `current_cwd` also exists at that relative path in the new release `cwd`.
fn verify_relative_argv_present(
    current_cwd: &Path,
    releases_base: &Path,
    spec: &Spec,
    tree: &ArchivedTree,
    argv: &[String],
) -> Result<()> {
    if current_cwd.starts_with(releases_base) {
        return Ok(());
    }
    let release_dirs: BTreeSet<PathBuf> = tree
        .files
        .keys()
        .flat_map(|file| {
            file.ancestors()
                .skip(1)
                .filter(|a| !a.as_os_str().is_empty())
                .map(Path::to_owned)
        })
        .collect();

    for (index, arg) in argv.iter().enumerate() {
        if arg.is_empty() || arg.starts_with('-') {
            continue;
        }
        // Bare executable name at argv[0] uses PATH, not cwd.
        if index == 0 && !arg.contains('/') {
            continue;
        }
        // For `python -m pkg.submod`, verify the top-level package/module if it currently resolves in cwd.
        if index > 0 && argv[index - 1] == "-m" && !arg.contains('/') {
            let top = arg.split('.').next().unwrap_or(arg);
            let pkg_dir = Path::new(top);
            let mod_file = PathBuf::from(format!("{top}.py"));
            let exists_in_cwd =
                current_cwd.join(pkg_dir).is_dir() || current_cwd.join(&mod_file).is_file();
            if exists_in_cwd {
                let rel_dir = match &spec.cwd_subdir {
                    Some(sub) => clean_lexical(&sub.join(pkg_dir)),
                    None => pkg_dir.to_owned(),
                };
                let rel_file = match &spec.cwd_subdir {
                    Some(sub) => clean_lexical(&sub.join(&mod_file)),
                    None => mod_file,
                };
                ensure!(
                    release_dirs.contains(&rel_dir) || tree.files.contains_key(&rel_file),
                    "argv[{index}] (-m {arg:?}) resolves under current cwd ({}) but not under the new release cwd; pass --cwd-subdir before applying",
                    current_cwd.display()
                );
            }
            continue;
        }
        let arg_path = Path::new(arg);
        if arg_path.is_absolute() {
            continue;
        }
        if !current_cwd.join(arg_path).exists() {
            continue;
        }
        let combined = match &spec.cwd_subdir {
            Some(sub) => sub.join(arg_path),
            None => arg_path.to_owned(),
        };
        let mut depth: isize = 0;
        let mut escapes_release = false;
        for component in combined.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    depth -= 1;
                    if depth < 0 {
                        escapes_release = true;
                        break;
                    }
                }
                Component::Normal(_) => depth += 1,
                _ => {
                    escapes_release = true;
                    break;
                }
            }
        }
        let target_rel = clean_lexical(&combined);
        let in_release = !escapes_release
            && (target_rel.as_os_str().is_empty()
                || tree.files.contains_key(&target_rel)
                || release_dirs.contains(&target_rel));
        ensure!(
            in_release,
            "argv[{index}] ({arg:?}) exists under current cwd ({}) but not under the new release cwd; pass --cwd-subdir or update argv before applying",
            current_cwd.display()
        );
    }
    Ok(())
}

fn collapse_slashes(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut prev_slash = false;
    for ch in value.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push('/');
            }
            prev_slash = true;
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    out
}

fn is_shell_delimiter(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t'
            | b'\n'
            | b'\r'
            | b'\''
            | b'"'
            | b'`'
            | b':'
            | b';'
            | b')'
            | b'}'
            | b']'
            | b','
            | b'&'
            | b'|'
            | b'<'
            | b'>'
            | b'\\'
    )
}

fn is_left_path_boundary(bytes: &[u8], start: usize) -> bool {
    if start == 0 {
        return true;
    }
    let prev = bytes[start - 1];
    if !matches!(
        prev,
        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'.' | b'/'
    ) {
        return true;
    }
    // Also recognize attached short options such as `-I/repo/scripts` or `-C/repo`.
    start >= 2
        && bytes[start - 2] == b'-'
        && prev.is_ascii_alphabetic()
        && (start == 2 || is_shell_delimiter(bytes[start - 3]))
}

fn find_embedded_repo_path(
    arg: &str,
    repo_roots: &[String],
    deployed_paths: &[String],
) -> Option<String> {
    let collapsed = collapse_slashes(arg);
    let bytes = collapsed.as_bytes();
    for root in repo_roots {
        // 1. Deployed subtrees inside the repo (e.g. `/repo/scripts/a.py`).
        for deployed in deployed_paths {
            let needle = format!("{root}/{deployed}");
            let mut search_from = 0usize;
            while let Some(rel_idx) = collapsed[search_from..].find(&needle) {
                let start = search_from + rel_idx;
                let end = start + needle.len();
                let left_ok = is_left_path_boundary(bytes, start);
                let right_ok =
                    end == bytes.len() || bytes[end] == b'/' || is_shell_delimiter(bytes[end]);
                if left_ok && right_ok {
                    return Some(needle);
                }
                search_from = start + 1;
            }
        }
        // 2. Bare repo root as a complete path token (e.g. `cd /repo && ...` or `env -C /repo`),
        //    while still allowing non-deployed subpaths like `/repo/.venv/bin/python`.
        let mut search_from = 0usize;
        while let Some(rel_idx) = collapsed[search_from..].find(root.as_str()) {
            let start = search_from + rel_idx;
            let end = start + root.len();
            let left_ok = is_left_path_boundary(bytes, start);
            let right_ok = end == bytes.len()
                || is_shell_delimiter(bytes[end])
                || (bytes[end] == b'/'
                    && (end + 1 == bytes.len() || is_shell_delimiter(bytes[end + 1])));
            if left_ok && right_ok {
                return Some(root.clone());
            }
            search_from = start + 1;
        }
    }
    None
}

fn resolve_candidate(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = path.canonicalize() {
        return Some(canon);
    }
    let mut existing = path.to_owned();
    let mut tail = Vec::new();
    while !existing.exists() {
        let name = existing.file_name()?.to_owned();
        tail.push(name);
        if !existing.pop() {
            return None;
        }
    }
    let mut resolved = existing.canonicalize().ok()?;
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    Some(clean_lexical(&resolved))
}

fn clean_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn path_inside_deployed_subtrees(
    candidate: &Path,
    repo: &Path,
    deployed_paths: &[String],
) -> Option<PathBuf> {
    let resolved = resolve_candidate(candidate)?;
    let rel = resolved.strip_prefix(repo).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    let covered = deployed_paths.iter().any(|p| {
        let prefix = Path::new(p);
        rel == prefix || rel.starts_with(prefix)
    });
    covered.then(|| rel.to_owned())
}

fn publish_release(
    store: &Store,
    id: &str,
    base: &Path,
    dest: &Path,
    manifest: &ReleaseManifest,
    tree: &ArchivedTree,
    already_intact: bool,
) -> Result<()> {
    reject_symlinks(base)?;
    fs::create_dir_all(base)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(base, fs::Permissions::from_mode(0o700))?;
    }

    if dest.try_exists()? && already_intact {
        return Ok(());
    }

    let stage = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(base)?;
    let files_root = stage.path().join("files");
    fs::create_dir_all(&files_root)?;
    let mut created_dirs = BTreeSet::new();
    created_dirs.insert(files_root.clone());

    for (rel, data) in &tree.files {
        let full = files_root.join(rel);
        let parent = full.parent().context("missing parent directory")?;
        fs::create_dir_all(parent)?;
        for anc in parent
            .ancestors()
            .take_while(|p| p.starts_with(&files_root))
        {
            created_dirs.insert(anc.to_owned());
        }
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(data.mode).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts
            .open(&full)
            .with_context(|| format!("cannot write {}", full.display()))?;
        file.write_all(&data.bytes)?;
        file.sync_all()?;
    }

    for dir in created_dirs.iter().rev() {
        File::open(dir)?.sync_all()?;
    }

    write_json(&stage.path().join("release.json"), manifest)?;

    // Lock the extracted tree read-only bottom-up so jobs cannot mutate deployed code
    // or write bytecode caches into the release directory.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in created_dirs.iter().rev() {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o500))?;
        }
    }

    // If a damaged or partial release already occupies `dest`, require the job to be idle
    // (holding both `registry` and `run-<id>`) so we never yank files out from under an
    // active process or expose a missing-directory gap to a scheduled dispatch.
    if dest.try_exists()? {
        reject_symlinks(dest)?;
        let stage_path = stage.keep();
        let cleanup_stage = || {
            let _ = remove_readonly_tree(&stage_path);
        };
        let registry_lock = match store.transaction("registry") {
            Ok(lock) => lock,
            Err(err) => {
                cleanup_stage();
                return Err(err);
            }
        };
        let run_lock = match store.lock(&format!("run-{id}")).with_context(|| {
            format!(
                "cannot repair damaged release {} while job {id} is running; wait for it to finish or pause it before re-applying",
                dest.file_name().map_or_else(
                    || dest.display().to_string(),
                    |n| n.to_string_lossy().into_owned()
                )
            )
        }) {
            Ok(lock) => lock,
            Err(err) => {
                drop(registry_lock);
                cleanup_stage();
                return Err(err);
            }
        };
        let trash = base.join(format!(".trash-{}", uuid::Uuid::new_v4()));
        if let Err(err) = fs::rename(dest, &trash)
            .with_context(|| format!("cannot replace damaged release {}", dest.display()))
        {
            drop(run_lock);
            drop(registry_lock);
            cleanup_stage();
            return Err(err);
        }
        let swap = fs::rename(&stage_path, dest);
        if let Err(err) = swap {
            let _ = fs::rename(&trash, dest);
            drop(run_lock);
            drop(registry_lock);
            cleanup_stage();
            return Err(err).with_context(|| format!("cannot publish release {}", dest.display()));
        }
        drop(run_lock);
        drop(registry_lock);
        let _ = remove_readonly_tree(&trash);
    } else {
        let stage_path = stage.keep();
        if let Err(err) = fs::rename(&stage_path, dest) {
            let _ = remove_readonly_tree(&stage_path);
            return Err(err).with_context(|| format!("cannot publish release {}", dest.display()));
        }
    }

    for dir in base.ancestors().take(3) {
        if let Ok(handle) = File::open(dir) {
            let _ = handle.sync_all();
        }
    }
    Ok(())
}

/// Run release pruning after a successful apply without turning a prune error into a failed apply.
fn prune_after_apply(store: &Store, id: &str) -> (Vec<String>, bool, Option<String>) {
    match prune_releases_under_apply_lock(store, id) {
        Ok((pruned, deferred)) => (pruned, deferred, None),
        Err(error) => (Vec::new(), false, Some(format!("{error:#}"))),
    }
}

/// Retain only the active release and one previous release for rollback.
/// Caller MUST hold `apply-<id>`. Acquires `registry` + non-blocking `run-<id>` ONLY for the
/// fast rename to `.trash-*`, releases both locks immediately so scheduled dispatches are never
/// dropped, then deletes `.trash-*` outside all locks.
fn prune_releases_under_apply_lock(store: &Store, id: &str) -> Result<(Vec<String>, bool)> {
    let base = store.root.join("releases").join(id);
    if !base.try_exists()? {
        return Ok((Vec::new(), false));
    }
    reject_symlinks(&base)?;

    let registry_lock = store.transaction("registry")?;
    let Ok(run_lock) = store.lock(&format!("run-{id}")) else {
        return Ok((Vec::new(), true));
    };
    let (pruned_ids, trashed) = stage_prune_locked(store, id, &base)?;
    drop(run_lock);
    drop(registry_lock);

    delete_trashed(&trashed)?;
    Ok((pruned_ids, false))
}

/// Caller must hold `apply-<id>`, `registry`, and `run-<id>`.
/// Re-reads the live job definition to determine the exact active/previous IDs to keep,
/// then renames stale releases and leftover `.staging-*` directories to `.trash-*`.
fn stage_prune_locked(store: &Store, id: &str, base: &Path) -> Result<(Vec<String>, Vec<PathBuf>)> {
    reject_symlinks(base)?;
    let mut keep = BTreeSet::new();
    if store.has_job(id)? {
        let job = store.job(id)?;
        if let Some(dep) = job.deployment {
            keep.insert(dep.active);
            if let Some(prev) = dep.previous {
                keep.insert(prev);
            }
        }
        // Defense in depth: never prune whichever release directory contains `job.cwd`.
        let cleaned_cwd = clean_lexical(&job.cwd);
        if let Ok(rel) = cleaned_cwd.strip_prefix(base)
            && let Some(Component::Normal(first)) = rel.components().next()
            && let Some(name) = first.to_str()
        {
            keep.insert(name.to_owned());
        }
    }

    let mut pruned_ids = Vec::new();
    let mut trashed = Vec::new();
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(".trash-") {
            trashed.push(entry.path());
            continue;
        }
        if keep.contains(&name) {
            continue;
        }
        let is_release = validate_release_id(&name).is_ok();
        let is_staging = name.starts_with(".staging-");
        if !is_release && !is_staging {
            continue;
        }
        let trash = base.join(format!(".trash-{}", uuid::Uuid::new_v4()));
        fs::rename(entry.path(), &trash)?;
        if is_release {
            pruned_ids.push(name);
        }
        trashed.push(trash);
    }
    pruned_ids.sort();
    Ok((pruned_ids, trashed))
}

fn delete_trashed(trashed: &[PathBuf]) -> Result<()> {
    for path in trashed {
        remove_readonly_tree(path)?;
    }
    Ok(())
}
