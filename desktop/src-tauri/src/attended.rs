//! What an unattended restart must not cut short: an alert waiting for its answer, or
//! work the user started from one.
//!
//! On macOS, alerts are presented in-process with `NSAlert` (as a sheet on a visible,
//! non-miniaturized main window, or as a standalone app-modal alert when windowless or
//! hidden) so they always belong to this process and close with it instead of outliving
//! termination in `UserNotificationCenter`.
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
    let app = spec.app.clone();
    // Dispatch through the async runtime first so `run_on_main_thread` always queues onto
    // tao's event loop instead of running inline inside `setup` or an event handler.
    tauri::async_runtime::spawn(async move {
        let on_main = pending.clone();
        if app
            .run_on_main_thread(move || present_macos(spec, on_main))
            .is_err()
        {
            pending.finish(false);
        }
    });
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
    let labels = spec.buttons.labels();
    for (index, label) in labels.iter().enumerate() {
        let button = alert.addButtonWithTitle(&NSString::from_str(label));
        if index == 1 {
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
        let response = alert.runModal();
        pending.finish(confirmed_response(response));
    }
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
