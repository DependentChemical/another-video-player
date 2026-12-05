//! Turns an unrecoverable error or a panic into a logged exception and a modal.
//!
//! # Layer 3 of the isolation ladder
//!
//! This is part of the composition root: it is the one place allowed to know
//! about both the logger and the window. Every other crate reports failures
//! through its own `Result` type; this module is the last resort that catches
//! what those types cannot, so the player never dies in silence and never
//! hangs without telling the user what happened.
//!
//! A fatal exception is written to the log with a backtrace and shown in a
//! modal that carries a single confirm button. Confirming closes the program.

use std::backtrace::Backtrace;
use std::sync::{Mutex, OnceLock};

use slint::ComponentHandle;
use ui_kit::MainWindow;

/// The window the fatal modal is drawn on, kept as a thread safe weak handle.
static WINDOW: OnceLock<slint::Weak<MainWindow>> = OnceLock::new();

/// The last fatal exception, kept until the window has shown it.
///
/// A panic on the event loop thread unwinds the loop before the queued modal
/// can run, so the message is stored here and picked up when the loop is
/// restarted.
static PENDING: Mutex<Option<(String, String)>> = Mutex::new(None);

/// The title every fatal modal shows.
const TITLE: &str = "Flatline ran into a problem";

/// Remembers the window the fatal modal is shown on.
///
/// Call this once the window exists. Until then a fatal exception is only
/// logged, which is the best that can be done before there is a window.
pub fn install(window: &MainWindow) {
    let _ = WINDOW.set(window.as_weak());
}

/// Installs the panic hook so a panic becomes a logged exception and a modal.
///
/// The hook replaces the default one, which only prints to the standard error
/// stream. A graphical build has no console, so the default hook would leave
/// the user with a frozen window and no explanation.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let message = info.payload();
        let detail = if let Some(text) = message.downcast_ref::<&str>() {
            (*text).to_string()
        } else if let Some(text) = message.downcast_ref::<String>() {
            text.clone()
        } else {
            "a panic with no message".to_string()
        };
        let location = info.location().map_or_else(
            || "an unknown location".to_string(),
            |location| format!("{}:{}:{}", location.file(), location.line(), location.column()),
        );
        raise(format!("a panic happened at {location}: {detail}"));
    }));
}

/// Reports a fatal exception, logs it with a backtrace and shows the modal.
///
/// This never returns to the caller's normal flow in practice: the modal asks
/// the user to confirm, and confirming closes the program. It is still a
/// normal function so a caller can report a problem and then unwind cleanly.
pub fn raise(message: impl Into<String>) {
    let message = message.into();
    let trace = Backtrace::force_capture();
    app_logging::error(format!("FATAL EXCEPTION: {message}\nbacktrace:\n{trace}"));

    let entry = (TITLE.to_string(), message.clone());
    if let Ok(mut pending) = PENDING.lock() {
        *pending = Some(entry);
    }

    if let Some(weak) = WINDOW.get() {
        let weak = weak.clone();
        let title = TITLE.to_string();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                window.set_fatal_title(title.into());
                window.set_fatal_message(message.into());
                window.set_fatal_open(true);
            }
        });
    }
}

/// Takes the fatal exception that has not been shown yet, if any.
///
/// The shell uses this after the event loop unwinds from a panic to show the
/// modal on a fresh run of the loop.
pub fn take_pending() -> Option<(String, String)> {
    PENDING.lock().ok().and_then(|mut pending| pending.take())
}
