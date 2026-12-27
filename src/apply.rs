//! Publish files first, then point the existing command at them with a normal
//! revision-checked save. Even an older scheduler sees one complete version.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};
use vardr::{
    model::Target,
    store::{Store, read_json, reject_symlinks, write_json},
};

#[derive(clap::Args)]
pub struct Options {
    id: String,
    /// Script path relative to --root. Supply on first apply or to replace the file list.
    #[arg(long, conflicts_with = "restore")]
    script: Option<PathBuf>,
    /// Source tree (defaults to the job's working directory).
    #[arg(long, requires = "script")]
    root: Option<PathBuf>,
    /// Additional regular file relative to --root. Repeat for each dependency.
    #[arg(long, requires = "script")]
    include: Vec<PathBuf>,
    /// Inspect the file list and digest without publishing or changing the job.
    #[arg(long)]
    dry_run: bool,
    /// Refuse to deploy bytes different from this preview digest.
    #[arg(long)]
    expect: Option<String>,
    /// Reactivate a previously applied digest without reading the source tree.
    #[arg(long)]
    restore: Option<String>,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Recipe {
    root: PathBuf,
    script: PathBuf,
    include: Vec<PathBuf>,
}

#[derive(Serialize)]
pub struct Report {
    id: String,
    revision: u64,
    dry_run: bool,
    changed: bool,
    previous: Option<String>,
    digest: String,
    source: Recipe,
}

struct ScriptFile {
    bytes: Vec<u8>,
    mode: u32,
}

fn read_files(root: &Path, recipe: &Recipe) -> Result<BTreeMap<PathBuf, ScriptFile>> {
    let mut remaining = 64 * 1024 * 1024;
    let mut files = BTreeMap::new();
    ensure!(
        recipe.include.len() < 1024,
        "at most 1024 files per deployment"
    );
    for name in std::iter::once(&recipe.script).chain(&recipe.include) {
        ensure!(
            !name.as_os_str().is_empty()
                && name.components().all(|c| matches!(c, Component::Normal(_))),
            "expected a relative file path without traversal: {}",
            name.display()
        );
        let path = root.join(name);
        reject_symlinks(&path)?;
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "not a regular file: {}", path.display());
        let mode = if meta.permissions().mode() & 0o100 != 0 {
            0o500
        } else {
            0o400
        };
        let mut bytes = Vec::new();
        file.take(remaining + 1).read_to_end(&mut bytes)?;
        remaining = remaining
            .checked_sub(bytes.len() as u64)
            .context("deployment exceeds 64 MiB")?;
        ensure!(
            files
                .insert(name.clone(), ScriptFile { bytes, mode })
                .is_none(),
            "duplicate file: {}",
            name.display()
        );
    }
    Ok(files)
}

