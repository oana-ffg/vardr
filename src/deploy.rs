//! Explicit, committed Git-subtree deployments for command jobs.
//!
//! `vardr apply` archives committed paths from a Git ref into an immutable,
//! read-only release directory under `<VARDR_HOME>/releases/<job-id>/<release-id>/`,
//! switches the job's working directory to that release using a revision-checked save
//! that preserves scheduling baselines, and retains the active release plus one
//! previous release for instant `vardr rollback`.
use crate::{
    model::{
        Deployment, Job, Target, validate_git_ref, validate_hex, validate_rel_path,
        validate_release_id,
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
    time::Duration,
};

const MAX_ARCHIVE_BYTES: u64 = 80 * 1024 * 1024;
const MAX_CONTENT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FILES: usize = 4096;
const GIT_ARCHIVE_TIMEOUT: Duration = Duration::from_secs(30);
const GIT_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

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
    /// Committed Git ref to archive (e.g. `main`). Required on first apply; remembered afterwards.
    #[arg(long = "ref")]
    pub r#ref: Option<String>,
    /// Relative file or directory path inside `--repo` to archive. Repeat for multiple subtrees.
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
    /// Refuse to apply unless the archived tree digest matches this SHA-256 hex digest.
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
}

#[derive(Clone, Debug, Serialize)]
pub struct ProjectApplyReport {
    pub project: String,
    pub dry_run: bool,
    pub results: Vec<ApplyReport>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum ApplyOutput {
    Single(Box<ApplyReport>),
    Project(ProjectApplyReport),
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

#[derive(Clone, Debug, Serialize)]
pub struct DeploymentStatus {
    pub id: String,
    pub active: String,
    pub repo: PathBuf,
    pub r#ref: String,
    pub commit: String,
    pub paths_commit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_paths_commit: Option<String>,
    pub stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commits_behind: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
struct Spec {
    repo: PathBuf,
    r#ref: String,
    paths: Vec<String>,
    cwd_subdir: Option<PathBuf>,
}

struct ArchivedFile {
    bytes: Vec<u8>,
    mode: u32,
}

struct ArchivedTree {
    files: BTreeMap<PathBuf, ArchivedFile>,
    dirs: BTreeSet<PathBuf>,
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
            !targets.is_empty(),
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
            results.push(
                apply_one(store, single)
                    .with_context(|| format!("failed to apply job {}", job.id))?,
            );
        }
        return Ok(ApplyOutput::Project(ProjectApplyReport {
            project: project.clone(),
            dry_run: options.dry_run,
            results,
        }));
    }
    Ok(ApplyOutput::Single(Box::new(apply_one(store, options)?)))
}

fn apply_one(store: &Store, options: ApplyOptions) -> Result<ApplyReport> {
    let id = options.id.as_deref().context("job ID is required")?;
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
        r#ref: git_ref,
        paths,
        cwd_subdir,
    };

    let commit = resolve_commit(&spec.repo, &spec.r#ref)?;
    let paths_commit = resolve_paths_commit(&spec.repo, &commit, &spec.paths)?;
    let tree = archive_paths(&spec.repo, &commit, &spec.paths)?;
    verify_cwd_subdir(&tree, spec.cwd_subdir.as_deref())?;

    let releases_base = store.root.join("releases").join(&job.id);
    reject_live_repo_references(&spec, &job.cwd, &releases_base, argv, env)?;

    let digest = compute_digest(&spec, &tree)?;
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

    let already_active = existing.is_some_and(|dep| {
        dep.active == release_id
            && dep.repo == spec.repo
            && dep.r#ref == spec.r#ref
            && dep.paths == spec.paths
            && dep.cwd_subdir == spec.cwd_subdir
            && dep.paths_commit == paths_commit
            && dep.digest == digest
            && job.cwd == target_cwd
            && release_dir_intact(&release_dir, &digest, spec.cwd_subdir.as_deref())
                .unwrap_or(false)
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
        });
    }

