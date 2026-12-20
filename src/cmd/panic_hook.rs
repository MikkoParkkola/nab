//! What nab prints when it panics (MIK-11395 SNK.3).
//!
//! A panic message can quote text a page supplied (an index, a slice of a
//! body). Rust's default hook prints it to stderr before anything else can
//! react, and an agent that runs nab in a shell reads stderr. So both programs
//! install this hook first: it prints one fixed sentence, the source location
//! and the thread name, and the message itself only when the caller asked for
//! it. Exit code and unwinding are untouched. This one source file is included
//! by `nab` and `nab-mcp` with `#[path]`, so no public item is added.

use std::io::Write as _;
use std::panic::PanicHookInfo;

/// The line the hook prints for a panic at `location` in thread `thread`.
pub(crate) fn panic_line(location: &str, thread: &str) -> String {
    format!(
        "nab: internal error (a panic) in thread '{thread}' at {location}; \
         run with --verbose to see the panic message"
    )
}

/// The panic's message as text, when it is one.
fn message_of(info: &PanicHookInfo<'_>) -> Option<String> {
    let payload = info.payload();
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
}

/// Install the hook. `show_message` is the caller's `--verbose`: only then is
/// the panic message printed, on a line of its own after the fixed one.
pub(crate) fn install(show_message: bool) {
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map_or_else(|| "an unknown location".to_owned(), ToString::to_string);
        let thread = std::thread::current();
        let line = panic_line(&location, thread.name().unwrap_or("<unnamed>"));
        // A failed write must not panic inside the hook (stderr may be gone).
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "{line}");
        if show_message && let Some(message) = message_of(info) {
            let _ = writeln!(stderr, "panic message: {message}");
        }
    }));
}

/// Debug builds only: panic at once with the text in `NAB_PLANTED_PANIC`, so a
/// whole-process test can see what the hook prints. Compiled out of release
/// builds.
pub(crate) fn plant_for_tests() {
    #[cfg(debug_assertions)]
    {
        if let Ok(text) = std::env::var("NAB_PLANTED_PANIC") {
            panic!("{text}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixed line names the thread and the location, says how to see the
    /// message, and holds no panic text.
    #[test]
    fn the_fixed_line_names_the_thread_and_the_place() {
        let line = panic_line("src/x.rs:7:9", "worker-1");
        assert!(line.contains("thread 'worker-1'"), "{line}");
        assert!(line.contains("src/x.rs:7:9"), "{line}");
        assert!(line.contains("--verbose"), "{line}");
    }
}
