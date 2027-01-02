//! What an unattended restart must not cut short: an alert waiting for its answer, or
//! work the user started from one.
//!
//! On macOS, alerts are presented in-process with `NSAlert` on the main `CFRunLoop`
//! outside tao's event callback (as a sheet on a visible, non-miniaturized main window,
//! or as a standalone app-modal alert when windowless or hidden). That way alerts always
//! belong to this process, close with it instead of outliving termination in
//! `UserNotificationCenter`, do not spin tao's wake-up timer, and do not deadlock
//! `NSApplication::terminate:`.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tauri::AppHandle;
#[cfg(target_os = "macos")]
use tauri::Manager;

static HELD: AtomicUsize = AtomicUsize::new(0);

pub fn in_progress() -> bool {
    HELD.load(Ordering::Relaxed) > 0
}

/// Prevents unattended restarts until dropped. To hand over without a gap, take the next
/// hold before dropping this one.
pub struct Hold(());

impl Hold {
    pub fn new() -> Self {
        HELD.fetch_add(1, Ordering::Relaxed);
        Self(())
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        HELD.fetch_sub(1, Ordering::Relaxed);
    }
}

pub enum Buttons {
    Ok,
    OkCancel,
    OkCustom(String),
    OkCancelCustom(String, String),
}

impl Buttons {
    #[cfg(any(target_os = "macos", test))]
    fn labels(&self) -> Vec<&str> {
        match self {
            Self::Ok => vec!["OK"],
            Self::OkCancel => vec!["OK", "Cancel"],
            Self::OkCustom(ok) => vec![ok.as_str()],
            Self::OkCancelCustom(ok, cancel) => vec![ok.as_str(), cancel.as_str()],
        }
    }
}

pub struct Alert {
    app: AppHandle,
    title: String,
    message: String,
    buttons: Buttons,
}

impl Alert {
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    pub fn buttons(mut self, buttons: Buttons) -> Self {
        self.buttons = buttons;
        self
    }

    /// Present the alert asynchronously while holding unattended restarts from enqueue
    /// until `answered` returns.
    pub fn show_attended(self, answered: impl FnOnce(bool) + Send + 'static) {
        let pending = PendingAnswer::new(answered);
        #[cfg(target_os = "macos")]
        show_macos(self, pending);
        #[cfg(not(target_os = "macos"))]
        show_non_macos(self, pending);
    }
}

pub trait AlertExt {
    fn alert(&self, message: impl Into<String>) -> Alert;
}

impl AlertExt for AppHandle {
    fn alert(&self, message: impl Into<String>) -> Alert {
        Alert {
            app: self.clone(),
            title: self.package_info().name.clone(),
            message: message.into(),
            buttons: Buttons::Ok,
        }
    }
}

type AnswerCallback = Box<dyn FnOnce(bool) + Send>;

#[derive(Clone)]
struct PendingAnswer(Arc<Mutex<Option<(AnswerCallback, Hold)>>>);

impl PendingAnswer {
    fn new(answered: impl FnOnce(bool) + Send + 'static) -> Self {
        Self(Arc::new(Mutex::new(Some((
            Box::new(answered),
            Hold::new(),
        )))))
    }

    fn finish(&self, confirmed: bool) {
        let taken = self.0.lock().unwrap().take();
        if let Some((answered, _hold)) = taken {
            answered(confirmed);
        }
    }
}

#[cfg(target_os = "macos")]
fn show_macos(spec: Alert, pending: PendingAnswer) {
    use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};

    let Some(main) = CFRunLoop::main() else {
        pending.finish(false);
        return;
    };
    let Some(mode) = (unsafe { kCFRunLoopDefaultMode }) else {
        pending.finish(false);
        return;
    };
    let state = Mutex::new(Some((spec, pending)));
    let block = block2::RcBlock::new(move || {
        let taken = state.lock().unwrap().take();
        if let Some((spec, pending)) = taken {
            present_macos(spec, pending);
        }
    });
    // SAFETY: `CFRunLoopPerformBlock` is thread-safe, copies `block`, and runs it on the
    // main run loop outside tao's event callback (so `runModal()` neither holds tao's
    // callback mutex across `terminate:` nor keeps tao's wake-up timer spinning). Using
    // `kCFRunLoopDefaultMode` also defers a queued modal until an active modal finishes.
    unsafe { main.perform_block(Some(mode.as_ref()), Some(&block)) };
    main.wake_up();
}

