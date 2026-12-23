//! Message boxes. macOS shows them from another process: while one is open, this app is
//! inactive and none of its windows know about it, so the app has to remember them itself.
use std::sync::atomic::{AtomicUsize, Ordering};
use tauri::Wry;
use tauri_plugin_dialog::MessageDialogBuilder;

static OPEN: AtomicUsize = AtomicUsize::new(0);

pub fn any_open() -> bool {
    OPEN.load(Ordering::Relaxed) > 0
}

pub trait ShowTracked {
    /// Use this instead of `show`, so that no unattended restart closes the message box.
    fn show_tracked(self, answered: impl FnOnce(bool) + Send + 'static);
}

impl ShowTracked for MessageDialogBuilder<Wry> {
    fn show_tracked(self, answered: impl FnOnce(bool) + Send + 'static) {
        OPEN.fetch_add(1, Ordering::Relaxed);
        self.show(move |confirmed| {
            // Counted until the answer has taken effect.
            answered(confirmed);
            OPEN.fetch_sub(1, Ordering::Relaxed);
        });
    }
}
