//! The Flatline player.
//!
//! On Windows the player is a graphical program, so it is linked against the
//! Windows subsystem: no console window opens when it starts. The notes of
//! the program are written to a log file next to it instead.

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    // A panic must become a logged exception and a modal, never a silent death.
    app_core::fatal::install_panic_hook();

    let mut arguments = std::env::args().skip(1);
    let argument = arguments.next();

    if matches!(argument.as_deref(), Some("--version") | Some("-V")) {
        println!("flatline {}", app_core::VERSION);
        return;
    }
    if matches!(argument.as_deref(), Some("--help") | Some("-h")) {
        print_help();
        return;
    }

    // The player is hardened against both reported errors and panics: neither
    // is allowed to take the process down without a logged exception and a
    // modal the user can confirm.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        app_core::run(argument.as_deref())
    }));
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            app_core::fatal::raise(format!("the player stopped with an error: {error}"));
            std::process::exit(1);
        }
        Err(_) => {
            // The panic hook already logged the exception and queued the modal.
            // There is no window left to show it on, so the process leaves.
            std::process::exit(1);
        }
    }
}

/// Prints what the program can do.
fn print_help() {
    println!(
        "Flatline {version} — a video player for everything yt-dlp can reach

Usage:
  flatline [URL]      open the player and load the URL right away
  flatline --version  print the version and leave
  flatline --help     print this text and leave
",
        version = app_core::VERSION
    );
}
