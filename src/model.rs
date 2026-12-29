use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, Days, LocalResult, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Schedule {
    Manual,
    Interval {
        seconds: u64,
    },
    Daily {
        time: String,
        timezone: String,
        /// ISO weekdays: Monday=1, Sunday=7; an empty list means every day.
        #[serde(default)]
        weekdays: Vec<u32>,
    },
    /// One supervised process, kept running while the job is enabled and restarted
    /// when it exits. With `until`, it is stopped at that instant and not restarted.
    Continuous {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<DateTime<Utc>>,
    },
}

impl Schedule {
    pub fn validate(&self) -> Result<()> {
        match self {
            // A past `until` stays valid: an ended run window is a normal state.
            Self::Manual | Self::Continuous { .. } => (),
            Self::Interval { seconds } => ensure!(
                (10..=31_536_000).contains(seconds),
                "interval must be 10 seconds to one year"
            ),
            Self::Daily {
                time,
                timezone,
                weekdays,
            } => {
                parse_time(time)?;
                timezone.parse::<Tz>()?;
                ensure!(
                    weekdays.iter().all(|d| (1..=7).contains(d)),
                    "weekdays must be 1 (Monday) to 7 (Sunday)"
                );
            }
        }
        Ok(())
    }

    /// Latest occurrence since the watermark. Coalesces missed runs instead of replaying a backlog.
    pub fn due(
        &self,
        watermark: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        if now <= watermark {
            return Ok(None);
        }
        Ok(match self {
            // Continuous jobs are supervised, never dispatched as occurrences.
            Self::Manual | Self::Continuous { .. } => None,
            Self::Interval { seconds } => {
                let elapsed = (now - watermark).num_seconds();
                let n = elapsed / *seconds as i64;
                (n > 0).then(|| watermark + chrono::Duration::seconds(n * *seconds as i64))
            }
            Self::Daily {
                time,
                timezone,
                weekdays,
            } => {
                let tz: Tz = timezone.parse()?;
                let day = now.with_timezone(&tz).date_naive();
                let clock = parse_time(time)?;
                let mut latest = None;
                // Two weeks: a weekly slot can fall in a skipped spring-forward hour,
                // which leaves the one before it as the latest.
                for ago in 0..=14 {
                    let date = day.checked_sub_days(Days::new(ago)).unwrap();
                    if !weekdays.is_empty()
                        && !weekdays.contains(&date.weekday().number_from_monday())
                    {
                        continue;
                    }
                    let slot = match tz.from_local_datetime(&date.and_time(clock)) {
                        LocalResult::Single(x) => x,
                        // Run once at the earlier occurrence during a fall-back hour.
                        LocalResult::Ambiguous(a, b) => a.min(b),
                        LocalResult::None => continue,
                    }
                    .with_timezone(&Utc);
                    if slot <= now && slot > watermark {
                        latest = Some(slot);
                        break;
                    }
                }
                latest
            }
        })
    }
}

impl Schedule {
    pub fn is_continuous(&self) -> bool {
        matches!(self, Self::Continuous { .. })
    }
}

pub fn parse_time(value: &str) -> Result<NaiveTime> {
    let time = NaiveTime::parse_from_str(value, "%H:%M")?;
    ensure!(
        time.format("%H:%M").to_string() == value,
        "time must use HH:MM"
    );
    Ok(time)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    Command {
        argv: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    Codex {
        #[serde(default)]
        model: Option<String>,
    },
    Claude {
        #[serde(default)]
        model: Option<String>,
    },
    T3 {
        endpoint: String,
        #[serde(default)]
        authorization_env: Option<String>,
        #[serde(default)]
        authorization_gopass: Option<String>,
        project_id: String,
        #[serde(default)]
        model_selection: Option<serde_json::Value>,
    },
}

impl Target {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Command { argv, env } => {
                ensure!(
                    !argv.is_empty() && !argv[0].is_empty(),
                    "command argv needs an executable"
                );
                ensure!(
                    env.iter().all(|(key, value)| !key.is_empty()
                        && !key.contains(['=', '\0'])
                        && !value.contains('\0')),
                    "invalid command environment"
                );
            }
            Self::T3 {
                endpoint,
                authorization_env,
                authorization_gopass,
                project_id,
                ..
            } => {
                let url = reqwest::Url::parse(endpoint)?;
                ensure!(
                    url.username().is_empty() && url.password().is_none(),
                    "T3 credentials belong in a secret reference"
                );
                ensure!(
                    url.scheme() == "https"
                        || (url.scheme() == "http"
                            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))),
                    "T3 requires HTTPS or loopback HTTP"
                );
                ensure!(
                    authorization_env.is_some() != authorization_gopass.is_some(),
                    "T3 requires exactly one of authorization_env or authorization_gopass"
                );
                ensure!(!project_id.is_empty(), "T3 project ID is required");
                if let Some(name) = authorization_env {
                    ensure!(
                        !name.is_empty() && !name.contains('='),
                        "invalid authorization environment name"
                    );
                }
                if let Some(key) = authorization_gopass {
                    ensure!(
                        !key.is_empty() && !key.starts_with('-'),
                        "invalid gopass reference"
                    );
                }
            }
            _ => (),
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Investigation {
    #[serde(default)]
    pub enabled: bool,
    pub target: Target,
    #[serde(default = "cooldown")]
    pub cooldown_seconds: u64,
    #[serde(default = "investigation_timeout")]
    pub timeout_seconds: u64,
}
fn cooldown() -> u64 {
    3600
}
fn investigation_timeout() -> u64 {
    600
}
fn timeout() -> u64 {
    3600
}
fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub purpose: String,
    #[serde(default)]
    pub project: String,
    /// Descriptive machine label. Each installation owns only its local jobs.
    #[serde(default)]
    pub machine: String,
    pub cwd: PathBuf,
    pub target: Target,
    #[serde(default)]
    pub prompt: String,
    pub schedule: Schedule,
    #[serde(default = "enabled")]
    pub enabled: bool,
    /// Occurrence-based schedules only; continuous jobs have no occurrences.
    #[serde(default)]
    pub catch_up: bool,
    /// One invocation's limit. A continuous process has none: it runs until it is
    /// stopped or its schedule's `until` passes.
    #[serde(default = "timeout")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub investigation: Option<Investigation>,
    /// Deployed snapshot of committed Git subtrees managed by `vardr apply`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<Deployment>,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

