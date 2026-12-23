//! The desktop app as the scheduler sees it. The app updates itself while it is open. While
//! it is closed, the scheduler asks it to install its own signed update without a window.
use crate::{
    store::{Store, read_json, write_json},
    updates::UpdateState,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Start the desktop executable with this to install a pending update and exit.
pub const INSTALL_UPDATE: &str = "--install-update";
const INSTALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// An app that is already open receives the request and installs it itself.
const OPEN_APP_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// `desktop.json`. Only the desktop app writes it. It is separate from `config.json`
/// because the app and the scheduler can briefly run different versions.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct DesktopApp {
    /// The installed app's executable, recorded at launch.
    pub executable: Option<PathBuf>,
    /// Restart the open app to finish an update once it is not in focus.
    pub restart_to_update: bool,
}

impl Default for DesktopApp {
    fn default() -> Self {
        Self {
            executable: None,
            restart_to_update: true,
        }
    }
}

impl DesktopApp {
    pub fn load(store: &Store) -> Result<Self> {
        let path = store.root.join("desktop.json");
        if path.exists() {
            read_json(&path)
        } else {
            Ok(Self::default())
        }
    }

    pub fn save(&self, store: &Store) -> Result<()> {
        write_json(&store.root.join("desktop.json"), self)
    }
}

/// The app bundle that contains `executable`.
pub fn bundle(executable: &Path) -> Result<&Path> {
    executable
        .ancestors()
        .find(|path| path.extension().is_some_and(|extension| extension == "app"))
        .context("installed app bundle not found")
}

pub fn installed_version(executable: &Path) -> Result<semver::Version> {
    #[derive(Deserialize)]
    struct Info {
        #[serde(rename = "CFBundleShortVersionString")]
        version: String,
    }
    let path = bundle(executable)?.join("Contents/Info.plist");
    let info: Info =
        plist::from_file(&path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(semver::Version::parse(&info.version)?)
}

/// The installed app's executable, if the app is older than `current`. The scheduler and the
/// app are released together, so an up-to-date scheduler needs no request to know this.
pub(crate) fn outdated(store: &Store, current: &semver::Version) -> Result<Option<PathBuf>> {
    if !store.settings()?.updates.automatic {
        return Ok(None);
    }
    let Some(executable) = DesktopApp::load(store)?.executable else {
        return Ok(None);
    };
    // A removed or moved app records its new place when it is next opened.
    if !executable.exists() {
        return Ok(None);
    }
    Ok((installed_version(&executable)? < *current).then_some(executable))
}

/// Have the outdated app update itself, and confirm that it did. Blocks until then.
pub(crate) fn update(store: &Store, executable: &Path, current: &semver::Version) -> Result<()> {
    update_within(store, executable, current, OPEN_APP_TIMEOUT)
}

fn update_within(
    store: &Store,
    executable: &Path,
    current: &semver::Version,
    open_app_timeout: Duration,
) -> Result<()> {
    let started = Utc::now();
    let log = store.root.join("desktop-update.log");
    let status = run_updater(store, executable, &log)?;
    let deadline = Instant::now() + open_app_timeout;
    let (installed, reported) = loop {
        // Unreadable for an instant where the file system cannot swap bundles atomically.
        let installed = installed_version(executable);
        if installed.as_ref().is_ok_and(|version| version >= current) {
            return Ok(());
        }
        let reported = reported_error(store, started)?;
        if reported.is_some() || !status.success() || Instant::now() >= deadline {
            break (installed?, reported);
        }
        thread::sleep(Duration::from_secs(1));
    };
    let cause = match reported {
        Some(error) => error,
        None => match fs::read_to_string(&log)?.trim() {
            "" => format!("the app reported no error ({status})"),
            printed => printed.to_owned(),
        },
    };
    anyhow::bail!("Vardr.app is still {installed} after updating to {current}: {cause}")
}

/// Start the app to update itself, and wait for it. It writes to a file and has its own
/// process group, so it finishes replacing the bundle even if this scheduler stops.
fn run_updater(store: &Store, executable: &Path, log: &Path) -> Result<ExitStatus> {
    let output = File::create(log).with_context(|| format!("cannot write {}", log.display()))?;
    let mut updater = Command::new(executable)
        .arg(INSTALL_UPDATE)
        // The app must open the data directory this scheduler serves.
        .env("VARDR_HOME", &store.root)
        .current_dir(&store.root)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output)
        .process_group(0)
        .spawn()
        .with_context(|| format!("cannot start {}", executable.display()))?;
    wait_for(&mut updater, INSTALL_TIMEOUT)
}