#[cfg(target_os = "macos")]
fn present_macos(spec: Alert, pending: PendingAnswer) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSAlert, NSAlertStyle, NSApplication};
    use objc2_foundation::NSString;

    let Some(mtm) = MainThreadMarker::new() else {
        pending.finish(false);
        return;
    };
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Informational);
    alert.setMessageText(&NSString::from_str(&spec.title));
    alert.setInformativeText(&NSString::from_str(&spec.message));
    let mut primary_button = None;
    for (index, label) in spec.buttons.labels().iter().enumerate() {
        let button = alert.addButtonWithTitle(&NSString::from_str(label));
        if index == 0 {
            primary_button = Some(button);
        } else if index == 1 {
            // Ensure Escape dismisses custom two-button prompts (e.g. Move / Quit) as false.
            button.setKeyEquivalent(&NSString::from_str("\u{1b}"));
        }
    }

    let ns_app = NSApplication::sharedApplication(mtm);
    if let Some(ns_window) = visible_main_window(&spec.app, &ns_app) {
        let keep_alert = std::cell::RefCell::new(Some(alert.clone()));
        let completion = block2::RcBlock::new(move |response| {
            pending.finish(confirmed_response(response));
            drop(keep_alert.borrow_mut().take());
        });
        alert.beginSheetModalForWindow_completionHandler(&ns_window, Some(&completion));
    } else {
        let _dev_control = dev_alert_control(&spec.app, primary_button);
        let response = alert.runModal();
        drop(_dev_control);
        pending.finish(confirmed_response(response));
    }
}

/// Dev-only (`Vardr Dev` with `VARDR_DEV_ALERT_CONTROL=1`) stdin hook so packaged macOS
/// startup tests can deterministically click the open alert's primary button or invoke
/// `NSApplication::terminate:` without Accessibility/Automation prompts. Never active in
/// production (`com.firefungames.vardr`) builds.
#[cfg(target_os = "macos")]
fn dev_alert_control(
    app: &AppHandle,
    primary_button: Option<objc2::rc::Retained<objc2_app_kit::NSButton>>,
) -> Option<DevButtonGuard> {
    use std::{io::BufRead, sync::Once};

    if crate::release_build(app)
        || std::env::var_os("VARDR_DEV_ALERT_CONTROL").as_deref() != Some(std::ffi::OsStr::new("1"))
    {
        return None;
    }

    static LISTENER: Once = Once::new();
    LISTENER.call_once(|| {
        std::thread::spawn(|| {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                match line.trim() {
                    "click" => run_in_common_modes(|| {
                        let button = DEV_PRIMARY_BUTTON.with(|slot| slot.borrow().clone());
                        if let Some(button) = button {
                            // SAFETY: Invoking the alert's primary button on the main thread
                            // matches clicking it in AppKit.
                            unsafe { button.performClick(None) };
                        }
                    }),
                    "terminate" => run_in_common_modes(|| {
                        if let Some(mtm) = objc2::MainThreadMarker::new() {
                            objc2_app_kit::NSApplication::sharedApplication(mtm).terminate(None);
                        }
                    }),
                    _ => {}
                }
            }
        });
    });

    DEV_PRIMARY_BUTTON.with(|slot| {
        *slot.borrow_mut() = primary_button;
    });
    Some(DevButtonGuard)
}

#[cfg(target_os = "macos")]
thread_local! {
    static DEV_PRIMARY_BUTTON: std::cell::RefCell<Option<objc2::rc::Retained<objc2_app_kit::NSButton>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(target_os = "macos")]
struct DevButtonGuard;

