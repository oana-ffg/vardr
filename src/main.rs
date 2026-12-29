use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::{fs, io::Read, path::PathBuf};
use vardr::{
    deploy, hosts,
    model::{Job, Schedule},
    process, runner, scheduler, service,
    store::{Home, Store, read_json, resolve_home, write_json},
    ui, updates,
};

#[derive(Parser)]
#[command(version, about = "Lightweight automations for humans and agents")]
struct Cli {
    /// Local data directory; use separate directories for isolated testing.
    #[arg(long, global = true, env = "VARDR_HOME")]
    home: Option<PathBuf>,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Commands,
}
#[derive(Subcommand)]
enum Commands {
    /// Create an empty local installation. Does not install a service or any jobs.
    Init,
    List,
    Show {
        id: String,
    },
    /// Import or update a job definition. Existing jobs require their current revision.
    Put {
        file: PathBuf,
    },
    /// Snapshot committed Git subtrees into an immutable release and switch the job's cwd to it.
    Apply(deploy::ApplyOptions),
    /// Roll a deployed job back to its retained previous release without touching the source repo.
    Rollback(deploy::RollbackOptions),
    /// Delete a job with its schedule state and run history. Refused while a run is in
    /// progress; a continuous job is paused and removed once its process stops.
    Remove {
        id: String,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    /// Run now, including when paused. A manual run does not move the schedule.
    /// Continuous jobs run only under the scheduler.
    Run {
        id: String,
    },
    History {
        id: String,
    },
    Logs {
        id: String,
        #[arg(long)]
        investigation: bool,
    },
    Schedule {
        id: String,
        #[arg(long, conflicts_with_all=["every","manual"])]
        daily: Option<String>,
        #[arg(long, requires = "daily")]
        timezone: Option<String>,
        /// Comma-separated ISO weekdays (Monday=1 … Sunday=7). Omit to keep the current list. `all` runs every day.
        #[arg(long, requires = "daily")]
        weekdays: Option<String>,
        #[arg(long, conflicts_with_all=["daily","manual","continuous"])]
        every: Option<u64>,
        #[arg(long, conflicts_with_all=["daily","every","continuous"])]
        manual: bool,
        /// Keep one process running while enabled, restarting it when it exits.
        #[arg(long, conflicts_with_all=["daily","every","manual"])]
        continuous: bool,
        /// Stop a continuous job this long from now, e.g. 90m, 12h or 7d. Omit both
        /// --for and --until to run without an end.
        #[arg(long = "for", requires = "continuous", conflicts_with = "until", value_parser = parse_duration)]
        run_for: Option<chrono::Duration>,
        /// Stop a continuous job at this RFC 3339 time, e.g. 2026-12-12T09:00:00+01:00.
        #[arg(long, requires = "continuous", value_parser = parse_until)]
        until: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// Toggle a configured investigator. Configure its target in the job definition first.
    Investigate {
        id: String,
        #[arg(long, action=clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Run the scheduler. --once dispatches due jobs and exits after they finish.
    Serve {
        #[arg(long)]
        once: bool,
    },
    /// Start the optional local dashboard. Closing it never stops the scheduler.
    Ui {
        #[arg(long, default_value_t = 7818)]
        port: u16,
    },
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    Update {
        #[arg(long)]
        install: bool,
    },
    /// Verify a downloaded release binary using Vardr's compiled signing key.
    Verify {
        binary: PathBuf,
        signature: PathBuf,
        /// Also require the authenticated signature to bind this release version.
        #[arg(long)]
        app_version: Option<String>,
    },
    Status,
    /// Move macOS data and the scheduler from before 0.5.0 to the current identity, once.
    Migrate,
    /// Handle one bounded JSON request on stdin for an SSH-connected dashboard.
    Bridge,
    /// Read-only launchd definitions and runtime snapshot (macOS).
    Discover {
        #[arg(long, default_value = "local")]
        host: String,
    },
    /// Private SSH connections for discovery and remote schedule editing.
    Hosts {
        #[command(subcommand)]
        action: HostAction,
    },
}
#[derive(Subcommand)]
enum HostAction {
    List,
    Add {
        id: String,
        #[arg(long)]
        ssh: String,
        #[arg(long, default_value = "/Applications/Vardr.app/Contents/MacOS/vardr")]
        cli: String,
        #[arg(long)]
        remote_home: Option<String>,
    },
    Remove {
        id: String,
    },
}
#[derive(Subcommand)]
enum ServiceAction {
    Plan,
    Install,
    Remove,
}

fn main() {
    let cli = Cli::parse();
    let json = cli.json;
    if let Err(e) = entry(cli) {
        if json {
            eprintln!("{}", serde_json::json!({"error":format!("{e:#}")}));
        } else {
            eprintln!("vardr: {e:#}");
        }
        std::process::exit(1);
    }
}
fn output(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
fn entry(cli: Cli) -> Result<()> {
    if let Commands::Verify {
        binary,
        signature,
        app_version,
    } = &cli.command
    {
        ensure!(
            fs::metadata(binary)?.len() <= 64 * 1024 * 1024,
            "binary exceeds update size limit"
        );
        let bytes = fs::read(binary)?;
        let signature = fs::read_to_string(signature)?;
        if let Some(expected) = app_version {
            updates::verify_version(updates::PUBLIC_KEY, &bytes, &signature, expected)?;
        } else {
            updates::verify(updates::PUBLIC_KEY, &bytes, &signature)?;
        }
        return output(&json!({"verified":true}));
    }
    if let Commands::Migrate = cli.command {
        #[cfg(target_os = "macos")]
        {
            let migrated = vardr::migration::migrate(cli.home, &std::env::current_exe()?)?;
            if !migrated.reported.is_empty() {
                eprintln!(
                    "vardr: before stopping, the scheduler had reported errors for {}; their last scheduled runs may not have happened. Details are kept in {}",
                    migrated
                        .reported
                        .iter()
                        .map(|failure| failure.job.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    migrated.home.join(vardr::migration::REPORTED).display()
                );
            }
            return output(&migrated);
        }
        #[cfg(not(target_os = "macos"))]
        bail!("only macOS installations from before 0.5.0 need migration");
    }
    let root = match resolve_home(cli.home)? {
        Home::Ready(root) => root,
        Home::NeedsMigration { from, to } if from == to => bail!(
            "migrating {} is unfinished; run `vardr migrate` again, with the same --home if any",
            to.display()
        ),
        Home::NeedsMigration { from, .. } => bail!(
            "Vardr data from before 0.5.0 is still at {}; run `vardr migrate` once to move it and its scheduler",
            from.display()
        ),
    };
    fs::create_dir_all(&root)?;
    let store = Store::open(root.canonicalize()?)?;
    process::handle_signals();
    match cli.command {
        Commands::Init => {
            let p = store.root.join("config.json");
            if !p.exists() {
                write_json(&p, &vardr::model::Settings::default())?;
            }
            output(
                &json!({"home":store.root,"service_installed":false,"settings":store.settings()?}),
            )?;
        }
        Commands::List => {
            let mut jobs = store.jobs()?;
            let statuses = deploy::inspect_jobs(&jobs.jobs);
            if cli.json {
                jobs.deployments = statuses;
                output(&jobs)?;
            } else {
                if jobs.jobs.is_empty() {
                    println!("No automations yet. Import one with `vardr put job.json`.");
                }
                for (file, error) in &jobs.errors {
                    eprintln!("{file}: {error}");
                }
                for job in jobs.jobs {
                    println!(
                        "{}  {}  {}\n  {}\n  {}",
                        if job.enabled { "enabled" } else { "paused " },
                        job.id,
                        job.name,
                        job.purpose,
                        serde_json::to_string(&job.schedule)?
                    );
                    if let Some(status) = statuses.get(&job.id) {
                        let short = &status.paths_commit[..7.min(status.paths_commit.len())];
                        if let Some(err) = &status.error {
                            println!("  deployed {short} ({}) [check error: {err}]", status.r#ref);
                        } else if status.stale {
                            let detail = match status.commits_behind {
                                Some(1) => "stale: 1 commit behind".to_owned(),
                                Some(n) => format!("stale: {n} commits behind"),
                                None => "stale: diverged".to_owned(),
                            };
                            println!("  deployed {short} ({}) [{detail}]", status.r#ref);
                        } else {
                            println!("  deployed {short} ({}) [up to date]", status.r#ref);
                        }
                    }
                }
            }
        }
        Commands::Show { id } => output(&store.job(&id)?)?,
        Commands::Put { file } => {
            let job: Job = if file.as_os_str() == "-" {
                serde_json::from_slice(&stdin_json()?).context("invalid job definition on stdin")?
            } else {
                let path = file
                    .canonicalize()
                    .with_context(|| format!("cannot read {}", file.display()))?;
                read_json(&path)
                    .with_context(|| format!("invalid job definition {}", file.display()))?
            };
            output(&store.save(job)?)?;
        }
        Commands::Apply(options) => {
            let report = deploy::apply(&store, options)?;
            let failed = report.has_failures();
            output(&report)?;
            ensure!(
                !failed,
                "one or more jobs failed during apply; see results above"
            );
        }
        Commands::Rollback(options) => output(&deploy::rollback(&store, options)?)?,
        Commands::Remove { id } => {
            vardr::supervisor::remove(&store, &id, None)?;
            output(&json!({"removed":id}))?;
        }
        Commands::Pause { id } => output(&store.update(&id, |job| {
            job.enabled = false;
            Ok(())
        })?)?,
        Commands::Resume { id } => {
            let job = store.update(&id, |job| {
                job.enabled = true;
                Ok(())
            })?;
            if let Schedule::Continuous { until: Some(until) } = job.schedule
                && until <= chrono::Utc::now()
            {
                eprintln!(
                    "vardr: {id}'s run window ended at {until}; it stays stopped until you set a new one, e.g. `vardr schedule {id} --continuous --for 7d`"
                );
            }
            output(&job)?;
        }
        Commands::Run { id } => {
            let run = runner::run(&store, &id)?;
            output(&run)?;
            ensure!(
                matches!(run.status.as_str(), "succeeded" | "dispatched"),
                "automation {}",
                run.status
            );
        }
        Commands::History { id } => output(&store.runs(&id)?)?,
        Commands::Logs { id, investigation } => {
            let text = runner::logs(&store, &id, investigation)?;
            if cli.json {
                output(&json!({"text":text}))?;
            } else {
                print!("{text}");
            }
        }
        Commands::Schedule {
            id,
            daily,
            timezone,
            weekdays,
            every,
            manual,
            continuous,
            run_for,
            until,
        } => {
            output(&store.update(&id, |job| {
                job.schedule = if let Some(time) = daily {
                    // Changing the time must not turn a weekday schedule into an every-day one.
                    let days = match weekdays.as_deref() {
                        Some(value) => parse_weekdays(value)?,
                        None => match &job.schedule {
                            Schedule::Daily { weekdays, .. } => weekdays.clone(),
                            _ => Vec::new(),
                        },
                    };
                    Schedule::Daily {
                        time,
                        timezone: timezone.context("--daily requires --timezone")?,
                        weekdays: days,
                    }
                } else if let Some(seconds) = every {
                    Schedule::Interval { seconds }
                } else if continuous {
                    let until = match run_for {
                        Some(duration) => Some(
                            chrono::Utc::now()
                                .checked_add_signed(duration)
                                .context("duration is too long")?,
                        ),
                        None => until,
                    };
                    Schedule::Continuous { until }
                } else {
                    ensure!(manual, "choose --daily, --every, --continuous, or --manual");
                    Schedule::Manual
                };
                Ok(())
            })?)?;
        }
        Commands::Investigate { id, enabled } => output(&store.update(&id, |job| {
            job.investigation
                .as_mut()
                .context("configure investigation.target with `put` first")?
                .enabled = enabled;
            Ok(())
        })?)?,
        Commands::Serve { once } => {
            let executable = std::env::current_exe()?;
            if scheduler::serve(&store, once)? {
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    let e = std::process::Command::new(executable)
                        .args(std::env::args_os().skip(1))
                        .exec();
                    return Err(e.into());
                }
            }
        }
        Commands::Ui { port } => ui::serve(&store, port)?,
        Commands::Service { action } => match action {
            ServiceAction::Plan => {
                let plan = service::plan(&store)?;
                if cli.json {
                    output(&json!({"plist":plan}))?;
                } else {
                    print!("{plan}");
                }
            }
            ServiceAction::Install => service::install(&store)?,
            ServiceAction::Remove => service::remove(&store)?,
        },
        Commands::Update { install } => {
            let _lock = store.lock("update")?;
            // A manual replacement must not race a service update. The running
            // scheduler owns this lock for its full lifetime.
            let _service = if install {
                Some(store.lock("service").context("stop the service before a manual update; it also updates automatically while idle")?)
            } else {
                None
            };
            let release = updates::check()?;
            if install && let Some(r) = &release {
                updates::install(r)?;
            }
            output(&json!({"available":release,"installed":install && release.is_some()}))?;
        }
        Commands::Status => {
            let report = vardr::heartbeat::read(&store)?;
            let state = report.current();
            let check = scheduler::overdue(&store, state.map_or(&[], |s| &s.running))?;
            let running = report.running;
            let updater = store.root.join("updates.json");
            let updates: Option<serde_json::Value> = if updater.exists() {
                Some(read_json(&updater)?)
            } else {
                None
            };
            let deployments = deploy::inspect_all(&store)?;
            let stale_deployments: Vec<_> = deployments
                .iter()
                .filter(|d| d.stale || d.error.is_some())
                .cloned()
                .collect();
            output(
                &json!({"home":store.root,"service_running":running,"service":state,"service_warning":report.warning,"overdue":check.overdue,"unchecked":check.unchecked,"deployments":deployments,"stale_deployments":stale_deployments,"updates":updates,"settings":store.settings()?}),
            )?;
        }
        Commands::Discover { host } => {
            let inventory = hosts::discover(&store, &host)?;
            if cli.json {
                output(&inventory)?;
            } else {
                println!(
                    "{} · {} · read-only launchd snapshot",
                    inventory.machine, inventory.local_time
                );
                for job in &inventory.jobs {
                    let state = if job.disabled == Some(true) {
                        "disabled"
                    } else {
                        job.state
                            .as_deref()
                            .unwrap_or(if job.loaded == Some(false) {
                                "not loaded"
                            } else {
                                "unknown"
                            })
                    };
                    println!("{}  [{}]  {}", job.label, state, job.schedule.join("; "));
                }
                for (path, error) in &inventory.errors {
                    eprintln!("{path}: {error}");
                }
            }
        }
        Commands::Hosts { action } => match action {
            HostAction::List => output(&hosts::list(&store)?)?,
            HostAction::Add {
                id,
                ssh,
                cli,
                remote_home,
            } => {
                hosts::add(
                    &store,
                    hosts::Host {
                        id,
                        ssh,
                        cli,
                        home: remote_home,
                    },
                )?;
                output(&hosts::list(&store)?)?;
            }
            HostAction::Remove { id } => {
                hosts::remove(&store, &id)?;
                output(&hosts::list(&store)?)?;
            }
        },
        Commands::Bridge => {
            let request = serde_json::from_slice(&stdin_json()?)?;
            output(&vardr::bridge::respond(&store, request))?;
        }
        Commands::Verify { .. } | Commands::Migrate => unreachable!(),
    }
    Ok(())
}

fn parse_weekdays(value: &str) -> Result<Vec<u32>> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("all") {
        return Ok(Vec::new());
    }
    let mut days = Vec::new();
    for part in value.split(',') {
        let part = part.trim();
        ensure!(
            !part.is_empty(),
            "weekdays must be 1–7 (Monday=1) separated by commas, or all"
        );
        let day: u32 = part
            .parse()
            .with_context(|| format!("invalid weekday {part:?}; use 1–7 (Monday=1) or all"))?;
        ensure!(
            (1..=7).contains(&day),
            "weekdays must be 1 (Monday) to 7 (Sunday)"
        );
        if !days.contains(&day) {
            days.push(day);
        }
    }
    ensure!(
        !days.is_empty(),
        "weekdays must be 1–7 (Monday=1) separated by commas, or all"
    );
    Ok(days)
}

/// A positive whole number with a unit: s, m, h or d.
fn parse_duration(value: &str) -> Result<chrono::Duration> {
    let usage = "use a whole number with s, m, h or d, e.g. 90m or 7d";
    let seconds = match value.chars().last() {
        Some('s') => 1,
        Some('m') => 60,
        Some('h') => 3600,
        Some('d') => 86_400,
        _ => bail!(usage),
    };
    let number: i64 = value[..value.len() - 1]
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .context(usage)?;
    number
        .checked_mul(seconds)
        .and_then(chrono::Duration::try_seconds)
        .context("duration is too long")
}

fn parse_until(value: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    let until = chrono::DateTime::parse_from_rfc3339(value)
        .context("use an RFC 3339 time with an offset, e.g. 2026-12-12T09:00:00+01:00")?
        .to_utc();
    ensure!(until > chrono::Utc::now(), "--until must be in the future");
    Ok(until)
}

fn stdin_json() -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::io::stdin().take(524_289).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 524_288, "stdin JSON exceeds size limit");
    Ok(bytes)
}
