mod attended;
mod desktop_updates;
#[cfg(target_os = "macos")]
mod macos_update;
mod update_timer;

use anyhow::{Context, Result};
use attended::{AlertExt, Buttons, Hold};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
};
use tauri::{
    AppHandle, Manager, RunEvent, WindowEvent,
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu},
    webview::NewWindowResponse,
};
use vardr::{
    desktop_app::{DesktopApp, INSTALL_UPDATE},
    migration, process, service,
    store::{Home, Store, resolve_home},
    ui::{Dashboard, ISSUE_TRACKER_URL},
};

#[derive(PartialEq)]
enum Lifecycle {
    Ready,
    Installing,
    Closing,
}

struct Desktop {
    store: Store,
    activity: Arc<AtomicUsize>,
    server: Mutex<Option<JoinHandle<()>>>,
    updating: AtomicBool,
    /// An update is installed, but this process still runs the previous version.
    restart_pending: AtomicBool,
    lifecycle: Mutex<Lifecycle>,
    update_stop: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl Desktop {
    fn new(store: Store) -> Self {
        Self {
            store,
            activity: Arc::default(),
            server: Mutex::new(None),
            updating: AtomicBool::new(false),
            restart_pending: AtomicBool::new(false),
            lifecycle: Mutex::new(Lifecycle::Ready),
            update_stop: Mutex::new(None),
        }
    }
}

/// Marks a launch that restarts an app nobody was using, so it must not take focus.
const REOPENED: &str = "--reopened";

fn has_argument(argument: &str) -> bool {
    std::env::args_os().any(|given| given == argument)
}

/// The restart preference's menu item, to undo a change that could not be saved.
struct RestartItem(CheckMenuItem<tauri::Wry>);

/// Set while a migration runs; quitting then could stop it between steps.
static MIGRATING: AtomicBool = AtomicBool::new(false);

fn explicit_home() -> Option<PathBuf> {
    std::env::var_os("VARDR_HOME").map(PathBuf::from)
}

fn release_build(app: &AppHandle) -> bool {
    app.config().identifier == "com.firefungames.vardr"
}

/// `None` while data from before 0.5.0 awaits migration.
fn data_directory(app: &AppHandle) -> Result<Option<PathBuf>> {
    resolve_data_directory(release_build(app), explicit_home(), || {
        Ok(app.path().app_local_data_dir()?)
    })
}

/// Production returns `None` while a migration is pending so the user can be offered
/// one. Vardr Dev refuses instead: a migration rewrites and restarts the production
/// LaunchAgent, which a development build must never touch. Nothing is written then.
fn resolve_data_directory(
    release: bool,
    explicit: Option<PathBuf>,
    development_default: impl FnOnce() -> Result<PathBuf>,
) -> Result<Option<PathBuf>> {
    let home = match explicit {
        Some(home) => Some(home),
        None if !release => Some(development_default()?),
        None => None,
    };
    let root = match resolve_home(home)? {
        Home::Ready(root) => root,
        Home::NeedsMigration { .. } if release => return Ok(None),
        Home::NeedsMigration { from, .. } => anyhow::bail!(
            "Vardr Dev cannot migrate Vardr data or finish a pending migration in {}. Open that data with the installed Vardr app, or set VARDR_HOME to an empty test directory.",
            from.display()
        ),
    };
    std::fs::create_dir_all(&root)
        .with_context(|| format!("cannot create Vardr data directory {}", root.display()))?;
    Ok(Some(root.canonicalize()?))
}

/// The app opens no window until the user has moved or declined to move the data.
fn offer_migration(app: &AppHandle) -> Result<()> {
    // `resolve_data_directory` already refuses this; a development build must never
    // reach the production scheduler through a migration.
    anyhow::ensure!(
        release_build(app),
        "Vardr Dev cannot migrate Vardr data; use the installed Vardr app"
    );
    let app = app.clone();
    app.alert("This version of Vardr moves its data and scheduler to a new signed identity. Your automations, history, schedules and settings are kept. If a scheduled job is running, Vardr asks you to try again once it finishes.\n\nmacOS will ask again for permissions such as Full Disk Access and Automation.")
        .title("Move Vardr data")
        .buttons(Buttons::OkCancelCustom("Move".into(), "Quit".into()))
        .show_attended(move |confirmed| {
            if !confirmed {
                app.exit(0);
                return;
            }
            MIGRATING.store(true, Ordering::Relaxed);
            tauri::async_runtime::spawn_blocking(move || {
                let result = helper().and_then(|path| migration::migrate(explicit_home(), &path));
                MIGRATING.store(false, Ordering::Relaxed);
                match result {
                    Ok(migrated) if !migrated.reported.is_empty() => {
                        let handle = app.clone();
                        let jobs: Vec<_> = migrated.reported.iter().map(|failure| failure.job.as_str()).collect();
                        app.alert(format!("Vardr's data moved. Before stopping, the scheduler had reported errors for {}; their last scheduled runs may not have happened. Details are kept in {}.", jobs.join(", "), migrated.home.join(migration::REPORTED).display()))
                            .title("Move Vardr data")
                            .show_attended(move |_| handle.request_restart());
                    }
                    Ok(_) => app.request_restart(),
                    Err(error) => {
                        let handle = app.clone();
                        app.alert(format!("Could not move Vardr's data: {error:#}"))
                            .title("Move Vardr data")
                            .show_attended(move |_| handle.exit(0));
                    }
                }
            });
        });
    Ok(())
}

fn helper() -> Result<PathBuf> {
    let directory = std::env::current_exe()?
        .parent()
        .context("app has no executable directory")?
        .to_owned();
    let path = directory.join("vardr");
    anyhow::ensure!(
        path.is_file(),
        "Bundled Vardr CLI is missing. Reinstall the application."
    );
    Ok(path)
}

fn menus(app: &AppHandle, preferences: &DesktopApp) -> Result<()> {
    // Development bundles must not update themselves into the production app or
    // install/remove the production LaunchAgent, even with an explicit test home.
    let release = release_build(app);
    let updates = MenuItem::with_id(app, "updates", "Check for Updates…", release, None::<&str>)?;
    let restart = CheckMenuItem::with_id(
        app,
        "restart",
        "Restart to Update When Not in Focus",
        release,
        preferences.restart_to_update,
        None::<&str>,
    )?;
    let app_menu = Submenu::with_items(
        app,
        "Vardr",
        true,
        &[
            &PredefinedMenuItem::about(app, Some("About Vardr"), None)?,
            &updates,
            &restart,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::hide(app, None)?,
            &PredefinedMenuItem::hide_others(app, None)?,
            &PredefinedMenuItem::show_all(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::quit(app, None)?,
        ],
    )?;
    let edit = Submenu::with_items(
        app,
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(app, None)?,
            &PredefinedMenuItem::redo(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::cut(app, None)?,
            &PredefinedMenuItem::copy(app, None)?,
            &PredefinedMenuItem::paste(app, None)?,
            &PredefinedMenuItem::select_all(app, None)?,
        ],
    )?;
    let start = MenuItem::with_id(
        app,
        "start",
        "Start Scheduler at Login…",
        release,
        None::<&str>,
    )?;
    let stop = MenuItem::with_id(
        app,
        "stop",
        "Stop and Remove Scheduler…",
        release,
        None::<&str>,
    )?;
    let data = MenuItem::with_id(app, "data", "Open Data Folder", true, None::<&str>)?;
    let cli = MenuItem::with_id(app, "cli", "Copy CLI Command", true, None::<&str>)?;
    let scheduler = Submenu::with_items(
        app,
        "Scheduler",
        true,
        &[
            &start,
            &stop,
            &PredefinedMenuItem::separator(app)?,
            &data,
            &cli,
        ],
    )?;
    let window = Submenu::with_items(
        app,
        "Window",
        true,
        &[
            &PredefinedMenuItem::minimize(app, None)?,
            &PredefinedMenuItem::maximize(app, None)?,
        ],
    )?;
    app.set_menu(Menu::with_items(
        app,
        &[&app_menu, &edit, &scheduler, &window],
    )?)?;
    app.manage(RestartItem(restart));
    Ok(())
}

fn menu_action(app: &AppHandle, id: &str) {
    let Some(desktop) = app.try_state::<Desktop>() else {
        return;
    };
    if id == "updates" {
        desktop_updates::check(app.clone(), desktop_updates::Trigger::Menu);
        return;
    }
    if id == "restart" {
        // macOS has already changed the check mark.
        let item = &app.state::<RestartItem>().0;
        let saved = item.is_checked().map_err(Into::into).and_then(|checked| {
            let mut preferences = DesktopApp::load(&desktop.store)?;
            preferences.restart_to_update = checked;
            preferences.save(&desktop.store)?;
            anyhow::Ok(())
        });
        if let Err(error) = saved {
            if let Ok(checked) = item.is_checked() {
                let _ = item.set_checked(!checked);
            }
            app.alert(format!("Could not save this setting: {error:#}"))
                .show_attended(|_| {});
        }
        return;
    }
    if id == "data" {
        if let Err(error) = std::process::Command::new("/usr/bin/open")
            .arg(&desktop.store.root)
            .spawn()
        {
            app.alert(format!("Could not open the data folder: {error}"))
                .show_attended(|_| {});
        }
        return;
    }
    if id == "cli" {
        let result = (|| -> Result<()> {
            use std::io::Write;
            let path = helper()?;
            // Shell single-quoting keeps spaces and user-controlled path characters literal.
            let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
            let command = format!(
                "{} --home {}",
                quote(&path.to_string_lossy()),
                quote(&desktop.store.root.to_string_lossy())
            );
            let mut child = std::process::Command::new("/usr/bin/pbcopy")
                .stdin(std::process::Stdio::piped())
                .spawn()?;
            child
                .stdin
                .take()
                .context("clipboard unavailable")?
                .write_all(command.as_bytes())?;
            anyhow::ensure!(child.wait()?.success(), "clipboard command failed");
            Ok(())
        })();
        if let Err(error) = result {
            app.alert(format!("Could not copy the CLI command: {error:#}"))
                .show_attended(|_| {});
        }
        return;
    }
    if (id != "start" && id != "stop") || !release_build(app) {
        return;
    }
    let installing = id == "start";
    let question = if installing {
        "Start Vardr’s scheduler now and at login? Enabled jobs will run even when this app is closed."
    } else {
        "Stop Vardr’s scheduler and remove its login service? Active scheduled jobs will be interrupted. Your definitions and history will be kept."
    };
    let app = app.clone();
    app.alert(question)
        .title("Vardr scheduler")
        .buttons(Buttons::OkCancel)
        .show_attended(move |confirmed| {
            if !confirmed {
                return;
            }
            let changing_scheduler = Hold::new();
            tauri::async_runtime::spawn_blocking(move || {
                let state = app.state::<Desktop>();
                let result = if installing {
                    helper().and_then(|path| service::install_from(&state.store, &path))
                } else {
                    service::remove(&state.store)
                };
                if let Err(error) = result {
                    app.alert(format!("Could not change the scheduler: {error:#}"))
                        .title("Vardr scheduler")
                        .show_attended(|_| {});
                }
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.eval("document.getElementById('refresh').click()");
                }
                drop(changing_scheduler);
            });
        });
}

/// Serve the scheduler's request to update this closed app: no window, menu or Dock icon.
fn setup_update(app: &tauri::App) -> Result<()> {
    #[cfg(target_os = "macos")]
    app.handle()
        .set_activation_policy(tauri::ActivationPolicy::Accessory)?;
    anyhow::ensure!(
        release_build(app.handle()),
        "Vardr Dev does not install updates"
    );
    let root = data_directory(app.handle())?.context("Vardr's data awaits migration")?;
    app.manage(Desktop::new(Store::open(root)?));
    desktop_updates::install_and_exit(app.handle().clone());
    Ok(())
}

fn setup_desktop(app: &mut tauri::App) -> Result<()> {
    let Some(root) = data_directory(app.handle())? else {
        return offer_migration(app.handle());
    };
    let store = Store::open(root)?;
    let dashboard = Dashboard::bind(0)?;
    let url: tauri::Url = dashboard.entry_url().parse()?;
    let origin = url.origin();
    let mut preferences = DesktopApp::load(&store)?;
    if release_build(app.handle()) {
        // Tells the scheduler which app to keep current while it is closed.
        let executable = Some(std::env::current_exe()?);
        if preferences.executable != executable {
            preferences.executable = executable;
            preferences.save(&store)?;
        }
    }
    menus(app.handle(), &preferences)?;
    // Local HTTP remains authenticated; the page receives no Tauri IPC capabilities.
    let browser_handle = app.handle().clone();
    let reopened = has_argument(REOPENED);
    let window = tauri::WebviewWindowBuilder::from_config(app, &app.config().app.windows[0])?
        .focused(!reopened)
        .on_navigation(move |target| {
            if target.origin() == origin
                || target.scheme() == "tauri"
                || target.host_str() == Some("tauri.localhost")
            {
                return true;
            }
            if target.scheme() == "t3-thread" && target.host_str() == Some("v1") {
                let _ = std::process::Command::new("/usr/bin/open")
                    .arg(target.as_str())
                    .spawn();
            }
            false
        })
        .on_new_window(move |target, _| {
            if target.as_str() == ISSUE_TRACKER_URL
                && !std::process::Command::new("/usr/bin/open")
                    .arg(ISSUE_TRACKER_URL)
                    .status()
                    .is_ok_and(|status| status.success())
            {
                browser_handle
                    .alert(format!(
                        "Could not open GitHub Issues in your browser.\n\n{ISSUE_TRACKER_URL}"
                    ))
                    .title("Vardr")
                    .show_attended(|_| {});
            }
            NewWindowResponse::Deny
        })
        .build()?;
    window.navigate(url)?;
    if !reopened {
        window.set_focus()?;
    }
    // The bound server queues the page's first request until `run` serves it. Starting
    // the thread only after every fallible step leaves no server behind on a setup error.
    let activity = dashboard.activity();
    let local = store.clone();
    let handle = app.handle().clone();
    let server = std::thread::spawn(move || {
        if let Err(error) = dashboard.run(&local) {
            handle
                .alert(format!("Vardr’s dashboard stopped: {error:#}"))
                .title("Vardr")
                .show_attended(|_| {});
        }
    });
    let (update_stop, update_shutdown) = std::sync::mpsc::channel();
    app.manage(Desktop {
        activity,
        server: Mutex::new(Some(server)),
        update_stop: Mutex::new(Some(update_stop)),
        ..Desktop::new(store)
    });
    if release_build(app.handle()) {
        let handle = app.handle().clone();
        std::thread::spawn(move || {
            update_timer::run(update_shutdown, || {
                if process::STOP.load(Ordering::Relaxed) {
                    return false;
                }
                desktop_updates::check(handle.clone(), desktop_updates::Trigger::Timer);
                if let Err(error) = desktop_updates::restart_if_unfocused(&handle) {
                    desktop_updates::restart_failed(&handle, &error);
                }
                true
            });
        });
    }
    Ok(())
}

/// A second launch hands over to this process: another opening of the app, or the
/// scheduler's request to update it.
fn single_instance_plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri_plugin_single_instance::init(|app, arguments, _| {
        if arguments.iter().any(|argument| argument == INSTALL_UPDATE) {
            desktop_updates::check(app.clone(), desktop_updates::Trigger::Scheduler);
        } else if let Some(window) = app.get_webview_window("main") {
            let _ = window.show();
            let _ = window.set_focus();
        } else {
            desktop_updates::open_after_update();
        }
    })
}