#[cfg(target_os = "macos")]
impl Drop for DevButtonGuard {
    fn drop(&mut self) {
        DEV_PRIMARY_BUTTON.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

#[cfg(target_os = "macos")]
fn run_in_common_modes(action: impl FnOnce() + Send + 'static) {
    use objc2_core_foundation::{CFRunLoop, kCFRunLoopCommonModes};

    let Some(main) = CFRunLoop::main() else {
        return;
    };
    let Some(mode) = (unsafe { kCFRunLoopCommonModes }) else {
        return;
    };
    let action = Mutex::new(Some(action));
    let block = block2::RcBlock::new(move || {
        if let Some(action) = action.lock().unwrap().take() {
            action();
        }
    });
    // SAFETY: `CFRunLoopPerformBlock` is thread-safe; `kCFRunLoopCommonModes` includes
    // `NSModalPanelRunLoopMode`, so the test action runs while `NSAlert::runModal()` is open.
    unsafe { main.perform_block(Some(mode.as_ref()), Some(&block)) };
    main.wake_up();
}

#[cfg(target_os = "macos")]
fn visible_main_window(
    app: &AppHandle,
    ns_app: &objc2_app_kit::NSApplication,
) -> Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    use objc2::Message;
    use objc2_app_kit::NSWindow;

    if !ns_app.isRunning() || ns_app.isHidden() {
        return None;
    }
    let window = app.get_webview_window("main")?;
    if !window.is_visible().unwrap_or(false) || window.is_minimized().unwrap_or(false) {
        return None;
    }
    let ptr = window.ns_window().ok()?;
    let ptr = std::ptr::NonNull::new(ptr.cast::<NSWindow>())?;
    // SAFETY: Tauri's `WebviewWindow::ns_window` returns a valid `NSWindow*` on macOS
    // while `window` is alive; we are on the main thread and retain it immediately.
    let ns_window = unsafe { ptr.as_ref() }.retain();
    if !ns_window.isVisible() || ns_window.isMiniaturized() {
        return None;
    }
    Some(ns_window)
}

#[cfg(target_os = "macos")]
fn confirmed_response(response: objc2_app_kit::NSModalResponse) -> bool {
    response == objc2_app_kit::NSAlertFirstButtonReturn
}

#[cfg(not(target_os = "macos"))]
fn show_non_macos(spec: Alert, pending: PendingAnswer) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};

    let buttons = match spec.buttons {
        Buttons::Ok => MessageDialogButtons::Ok,
        Buttons::OkCancel => MessageDialogButtons::OkCancel,
        Buttons::OkCustom(ok) => MessageDialogButtons::OkCustom(ok),
        Buttons::OkCancelCustom(ok, cancel) => MessageDialogButtons::OkCancelCustom(ok, cancel),
    };
    spec.app
        .dialog()
        .message(spec.message)
        .title(spec.title)
        .buttons(buttons)
        .show(move |confirmed| pending.finish(confirmed));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    static HELD_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn restarts_wait_for_every_hold_even_across_a_handover_or_a_panic() {
        let _guard = HELD_TEST_LOCK.lock().unwrap();
        let question = Hold::new();
        let work = Hold::new();
        drop(question);
        assert!(in_progress());
        let failed = std::thread::spawn(move || {
            let _work = work;
            panic!("expected by this test");
        });
        assert!(failed.join().is_err());
        assert!(!in_progress());
    }

    #[test]
    fn pending_answer_holds_until_callback_returns_and_runs_once() {
        let _guard = HELD_TEST_LOCK.lock().unwrap();
        let seen_during = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));
        let pending = PendingAnswer::new({
            let seen_during = seen_during.clone();
            let count = count.clone();
            move |confirmed| {
                assert!(confirmed);
                seen_during.store(in_progress(), Ordering::Relaxed);
                count.fetch_add(1, Ordering::Relaxed);
            }
        });
        assert!(in_progress());
        pending.finish(true);
        assert!(seen_during.load(Ordering::Relaxed));
        assert!(!in_progress());
        assert_eq!(count.load(Ordering::Relaxed), 1);
        pending.finish(false);
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn pending_answer_releases_hold_on_drop_or_panic() {
        let _guard = HELD_TEST_LOCK.lock().unwrap();
        assert!(!in_progress());
        let dropped = PendingAnswer::new(|_| panic!("should not run when dropped"));
        assert!(in_progress());
        drop(dropped);
        assert!(!in_progress());

        let panicking = PendingAnswer::new(|_| panic!("expected by this test"));
        assert!(in_progress());
        assert!(
            std::thread::spawn(move || panicking.finish(false))
                .join()
                .is_err()
        );
        assert!(!in_progress());
    }

    #[test]
    fn button_labels_preserve_primary_first_order() {
        assert_eq!(Buttons::Ok.labels(), ["OK"]);
        assert_eq!(Buttons::OkCancel.labels(), ["OK", "Cancel"]);
        assert_eq!(Buttons::OkCustom("Quit".into()).labels(), ["Quit"]);
        assert_eq!(
            Buttons::OkCancelCustom("Move".into(), "Quit".into()).labels(),
            ["Move", "Quit"]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_confirmation_fails_closed_for_non_primary_responses() {
        use objc2_app_kit::{
            NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSModalResponseAbort,
            NSModalResponseStop,
        };
        assert!(confirmed_response(NSAlertFirstButtonReturn));
        assert!(!confirmed_response(NSAlertSecondButtonReturn));
        assert!(!confirmed_response(NSModalResponseAbort));
        assert!(!confirmed_response(NSModalResponseStop));
        assert!(!confirmed_response(0));
    }
}