/// Metadata for a job running from an immutable Git subtree release managed by `vardr apply`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Deployment {
    /// Canonical absolute path to the source Git repository root.
    pub repo: PathBuf,
    /// Git ref to snapshot on explicit `vardr apply` (e.g. `main`).
    pub r#ref: String,
    /// Normalized relative file or directory paths extracted via `git archive`.
    pub paths: Vec<String>,
    /// Optional relative subdirectory inside the extracted release used as `cwd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd_subdir: Option<PathBuf>,
    /// Currently active release directory ID under `releases/<job-id>/`.
    pub active: String,
    /// Full Git commit SHA of `ref` when `active` was deployed.
    pub commit: String,
    /// Latest Git commit SHA touching `paths` at `commit`; used for path-scoped staleness.
    pub paths_commit: String,
    /// SHA-256 hex digest of the deployment spec and extracted files.
    pub digest: String,
    /// Previous release directory ID retained for `vardr rollback`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
    /// Original working directory before the job was first deployed, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_cwd: Option<PathBuf>,
    /// Timestamp when the active release was deployed or restored.
    pub deployed_at: DateTime<Utc>,
}

/// Read-only staleness report for one deployed job.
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

pub fn validate_git_ref(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 256
            && !value.starts_with('-')
            && !value.starts_with('/')
            && !value.ends_with('/')
            && !value.contains("..")
            && !value.contains("@{")
            && !value.contains('\\')
            && value.bytes().all(|b| b > 0x20
                && b < 0x7f
                && !matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[')),
        "invalid Git ref: {value:?}"
    );
    Ok(())
}

pub fn validate_rel_path(path: &Path) -> Result<()> {
    let raw = path.to_str().context("path must be valid UTF-8")?;
    ensure!(
        !raw.is_empty()
            && !raw.starts_with('-')
            && !raw.starts_with(':')
            && !raw.contains('\0')
            && path.components().all(|c| matches!(c, Component::Normal(_))),
        "expected a relative path without traversal: {}",
        path.display()
    );
    Ok(())
}

pub fn validate_hex(value: &str, min_len: usize, max_len: usize, label: &str) -> Result<()> {
    ensure!(
        (min_len..=max_len).contains(&value.len())
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid {label}"
    );
    Ok(())
}

pub fn validate_release_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 80
            && !id.starts_with('-')
            && !id.ends_with('-')
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-'),
        "invalid release ID: {id:?}"
    );
    Ok(())
}

impl Deployment {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.repo.is_absolute(), "deployment repo must be absolute");
        validate_git_ref(&self.r#ref)?;
        ensure!(
            !self.paths.is_empty() && self.paths.len() <= 256,
            "deployment requires 1–256 relative paths"
        );
        for path in &self.paths {
            validate_rel_path(Path::new(path))?;
        }
        if let Some(subdir) = &self.cwd_subdir {
            validate_rel_path(subdir)?;
        }
        validate_release_id(&self.active)?;
        validate_hex(&self.commit, 40, 64, "deployment commit SHA")?;
        validate_hex(&self.paths_commit, 40, 64, "deployment paths_commit SHA")?;
        validate_hex(&self.digest, 64, 64, "deployment digest")?;
        if let Some(previous) = &self.previous {
            validate_release_id(previous)?;
            ensure!(
                previous != &self.active,
                "previous release must differ from active release"
            );
        }
        if let Some(orig) = &self.original_cwd {
            ensure!(
                orig.is_absolute(),
                "deployment original_cwd must be absolute"
            );
        }
        Ok(())
    }
}

