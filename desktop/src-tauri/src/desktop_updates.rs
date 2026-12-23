use anyhow::{Context, Result};
use chrono::{Local, Utc};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_updater::UpdaterExt;
use vardr::{
    desktop_app::{self, DesktopApp},
    model::parse_time,
    store::{read_json, write_json},
    updates::UpdateState,
};

use crate::{
    Desktop, Lifecycle,
    dialogs::{self, ShowTracked},
};

#[derive(Clone, Copy, PartialEq)]
pub enum Trigger {
    /// The user chose Check for Updates.
    Menu,
    /// The open app's own clock: at most once per local date.
    Timer,
    /// The scheduler found this app older than itself.
    Scheduler,
}

pub fn check(app: AppHandle, trigger: Trigger) {
    if !crate::release_build(&app) {
        return;
    }
    let Some(state) = app.try_state::<Desktop>() else {
        return;
    };
    if state.updating.swap(true, Ordering::Relaxed) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let result = perform(&app, trigger).await;
        if let Err(error) = result
            && trigger == Trigger::Menu
        {
            app.dialog()
                .message(format!("Could not update Vardr: {error:#}"))
                .title("Vardr update")
                .show_tracked(|_| {});
        }
        if let Some(state) = app.try_state::<Desktop>() {
            state.updating.store(false, Ordering::Relaxed);
        }
    });
}

async fn perform(app: &AppHandle, trigger: Trigger) -> Result<()> {
    let manual = trigger == Trigger::Menu;
    let desktop = app.state::<Desktop>();
    let settings = desktop.store.settings()?;
    if !manual && !settings.updates.automatic {
        return Ok(());
    }
    let path = desktop.store.root.join("desktop-updates.json");
    let mut record: UpdateState = if path.exists() {
        read_json(&path)?
    } else {
        UpdateState::default()
    };
    let now = Local::now();
    if trigger == Trigger::Timer
        && (now.time() < parse_time(&settings.updates.time)?
            || record
                .last_attempt
                .is_some_and(|time| time.with_timezone(&Local).date_naive() >= now.date_naive()))
    {
        return Ok(());
    }
    record.last_attempt = Some(Utc::now());
    record.last_error = None;
    write_json(&path, &record)?;
    let result: Result<()> = async {
        let updater = app.updater_builder().timeout(std::time::Duration::from_secs(30)).build()?;
        match updater.check().await? {
            Some(update) => {
                // The bundle on disk decides: an earlier check may have updated it already,
                // and the user may have put an older copy back since.
                let executable = std::env::current_exe()?;
                if desktop_app::installed_version(&executable)?
                    < semver::Version::parse(&update.version)?
                {
                    if !manual {
                        ensure_replaceable(desktop_app::bundle(&executable)?)?;
                    }
                    // Install the app bundle for its next launch; `restart_if_unfocused` may bring it forward.
                    {
                        let mut lifecycle = desktop.lifecycle.lock().unwrap();
                        if *lifecycle == Lifecycle::Closing { return Ok(()); }
                        *lifecycle = Lifecycle::Installing;
                    }
                    let installation: Result<()> = async {
                        let bytes = update.download(|_, _| {}, || {}).await?;
                        #[cfg(target_os = "macos")]
                        crate::macos_update::verify_archive(desktop_app::bundle(&executable)?, &bytes)?;
                        update.install(bytes)?;
                        Ok(())
                    }.await;
                    *desktop.lifecycle.lock().unwrap() = Lifecycle::Ready;
                    installation?;
                    record.installed_version = Some(update.version.clone());
                }
                desktop.restart_pending.store(true, Ordering::Relaxed);
                if manual {
                    app.dialog().message(format!("Vardr {} is installed. Quit and reopen Vardr to use it. Your scheduler continues independently.", update.version)).title("Vardr updated").show_tracked(|_| {});
                }
            }
            None if manual => app.dialog().message("You have the latest version of Vardr.").title("Vardr update").show_tracked(|_| {}),
            None => {}
        }
        Ok(())
    }.await;
    if let Err(error) = &result {
        // The scheduler counts only errors from after its request, which can arrive meanwhile.
        record.last_attempt = Some(Utc::now());
        record.last_error = Some(format!("{error:#}"));
    }
    write_json(&path, &record)?;
    result
}

/// The updater asks for an administrator password when it may not replace the bundle. Only
/// an update the user asked for may do that.
fn ensure_replaceable(bundle: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let folder = bundle.parent().context("the app bundle has no folder")?;
    for path in [folder, bundle] {
        let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: `name` is NUL-terminated and outlives the call.
        if unsafe { libc::access(name.as_ptr(), libc::W_OK) } != 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!(
                    "cannot replace {} without an administrator; choose Check for Updates in Vardr",
                    bundle.display()
                )
            });
        }
    }
    Ok(())
}

/// Set when the user opens Vardr while a windowless update is running.
static OPEN_AFTER_UPDATE: AtomicBool = AtomicBool::new(false);