fn wait_for(updater: &mut Child, timeout: Duration) -> Result<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = updater.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            updater.kill()?;
            updater.wait()?;
            anyhow::bail!(
                "Vardr.app did not finish updating within {} seconds",
                timeout.as_secs()
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// The error the app recorded for an update attempt made since `started`.
fn reported_error(store: &Store, started: DateTime<Utc>) -> Result<Option<String>> {
    let path = store.root.join("desktop-updates.json");
    if !path.exists() {
        return Ok(None);
    }
    let record: UpdateState = read_json(&path)?;
    Ok(record.last_error.filter(|_| {
        record
            .last_attempt
            .is_some_and(|attempt| attempt >= started)
    }))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    struct Fixture {
        _temp: tempfile::TempDir,
        store: Store,
        executable: PathBuf,
    }

    fn info(version: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleShortVersionString</key><string>{version}</string></dict></plist>"#
        )
    }

    /// An installed 0.7.0 app whose executable runs `script`.
    fn fixture(script: &str) -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = Store::open(root.join("data")).unwrap();
        let contents = root.join("Vardr.app/Contents");
        fs::create_dir_all(contents.join("MacOS")).unwrap();
        fs::write(contents.join("Info.plist"), info("0.7.0")).unwrap();
        fs::write(contents.join("next.plist"), info("0.8.0")).unwrap();
        let executable = contents.join("MacOS/vardr-desktop");
        fs::write(
            &executable,
            format!("#!/bin/sh\ncd '{}'\n{script}\n", contents.display()),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        DesktopApp {
            executable: Some(executable.clone()),
            ..Default::default()
        }
        .save(&store)
        .unwrap();
        Fixture {
            _temp: temp,
            store,
            executable,
        }
    }

    fn version(text: &str) -> semver::Version {
        semver::Version::parse(text).unwrap()
    }

    #[test]
    fn a_closed_outdated_app_updates_itself_when_asked() {
        let app = fixture(
            "[ \"$1 $VARDR_HOME\" = \"--install-update $(cd ../../data && pwd)\" ] && mv next.plist Info.plist",
        );
        let current = version("0.8.0");
        let outdated_app = outdated(&app.store, &current).unwrap().unwrap();
        assert_eq!(outdated_app, app.executable);
        update(&app.store, &outdated_app, &current).unwrap();
        assert_eq!(outdated(&app.store, &current).unwrap(), None);
    }

    /// A script that records `error` for an update attempt, as the app does.
    fn record(error: &str, attempt: DateTime<Utc>) -> String {
        let state = UpdateState {
            last_attempt: Some(attempt),
            last_error: Some(error.into()),
            ..Default::default()
        };
        format!(
            "echo '{}' > \"$VARDR_HOME/desktop-updates.json\"",
            serde_json::to_string(&state).unwrap()
        )
    }

    #[test]
    fn an_app_that_stays_outdated_is_an_error_with_its_cause() {
        let current = version("0.8.0");
        let failure = |script: &str, timeout: Duration| {
            let app = fixture(script);
            update_within(&app.store, &app.executable, &current, timeout)
                .unwrap_err()
                .to_string()
        };
        let failed = failure("exit 1", OPEN_APP_TIMEOUT);
        assert!(failed.contains("still 0.7.0 after updating"), "{failed}");
        // Nothing recorded: what the app printed.
        let failed = failure("echo 'data awaits migration' >&2; exit 1", OPEN_APP_TIMEOUT);
        assert!(failed.ends_with("data awaits migration"), "{failed}");
        // An open app takes the request and exits this process cleanly, then records its
        // failure. That ends the wait.
        let later = Utc::now() + chrono::Duration::days(1);
        let failed = failure(&record("signature mismatch", later), OPEN_APP_TIMEOUT);
        assert!(failed.ends_with("signature mismatch"), "{failed}");
        // An earlier attempt's error does not explain this one.
        let earlier = Utc::now() - chrono::Duration::days(1);
        let failed = failure(&record("old failure", earlier), Duration::ZERO);
        assert!(!failed.contains("old failure"), "{failed}");
    }

    #[test]
    fn a_hung_update_is_stopped() {
        let mut hung = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let failure = wait_for(&mut hung, Duration::ZERO).unwrap_err();
        assert!(failure.to_string().contains("did not finish"), "{failure}");
        assert!(hung.try_wait().unwrap().is_some());
    }

    #[test]
    fn current_missing_unknown_and_disabled_apps_are_left_alone() {
        let app = fixture("exit 1");
        assert_eq!(outdated(&app.store, &version("0.7.0")).unwrap(), None);
        let current = version("0.8.0");
        let mut settings = crate::model::Settings::default();
        settings.updates.automatic = false;
        write_json(&app.store.root.join("config.json"), &settings).unwrap();
        assert_eq!(outdated(&app.store, &current).unwrap(), None);
        settings.updates.automatic = true;
        write_json(&app.store.root.join("config.json"), &settings).unwrap();
        assert!(outdated(&app.store, &current).unwrap().is_some());
        fs::remove_file(&app.executable).unwrap();
        assert_eq!(outdated(&app.store, &current).unwrap(), None);
        fs::remove_file(app.store.root.join("desktop.json")).unwrap();
        assert_eq!(outdated(&app.store, &current).unwrap(), None);
    }
}