impl Job {
    /// Whether the scheduler keeps this job's process running at `now`.
    pub fn supervised_at(&self, now: DateTime<Utc>) -> bool {
        self.enabled
            && matches!(self.schedule, Schedule::Continuous { until } if until.is_none_or(|until| now < until))
    }
}

pub fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 80
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "ID must be 1–80 lowercase letters, digits, or hyphens"
    );
    Ok(())
}

impl Job {
    pub fn validate(&self) -> Result<()> {
        validate_id(&self.id)?;
        ensure!(self.id.len() <= 64, "job IDs must be at most 64 characters");
        ensure!(
            !self.name.trim().is_empty() && !self.purpose.trim().is_empty(),
            "name and purpose are required"
        );
        ensure!(self.cwd.is_absolute(), "working directory must be absolute");
        ensure!(
            (1..=604800).contains(&self.timeout_seconds),
            "timeout must be 1 second to seven days"
        );
        self.schedule.validate()?;
        self.target.validate()?;
        ensure!(
            !self.schedule.is_continuous() || matches!(self.target, Target::Command { .. }),
            "continuous jobs need a command target; agent and T3 targets run once per invocation"
        );
        if !matches!(self.target, Target::Command { .. }) {
            ensure!(
                !self.prompt.trim().is_empty(),
                "agent jobs require a prompt"
            );
        }
        if let Some(i) = &self.investigation {
            i.target.validate()?;
            ensure!(
                i.cooldown_seconds <= 31_536_000,
                "investigation cooldown must not exceed one year"
            );
            ensure!(
                (1..=86400).contains(&i.timeout_seconds),
                "investigation timeout must be 1 second to one day"
            );
        }
        if let Some(d) = &self.deployment {
            ensure!(
                matches!(self.target, Target::Command { .. }),
                "deployments require a command job"
            );
            d.validate()?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub max_concurrency: usize,
    pub retained_runs: usize,
    pub log_limit_bytes: u64,
    pub updates: UpdateSettings,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            max_concurrency: 1,
            retained_runs: 30,
            log_limit_bytes: 1_048_576,
            updates: UpdateSettings::default(),
        }
    }
}
impl Settings {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=16).contains(&self.max_concurrency),
            "max_concurrency must be 1–16"
        );
        ensure!(
            (1..=1000).contains(&self.retained_runs),
            "retained_runs must be 1–1000"
        );
        ensure!(
            (4096..=16_777_216).contains(&self.log_limit_bytes),
            "log limit must be 4 KiB–16 MiB"
        );
        parse_time(&self.updates.time)?;
        Ok(())
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateSettings {
    pub automatic: bool,
    pub time: String,
}
impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            automatic: true,
            time: "00:00".into(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Run {
    pub id: String,
    pub job_id: String,
    pub job_revision: u64,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub status: String,
    pub error: Option<String>,
    pub investigation: Option<Box<Outcome>>,
    pub remote: Option<serde_json::Value>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Outcome {
    pub status: String,
    pub error: Option<String>,
    pub remote: Option<serde_json::Value>,
}
impl Outcome {
    pub fn success() -> Self {
        Self {
            status: "succeeded".into(),
            error: None,
            remote: None,
        }
    }
    pub fn failed(error: impl ToString) -> Self {
        Self {
            status: "failed".into(),
            error: Some(error.to_string()),
            remote: None,
        }
    }
    /// A supervised process that Vardr ended deliberately; `reason` says why.
    pub fn stopped(reason: impl ToString) -> Self {
        Self {
            status: "stopped".into(),
            error: Some(reason.to_string()),
            remote: None,
        }
    }
}
#[derive(Default, Deserialize, Serialize)]
pub struct RuntimeState {
    pub watermark: Option<DateTime<Utc>>,
    pub last_investigation: Option<DateTime<Utc>>,
    /// A continuous job's running process, recorded while it runs so that a
    /// scheduler killed without cleanup can stop it after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervised: Option<SupervisedProcess>,
}
/// Identifies one process group leader across PID reuse and reboots. Vardr
/// signals a recorded group only while a live process still matches all of it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SupervisedProcess {
    /// Also the process group ID: Vardr starts each command in its own group.
    pub pid: u32,
    /// The kernel's record of when the process started: microseconds since the
    /// Unix epoch on macOS, clock ticks since boot on Linux.
    pub start_time: u64,
    /// Linux only: distinguishes boots, since its start time restarts at zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
}
#[derive(Default, Deserialize, Serialize)]
pub struct ServiceState {
    pub updated_at: Option<DateTime<Utc>>,
    pub pid: u32,
    pub running: Vec<String>,
    pub errors: BTreeMap<String, String>,
}

#[derive(Default, Serialize)]
pub struct JobInventory {
    pub jobs: Vec<Job>,
    pub errors: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub deployments: BTreeMap<String, DeploymentStatus>,
}