pub fn open_after_update() {
    OPEN_AFTER_UPDATE.store(true, Ordering::Relaxed);
}

/// Install a pending update for the scheduler, without a window, then exit.
pub fn install_and_exit(app: AppHandle) {
    // A second request must not start another installation beside this one.
    app.state::<Desktop>()
        .updating
        .store(true, Ordering::Relaxed);
    tauri::async_runtime::spawn(async move {
        let mut code = 0;
        if let Err(error) = perform(&app, Trigger::Scheduler).await {
            eprintln!("Could not update Vardr: {error:#}");
            code = 1;
        }
        if OPEN_AFTER_UPDATE.load(Ordering::Relaxed)
            && let Err(error) = relaunch(&app, true)
        {
            eprintln!("Could not reopen Vardr: {error:#}");
            code = 1;
        }
        app.exit(code);
    });
}

/// Finish an installed update by restarting an app nobody is using.
pub fn restart_if_unfocused(app: &AppHandle) -> Result<()> {
    let desktop = app.state::<Desktop>();
    if !desktop.restart_pending.load(Ordering::Relaxed)
        || !DesktopApp::load(&desktop.store)?.restart_to_update
    {
        return Ok(());
    }
    let handle = app.clone();
    app.run_on_main_thread(move || {
        if !in_background(&handle) {
            return;
        }
        let Some(window) = handle.get_webview_window("main") else {
            return;
        };
        // Only the page knows about unsaved schedule edits and open dialogs.
        let asked = window.eval_with_callback("dashboardIdle()", {
            let handle = handle.clone();
            move |idle| {
                let app = handle.clone();
                if idle == "true"
                    && let Err(error) = handle.run_on_main_thread(move || {
                        // The user may have come back while the page answered.
                        if in_background(&app)
                            && let Err(error) = relaunch(&app, false)
                        {
                            restart_failed(&app, &error);
                        }
                    })
                {
                    restart_failed(&handle, &error.into());
                }
            }
        });
        if let Err(error) = asked {
            restart_failed(&handle, &error.into());
        }
    })?;
    Ok(())
}

/// The update is installed, so report why this process is still the old one and leave the
/// restart to the user.
pub fn restart_failed(app: &AppHandle, error: &anyhow::Error) {
    let desktop = app.state::<Desktop>();
    desktop.restart_pending.store(false, Ordering::Relaxed);
    let message = format!("Installed the update, but could not restart Vardr: {error:#}");
    eprintln!("{message}");
    let path = desktop.store.root.join("desktop-updates.json");
    let recorded = read_json::<UpdateState>(&path).and_then(|mut record| {
        record.last_error = Some(message);
        write_json(&path, &record)
    });
    if let Err(error) = recorded {
        eprintln!("Could not record the failed restart: {error:#}");
    }
}

/// Whether Vardr can restart without interrupting anyone. Call on the main thread.
fn in_background(app: &AppHandle) -> bool {
    let desktop = app.state::<Desktop>();
    let ready = *desktop.lifecycle.lock().unwrap() == Lifecycle::Ready;
    ready
        && desktop.activity.load(Ordering::Relaxed) == 0
        && !desktop.changing_scheduler.load(Ordering::Relaxed)
        && !dialogs::any_open()
        && !in_focus()
}

#[cfg(target_os = "macos")]
fn in_focus() -> bool {
    let main_thread = objc2::MainThreadMarker::new().expect("focus is read on the main thread");
    objc2_app_kit::NSApplication::sharedApplication(main_thread).isActive()
}
#[cfg(not(target_os = "macos"))]
fn in_focus() -> bool {
    true
}

/// Replace this process with the installed app. Returns only on failure.
fn relaunch(app: &AppHandle, focused: bool) -> Result<()> {
    let executable = std::env::current_exe()?;
    let mut open = std::process::Command::new("/usr/bin/open");
    // A new instance: this one is still running.
    open.arg("-n");
    if !focused {
        open.arg("-g");
    }
    // LaunchServices does not pass on this process's environment.
    if let Some(home) = crate::explicit_home() {
        let mut variable = std::ffi::OsString::from("VARDR_HOME=");
        variable.push(home);
        open.arg("--env").arg(variable);
    }
    open.arg(desktop_app::bundle(&executable)?);
    if !focused {
        open.args(["--args", crate::REOPENED]);
    }
    // The successor would otherwise hand over to this process and exit.
    tauri_plugin_single_instance::destroy(app);
    let opened = open.output().context("cannot run open").and_then(|output| {
        anyhow::ensure!(
            output.status.success(),
            "open failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    });
    if let Err(error) = opened {
        if let Err(restore) = app.plugin(crate::single_instance_plugin()) {
            anyhow::bail!("{error:#}; cannot restore the single-instance check: {restore:#}");
        }
        return Err(error);
    }
    vardr::process::STOP.store(true, Ordering::Relaxed);
    app.cleanup_before_exit();
    // Not `app.exit`: the plugin's exit hook would remove the successor's socket.
    std::process::exit(0);
}