    if already_active {
        let (pruned, prune_deferred) =
            prune_releases(store, &job.id, &release_id, previous.as_deref())?;
        return Ok(ApplyReport {
            id: job.id,
            revision: job.revision,
            dry_run: false,
            changed: false,
            release_id,
            previous,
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
    publish_release(&releases_base, &release_dir, &manifest, &tree)?;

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
        deployed_at: now,
    };
    let updated = store.switch_deployment(&job.id, job.revision, target_cwd.clone(), deployment)?;
    let (pruned, prune_deferred) =
        prune_releases(store, &job.id, &release_id, previous.as_deref())?;

    Ok(ApplyReport {
        id: updated.id,
        revision: updated.revision,
        dry_run: false,
        changed: true,
        release_id,
        previous,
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
    })
}

/// Switch a deployed job back to its retained previous release without reading the source Git repo.
pub fn rollback(store: &Store, options: RollbackOptions) -> Result<RollbackReport> {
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
    let target_cwd = release_cwd(&prev_dir, manifest.cwd_subdir.as_deref());
    reject_symlinks(&target_cwd)?;
    ensure!(
        target_cwd.is_dir(),
        "previous release working directory {} is missing",
        target_cwd.display()
    );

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

    let swapped = Deployment {
        repo: manifest.repo,
        r#ref: manifest.r#ref,
        paths: manifest.paths,
        cwd_subdir: manifest.cwd_subdir,
        active: prev_id.to_owned(),
        commit: manifest.commit.clone(),
        paths_commit: manifest.paths_commit.clone(),
        digest: manifest.digest.clone(),
        previous: Some(current.active.clone()),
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

/// Read-only staleness check for one job. Never modifies the repo or auto-applies anything.
pub fn inspect_job(job: &Job) -> Option<DeploymentStatus> {
    let dep = job.deployment.as_ref()?;
    let check = (|| -> Result<(String, String, bool, Option<u64>)> {
        let latest_commit = resolve_commit(&dep.repo, &dep.r#ref)?;
        let latest_paths_commit = resolve_paths_commit(&dep.repo, &latest_commit, &dep.paths)?;
        let stale = latest_paths_commit != dep.paths_commit;
        let commits_behind = if stale {
            count_commits_behind(
                &dep.repo,
                &dep.paths_commit,
                &latest_paths_commit,
                &dep.paths,
            )?
        } else {
            Some(0)
        };
        Ok((latest_commit, latest_paths_commit, stale, commits_behind))
    })();

    Some(match check {
        Ok((latest_commit, latest_paths_commit, stale, commits_behind)) => DeploymentStatus {
            id: job.id.clone(),
            active: dep.active.clone(),
            repo: dep.repo.clone(),
            r#ref: dep.r#ref.clone(),
            commit: dep.commit.clone(),
            paths_commit: dep.paths_commit.clone(),
            latest_commit: Some(latest_commit),
            latest_paths_commit: Some(latest_paths_commit),
            stale,
            commits_behind,
            error: None,
        },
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
    })
}

/// Inspect all deployed jobs in the store.
pub fn inspect_all(store: &Store) -> Result<Vec<DeploymentStatus>> {
    let inventory = store.jobs()?;
    Ok(inventory.jobs.iter().filter_map(inspect_job).collect())
}

fn release_cwd(release_dir: &Path, cwd_subdir: Option<&Path>) -> PathBuf {
    let files = release_dir.join("files");
    match cwd_subdir {
        Some(subdir) => files.join(subdir),
        None => files,
    }
}

fn release_dir_intact(release_dir: &Path, digest: &str, cwd_subdir: Option<&Path>) -> Result<bool> {
    if !release_dir.try_exists()? {
        return Ok(false);
    }
    reject_symlinks(release_dir)?;
    let manifest_path = release_dir.join("release.json");
    if !manifest_path.try_exists()? {
        return Ok(false);
    }
    let manifest: ReleaseManifest = read_json(&manifest_path)?;
    let cwd = release_cwd(release_dir, cwd_subdir);
    reject_symlinks(&cwd)?;
    Ok(manifest.digest == digest && cwd.is_dir())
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
    let exists_as_dir = tree.dirs.contains(subdir)
        || tree
            .files
            .keys()
            .any(|file| file.parent().is_some_and(|p| p.starts_with(subdir)));
    ensure!(
        exists_as_dir,
        "--cwd-subdir {} does not exist as a directory in the archived paths",
        subdir.display()
    );
    ensure!(
        !tree.files.contains_key(subdir),
        "--cwd-subdir {} is a file, not a directory",
        subdir.display()
    );
    Ok(())
}

fn run_git(repo: &Path, args: &[String], limit: u64, timeout: Duration) -> Result<Vec<u8>> {
    let repo_str = repo
        .to_str()
        .context("Git repository path must be valid UTF-8")?;
    let mut argv = Vec::with_capacity(args.len() + 5);
    argv.push("git".into());
    argv.push("--no-optional-locks".into());
    argv.push("--literal-pathspecs".into());
    argv.push("-C".into());
    argv.push(repo_str.into());
    argv.extend(args.iter().cloned());
    let captured = process::capture_result(&argv, repo, limit, timeout)?;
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

fn resolve_commit(repo: &Path, git_ref: &str) -> Result<String> {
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
        4096,
        GIT_QUERY_TIMEOUT,
    )
    .with_context(|| format!("cannot resolve Git ref {git_ref:?} in {}", repo.display()))?;
    let sha = String::from_utf8(out)
        .context("git rev-parse returned non-UTF-8 commit SHA")?
        .trim()
        .to_owned();
    validate_hex(&sha, 40, 64, "Git commit SHA")?;
    Ok(sha)
}

fn resolve_paths_commit(repo: &Path, commit: &str, paths: &[String]) -> Result<String> {
    let mut args = vec![
        "rev-list".into(),
        "-n".into(),
        "1".into(),
        commit.into(),
        "--".into(),
    ];
    args.extend(paths.iter().cloned());
    let out = run_git(repo, &args, 4096, GIT_QUERY_TIMEOUT)?;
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
) -> Result<Option<u64>> {
    let mut args = vec![
        "rev-list".into(),
        "--count".into(),
        format!("{from_commit}..{to_commit}"),
        "--".into(),
    ];
    args.extend(paths.iter().cloned());
    let Ok(out) = run_git(repo, &args, 4096, GIT_QUERY_TIMEOUT) else {
        // Deployed commit may have been pruned after a history rewrite; still report stale.
        return Ok(None);
    };
    let count = String::from_utf8(out)
        .context("git rev-list --count returned non-UTF-8 output")?
        .trim()
        .parse::<u64>()
        .ok();
    Ok(count)
}

fn archive_paths(repo: &Path, commit: &str, paths: &[String]) -> Result<ArchivedTree> {
    let mut args = vec![
        "archive".into(),
        "--format=tar".into(),
        commit.into(),
        "--".into(),
    ];
    args.extend(paths.iter().cloned());
    let tar_bytes = run_git(repo, &args, MAX_ARCHIVE_BYTES, GIT_ARCHIVE_TIMEOUT)
        .with_context(|| format!("git archive failed for commit {commit}"))?;
    parse_tar(&tar_bytes)
}

fn parse_tar(bytes: &[u8]) -> Result<ArchivedTree> {
    ensure!(
        bytes.len() >= 512 && bytes.len().is_multiple_of(512),
        "invalid tar stream length from git archive"
    );
    let mut offset = 0usize;
    let mut files = BTreeMap::new();
    let mut dirs = BTreeSet::new();
    let mut total_bytes = 0u64;
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    let mut gnu_longname: Option<String> = None;

    while offset + 512 <= bytes.len() {
        let header = &bytes[offset..offset + 512];
        offset += 512;
        if header.iter().all(|&b| b == 0) {
            break;
        }
        verify_tar_checksum(header)?;
        let typeflag = header[156];
        let raw_mode = parse_octal(&header[100..108])?;
        let header_size = parse_tar_size(&header[124..136])?;
        let size = pax_size.take().unwrap_or(header_size);
        let size_usize = usize::try_from(size).context("tar entry size overflows usize")?;
        let padded = size_usize
            .checked_add((512 - (size_usize % 512)) % 512)
            .context("tar entry padding overflow")?;
        ensure!(
            offset + padded <= bytes.len(),
            "truncated tar entry from git archive"
        );
        let payload = &bytes[offset..offset + size_usize];
        offset += padded;

        match typeflag {
            b'g' => {
                // Global PAX header (e.g. git archive commit comment); ignore.
            }
            b'x' => {
                let (p, s) = parse_pax_records(payload)?;
                if p.is_some() {
                    pax_path = p;
                }
                if s.is_some() {
                    pax_size = s;
                }
            }
            b'L' => {
                let text = std::str::from_utf8(payload)
                    .context("non-UTF-8 GNU longname in git archive")?
                    .trim_end_matches('\0')
                    .to_owned();
                gnu_longname = Some(text);
            }
            b'5' => {
                let raw_name = entry_name(header, pax_path.take(), gnu_longname.take())?;
                let trimmed = raw_name.trim_end_matches('/');
                if !trimmed.is_empty() {
                    let path = PathBuf::from(trimmed);
                    validate_rel_path(&path)?;
                    dirs.insert(path);
                }
            }
            b'0' | 0 => {
                let raw_name = entry_name(header, pax_path.take(), gnu_longname.take())?;
                let path = PathBuf::from(&raw_name);
                validate_rel_path(&path)?;
                ensure!(
                    files.len() < MAX_FILES,
                    "deployment exceeds maximum of {MAX_FILES} files"
                );
                total_bytes = total_bytes
                    .checked_add(size)
                    .filter(|&n| n <= MAX_CONTENT_BYTES)
                    .context("deployment exceeds 64 MiB limit")?;
                let mode = if raw_mode & 0o111 != 0 { 0o500 } else { 0o400 };
                ensure!(
                    files
                        .insert(
                            path.clone(),
                            ArchivedFile {
                                bytes: payload.to_vec(),
                                mode,
                            },
                        )
                        .is_none(),
                    "duplicate file in archive: {}",
                    path.display()
                );
            }
            b'2' => {
                let raw_name = entry_name(header, pax_path.take(), gnu_longname.take())
                    .unwrap_or_else(|_| "<unknown>".into());
                bail!("symlinks are not allowed in deployments: {raw_name}");
            }
            other => {
                let raw_name = entry_name(header, pax_path.take(), gnu_longname.take())
                    .unwrap_or_else(|_| "<unknown>".into());
                bail!(
                    "unsupported tar entry type {:?} in deployment: {raw_name}",
                    other as char
                );
            }
        }
    }

    ensure!(
        !files.is_empty(),
        "selected paths matched no regular files in the commit"
    );
    for file in files.keys() {
        ensure!(
            !dirs.contains(file),
            "archive path collides with directory: {}",
            file.display()
        );
        for ancestor in file.ancestors().skip(1) {
            if !ancestor.as_os_str().is_empty() {
                ensure!(
                    !files.contains_key(ancestor),
                    "archive file {} collides with parent file {}",
                    file.display(),
                    ancestor.display()
                );
            }
        }
    }
    Ok(ArchivedTree {
        files,
        dirs,
        total_bytes,
    })
}

fn verify_tar_checksum(header: &[u8]) -> Result<()> {
    let expected = parse_octal(&header[148..156])?;
    let mut sum: u64 = 0;
    for (i, &b) in header.iter().enumerate() {
        sum += if (148..156).contains(&i) {
            b' ' as u64
        } else {
            b as u64
        };
    }
    ensure!(sum == expected, "corrupt tar header checksum");
    Ok(())
}

fn parse_octal(field: &[u8]) -> Result<u64> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let text = std::str::from_utf8(&field[..end])
        .context("non-UTF-8 tar numeric field")?
        .trim();
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).context("invalid octal value in tar header")
}

fn parse_tar_size(field: &[u8]) -> Result<u64> {
    if field[0] & 0x80 != 0 {
        // GNU base-256 big-endian encoding for large sizes.
        ensure!(
            field[0] == 0x80 && field[1..4].iter().all(|&b| b == 0),
            "negative or unsupported base-256 tar size"
        );
        let mut value = 0u64;
        for &b in &field[4..] {
            value = (value << 8) | (b as u64);
        }
        return Ok(value);
    }
    parse_octal(field)
}

fn parse_pax_records(data: &[u8]) -> Result<(Option<String>, Option<u64>)> {
    let mut path = None;
    let mut size = None;
    let mut pos = 0usize;
    while pos < data.len() {
        let rest = &data[pos..];
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .context("malformed PAX record (missing length space)")?;
        let len: usize = std::str::from_utf8(&rest[..space])
            .context("non-UTF-8 PAX record length")?
            .parse()
            .context("invalid PAX record length")?;
        ensure!(
            len > space + 2 && pos + len <= data.len() && data[pos + len - 1] == b'\n',
            "malformed PAX record framing"
        );
        let body = &data[pos + space + 1..pos + len - 1];
        if let Some(eq) = body.iter().position(|&b| b == b'=') {
            let key = &body[..eq];
            let val = &body[eq + 1..];
            if key == b"path" {
                path = Some(
                    std::str::from_utf8(val)
                        .context("non-UTF-8 PAX path")?
                        .to_owned(),
                );
            } else if key == b"size" {
                size = Some(
                    std::str::from_utf8(val)
                        .context("non-UTF-8 PAX size")?
                        .parse::<u64>()
                        .context("invalid PAX size")?,
                );
            }
        }
        pos += len;
    }
    Ok((path, size))
}

fn entry_name(
    header: &[u8],
    pax_path: Option<String>,
    gnu_longname: Option<String>,
) -> Result<String> {
    if let Some(path) = pax_path {
        return Ok(path);
    }
    if let Some(path) = gnu_longname {
        return Ok(path);
    }
    let name_bytes = &header[0..100];
    let name_end = name_bytes.iter().position(|&b| b == 0).unwrap_or(100);
    let name = std::str::from_utf8(&name_bytes[..name_end]).context("non-UTF-8 tar name")?;
    let prefix_bytes = &header[345..500];
    let prefix_end = prefix_bytes.iter().position(|&b| b == 0).unwrap_or(155);
    let prefix =
        std::str::from_utf8(&prefix_bytes[..prefix_end]).context("non-UTF-8 tar prefix")?;
    if prefix.is_empty() {
        Ok(name.to_owned())
    } else {
        Ok(format!("{prefix}/{name}"))
    }
}

fn compute_digest(spec: &Spec, tree: &ArchivedTree) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(b"vardr-git-release-v1\0");
    hash.update(serde_json::to_vec(&spec.paths)?);
    hash.update(b"\0");
    if let Some(subdir) = &spec.cwd_subdir {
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

/// Refuse to deploy when `argv` or module-search env vars still point directly at deployed
/// files inside the live source checkout, which would silently bypass the release snapshot.
fn reject_live_repo_references(
    spec: &Spec,
    current_cwd: &Path,
    releases_base: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let cwd_in_releases = current_cwd.starts_with(releases_base);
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
        if let Some(candidate) = candidate
            && let Some(rel) = path_inside_deployed_subtrees(&candidate, &spec.repo, &spec.paths)
        {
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

fn resolve_candidate(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = path.canonicalize() {
        return Some(canon);
    }
    // Fall back to canonicalizing the deepest existing ancestor + lexical cleaning.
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
    base: &Path,
    dest: &Path,
    manifest: &ReleaseManifest,
    tree: &ArchivedTree,
) -> Result<()> {
    reject_symlinks(base)?;
    fs::create_dir_all(base)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(base, fs::Permissions::from_mode(0o700))?;
    }

    if dest.try_exists()? {
        reject_symlinks(dest)?;
        let existing: ReleaseManifest = read_json(&dest.join("release.json"))
            .with_context(|| format!("existing release {} is unreadable", dest.display()))?;
        ensure!(
            existing.digest == manifest.digest
                && existing.paths_commit == manifest.paths_commit
                && existing.paths == manifest.paths
                && existing.cwd_subdir == manifest.cwd_subdir,
            "existing release {} does not match archived content",
            dest.display()
        );
        return Ok(());
    }

    let stage = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(base)?;
    let files_root = stage.path().join("files");
    fs::create_dir_all(&files_root)?;
    let mut created_dirs = BTreeSet::new();
    created_dirs.insert(files_root.clone());

    for dir in &tree.dirs {
        let full = files_root.join(dir);
        fs::create_dir_all(&full)?;
        for anc in full.ancestors().take_while(|p| p.starts_with(&files_root)) {
            created_dirs.insert(anc.to_owned());
        }
    }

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

    let stage_path = stage.keep();
    if let Err(err) = fs::rename(&stage_path, dest) {
        let _ = remove_readonly_tree(&stage_path);
        if dest.try_exists()?
            && release_dir_intact(dest, &manifest.digest, manifest.cwd_subdir.as_deref())
                .unwrap_or(false)
        {
            return Ok(());
        }
        return Err(err).with_context(|| format!("cannot publish release {}", dest.display()));
    }

    for dir in base.ancestors().take(3) {
        if let Ok(handle) = File::open(dir) {
            let _ = handle.sync_all();
        }
    }
    Ok(())
}

/// Retain only the active release and one previous release for rollback.
/// If the job is currently running, defer pruning so in-flight processes are never affected.
fn prune_releases(
    store: &Store,
    id: &str,
    active: &str,
    previous: Option<&str>,
) -> Result<(Vec<String>, bool)> {
    let base = store.root.join("releases").join(id);
    if !base.try_exists()? {
        return Ok((Vec::new(), false));
    }
    reject_symlinks(&base)?;
    let Ok(_run_lock) = store.lock(&format!("run-{id}")) else {
        return Ok((Vec::new(), true));
    };

    let mut pruned = Vec::new();
    for entry in fs::read_dir(&base)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(".staging-") || name == active || previous == Some(name.as_str()) {
            continue;
        }
        if validate_release_id(&name).is_err() {
            continue;
        }
        remove_readonly_tree(&entry.path())?;
        pruned.push(name);
    }
    pruned.sort();
    Ok((pruned, false))
}