fn main() {
    // LaunchServices supplies a smaller PATH than a terminal. Include installed agent CLIs.
    let mut paths: Vec<PathBuf> =
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
    if let Some(base) = directories::BaseDirs::new() {
        for path in [
            base.home_dir().join(".local/bin"),
            base.home_dir().join(".cargo/bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ] {
            if path.is_dir() && !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    if let Ok(path) = std::env::join_paths(paths) {
        // Set only before Tauri or any Vardr threads are started.
        unsafe {
            std::env::set_var("PATH", path);
        }
    }
    let builder = tauri::Builder::default();
    // An interactive launch focuses its window itself; others must not take focus.
    #[cfg(target_os = "macos")]
    let builder = builder.activate_ignoring_other_apps(false);
    // Single-instance must be registered first so a second launch exits before other plugins run.
    let builder = builder.plugin(single_instance_plugin());
    #[cfg(not(target_os = "macos"))]
    let builder = builder.plugin(tauri_plugin_dialog::init());
    let app = builder
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            if has_argument(INSTALL_UPDATE) {
                if let Err(error) = setup_update(app) {
                    eprintln!("Could not update Vardr: {error:#}");
                    std::process::exit(1);
                }
                return Ok(());
            }
            // Tauri panics when a setup hook returns Err. On macOS that crosses
            // an Objective-C launch callback and aborts before the error is visible.
            if let Err(error) = setup_desktop(app) {
                let message = format!("Could not open Vardr: {error:#}");
                eprintln!("{message}");
                let handle = app.handle().clone();
                handle
                    .alert(message)
                    .title("Vardr could not start")
                    .buttons(Buttons::OkCustom("Quit".into()))
                    .show_attended(move |_| handle.exit(1));
            }
            Ok(())
        })
        .on_menu_event(|app, event| menu_action(app, event.id().as_ref()))
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                window.app_handle().exit(0);
            }
        })
        .build(tauri::generate_context!())
        .expect("Could not open Vardr");
    app.run(|app, event| match event {
        RunEvent::ExitRequested { api, .. } => {
            let Some(desktop) = app.try_state::<Desktop>() else {
                if MIGRATING.load(Ordering::Relaxed) {
                    api.prevent_exit();
                    app.alert("Vardr is moving its data. It quits or restarts when finished.")
                        .title("Move Vardr data")
                        .show_attended(|_| {});
                }
                return;
            };
            if app.get_webview_window("main").is_none() {
                // Updating for the scheduler: there is no one to ask, and the bundle is swapped
                // in one step, so ending early leaves a complete app.
                return;
            }
            enum ExitAction {
                Allow,
                Installing,
                ConfirmInterrupt,
            }
            let action = {
                let mut lifecycle = desktop.lifecycle.lock().unwrap();
                if *lifecycle == Lifecycle::Installing {
                    ExitAction::Installing
                } else if desktop.activity.load(Ordering::Relaxed) > 0
                    && !process::STOP.load(Ordering::Relaxed)
                {
                    ExitAction::ConfirmInterrupt
                } else {
                    *lifecycle = Lifecycle::Closing;
                    ExitAction::Allow
                }
            };
            match action {
                ExitAction::Allow => {}
                ExitAction::Installing => {
                    api.prevent_exit();
                    app.alert(
                        "An app update is being installed. Please quit once it finishes.",
                    )
                    .title("Vardr update")
                    .show_attended(|_| {});
                }
                ExitAction::ConfirmInterrupt => {
                    api.prevent_exit();
                    let handle = app.clone();
                    app.alert("A manually started job is still running. Quit and interrupt it? Scheduled jobs run independently and will continue.")
                        .title("Quit Vardr?")
                        .buttons(Buttons::OkCancel)
                        .show_attended(move |confirmed| {
                            if confirmed {
                                process::STOP.store(true, Ordering::Relaxed);
                                handle.exit(0);
                            }
                        });
                }
            }
        }
        RunEvent::Exit => {
            process::STOP.store(true, Ordering::Relaxed);
            if let Some(desktop) = app.try_state::<Desktop>() {
                drop(desktop.update_stop.lock().unwrap().take());
            }
            if let Some(server) = app.try_state::<Desktop>().and_then(|desktop| desktop.server.lock().unwrap().take()) { let _ = server.join(); }
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } if app.get_webview_window("main").is_none() => {
            desktop_updates::open_after_update();
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use vardr::store::MIGRATION_RECORD;

    const RECORD: &str = "{\"pending\":true}\n";

    fn pending_migration() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join(MIGRATION_RECORD), RECORD).unwrap();
        directory
    }

    fn entries(directory: &std::path::Path) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    fn assert_refused_untouched(result: Result<Option<PathBuf>>, directory: &std::path::Path) {
        let error = format!(
            "{:#}",
            result.expect_err("Vardr Dev must refuse a migration")
        );
        assert!(error.contains("Vardr Dev cannot migrate"), "{error}");
        assert!(error.contains(&directory.display().to_string()), "{error}");
        assert_eq!(entries(directory), [MIGRATION_RECORD]);
        assert_eq!(
            std::fs::read_to_string(directory.join(MIGRATION_RECORD)).unwrap(),
            RECORD
        );
    }

    #[test]
    fn development_refuses_pending_migration_in_explicit_home() {
        let home = pending_migration();
        let result = resolve_data_directory(false, Some(home.path().to_owned()), || {
            panic!("an explicit home replaces the development default")
        });
        assert_refused_untouched(result, home.path());
    }

    #[test]
    fn development_refuses_pending_migration_in_default_home() {
        let home = pending_migration();
        let result = resolve_data_directory(false, None, || Ok(home.path().to_owned()));
        assert_refused_untouched(result, home.path());
    }

    #[test]
    fn production_offers_pending_migration() {
        let home = pending_migration();
        let result = resolve_data_directory(true, Some(home.path().to_owned()), || {
            panic!("production has no development default")
        });
        assert_eq!(result.unwrap(), None);
        assert_eq!(entries(home.path()), [MIGRATION_RECORD]);
    }

    #[test]
    fn development_opens_ready_home() {
        let parent = tempfile::tempdir().unwrap();
        let home = parent.path().join("Vardr Dev");
        let result = resolve_data_directory(false, None, || Ok(home.clone()));
        assert_eq!(result.unwrap(), Some(home.canonicalize().unwrap()));
        assert!(home.is_dir());
    }
}
