//! The desktop app as the scheduler sees it. The app updates itself while it is open. While
//! it is closed, the scheduler asks it to install its own signed update without a window.
use crate::{
    process,
    store::{Store, read_json, write_json},
    updates::UpdateState,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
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

fn installed_version(executable: &Path) -> Result<semver::Version> {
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
    let result = process::capture(
        &[
            // The app must open the data directory this scheduler serves.
            "/usr/bin/env".into(),
            format!("VARDR_HOME={}", store.root.display()),
            executable.to_string_lossy().into_owned(),
            INSTALL_UPDATE.into(),
        ],
        &store.root,
        64 * 1024,
        INSTALL_TIMEOUT,
    );
    let deadline = Instant::now() + open_app_timeout;
    let installed = loop {
        let installed = installed_version(executable)?;
        if installed >= *current || result.is_err() || Instant::now() >= deadline {
            break installed;
        }
        thread::sleep(Duration::from_secs(1));
    };
    if installed >= *current {
        return Ok(());
    }
    let updates = store.root.join("desktop-updates.json");
    let reported = if updates.exists() {
        read_json::<UpdateState>(&updates)?.last_error
    } else {
        None
    };
    let cause = reported
        .or_else(|| result.err().map(|error| format!("{error:#}")))
        .unwrap_or_else(|| "the app reported no error".into());
    anyhow::bail!("Vardr.app is still {installed} after updating to {current}: {cause}")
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

    #[test]
    fn an_app_that_stays_outdated_is_an_error_with_its_cause() {
        let app = fixture("exit 1");
        let current = version("0.8.0");
        let failure = update(&app.store, &app.executable, &current).unwrap_err();
        assert!(
            failure.to_string().contains("still 0.7.0 after updating"),
            "{failure}"
        );
        write_json(
            &app.store.root.join("desktop-updates.json"),
            &UpdateState {
                last_error: Some("signature mismatch".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let failure = update(&app.store, &app.executable, &current).unwrap_err();
        assert!(
            failure.to_string().ends_with("signature mismatch"),
            "{failure}"
        );
        // Exiting cleanly without updating is no success either.
        let app = fixture("exit 0");
        assert!(update_within(&app.store, &app.executable, &current, Duration::ZERO).is_err());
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
