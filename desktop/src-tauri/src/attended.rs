//! What an unattended restart must not cut short: a message box waiting for its answer, or
//! work the user started from one. macOS shows message boxes from another process: while one
//! is open, this app is inactive and none of its windows know about it.
use std::sync::atomic::{AtomicUsize, Ordering};
use tauri::Wry;
use tauri_plugin_dialog::MessageDialogBuilder;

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

pub trait ShowAttended {
    /// Use this instead of `show`, so that no unattended restart closes the message box.
    fn show_attended(self, answered: impl FnOnce(bool) + Send + 'static);
}

impl ShowAttended for MessageDialogBuilder<Wry> {
    fn show_attended(self, answered: impl FnOnce(bool) + Send + 'static) {
        let hold = Hold::new();
        self.show(move |confirmed| {
            answered(confirmed);
            drop(hold);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restarts_wait_for_every_hold_even_across_a_handover_or_a_panic() {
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
}