fn digest(recipe: &Recipe, files: &BTreeMap<PathBuf, ScriptFile>) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(recipe)?);
    for file in files.values() {
        hash.update(file.mode.to_be_bytes());
        hash.update(Sha256::digest(&file.bytes));
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn release(base: &Path, version: &str) -> Result<PathBuf> {
    ensure!(
        version.len() == 64 && version.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid deployment digest"
    );
    Ok(base.join(version))
}

fn publish(
    base: &Path,
    dest: &Path,
    recipe: &Recipe,
    files: &BTreeMap<PathBuf, ScriptFile>,
) -> Result<()> {
    reject_symlinks(base)?;
    fs::create_dir_all(base)?;
    let stage = tempfile::tempdir_in(base)?;
    let tree = stage.path().join("files");
    let mut directories = BTreeSet::new();
    for (name, data) in files {
        let path = tree.join(name);
        let parent = path.parent().context("missing file parent")?;
        fs::create_dir_all(parent)?;
        directories.extend(
            parent
                .ancestors()
                .take_while(|p| p.starts_with(&tree))
                .map(Path::to_owned),
        );
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(data.mode)
            .open(&path)?;
        file.write_all(&data.bytes)?;
        file.sync_all()?;
    }
    // Flush nested directory entries before the definition can reference them.
    for dir in directories.iter().rev() {
        File::open(dir)?.sync_all()?;
    }
    write_json(&stage.path().join("recipe.json"), recipe)?;
    fs::rename(stage.path(), dest)?;
    // The per-job directory and deployments/ may both be new.
    for dir in base.ancestors().take(3) {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

pub fn apply(store: &Store, options: Options) -> Result<Report> {
    let mut job = store.job(&options.id)?;
    job.validate()?;
    ensure!(job.id == options.id, "job ID mismatch");
    let base = store.root.join("deployments").join(&job.id);
    let Target::Command { argv, .. } = &job.target else {
        bail!("apply requires a command job");
    };
    let mut matches = argv.iter().enumerate().filter_map(|(i, arg)| {
        let path = Path::new(arg).strip_prefix(&base).ok()?;
        Some((i, path))
    });
    let active = matches.next();
    ensure!(matches.next().is_none(), "ambiguous deployed script");
    let (index, previous, recipe) = if let Some((index, path)) = active {
        let version = path
            .iter()
            .next()
            .and_then(|v| v.to_str())
            .context("invalid deployment path")?;
        let current = release(&base, version)?;
        let mut recipe: Recipe = read_json(&current.join("recipe.json"))?;
        ensure!(
            Path::new(&argv[index]) == current.join("files").join(&recipe.script),
            "deployed script mismatch"
        );
        if let Some(restore) = &options.restore {
            let prior: Recipe = read_json(&release(&base, restore)?.join("recipe.json"))?;
            ensure!(
                prior.root == recipe.root && prior.script == recipe.script,
                "different script or source root"
            );
            recipe = prior;
        }
        (index, Some(version.to_owned()), recipe)
    } else {
        ensure!(
            options.restore.is_none(),
            "job has no deployment to restore"
        );
        let script = options
            .script
            .clone()
            .context("first apply needs --script")?;
        let source_root = options.root.as_ref().unwrap_or(&job.cwd);
        let root = source_root.canonicalize()?;
        let requested = source_root.join(&script);
        let resolved = root.join(&script);
        let cwd = job.cwd.canonicalize()?;
        let mut found = argv.iter().enumerate().filter(|(index, arg)| {
            // A bare program name uses PATH, even when a namesake exists in cwd.
            if *index == 0 && !arg.contains('/') {
                return false;
            }
            job.cwd.join(arg) == requested || cwd.join(arg) == resolved
        });
        let index = found
            .next()
            .context("script must match a standalone command argument")?
            .0;
        ensure!(found.next().is_none(), "ambiguous script argument");
        (
            index,
            None,
            Recipe {
                root,
                script,
                include: vec![],
            },
        )
    };
    let mut recipe = recipe;
    if let Some(script) = options.script {
        ensure!(script == recipe.script, "cannot change the entry script");
        if let Some(root) = options.root {
            ensure!(
                root.canonicalize()? == recipe.root,
                "cannot change the source root"
            );
        }
        recipe.include = options.include;
        recipe.include.sort();
    }
    ensure!(recipe.root.is_absolute(), "invalid source root");
    let source = match &options.restore {
        Some(version) => release(&base, version)?.join("files"),
        None => recipe.root.clone(),
    };
    let files = read_files(&source, &recipe)?;
    let digest = digest(&recipe, &files)?;
    for expected in [options.expect, options.restore].into_iter().flatten() {
        ensure!(expected == digest, "deployment digest mismatch");
    }
    let dest = base.join(&digest);
    reject_symlinks(&dest)?;
    let changed = previous.as_ref() != Some(&digest);
    if dest.try_exists()? {
        let saved: Recipe = read_json(&dest.join("recipe.json"))?;
        ensure!(
            saved == recipe
                && self::digest(&saved, &read_files(&dest.join("files"), &saved)?)? == digest,
            "stored deployment is damaged"
        );
    } else if !options.dry_run {
        publish(&base, &dest, &recipe, &files)?;
    }
    if !options.dry_run {
        let path = dest.join("files").join(&recipe.script);
        job = store.switch_script(&job.id, job.revision, index, &path)?;
    }
    Ok(Report {
        id: job.id,
        revision: job.revision,
        dry_run: options.dry_run,
        changed,
        previous,
        digest,
        source: recipe,
    })
}
