// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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

/// What the hook prints besides the fixed line.
#[allow(
    dead_code,
    reason = "`nab` never builds `Hidden` and `nab-mcp` never builds `HiddenWithHint`: each binary compiles this shared file on its own"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanicText {
    /// The fixed line only (a program with no verbose setting).
    Hidden,
    /// The fixed line, with the hint that `--verbose` shows the message.
    HiddenWithHint,
    /// The fixed line, then the panic message on a line of its own.
    Shown,
}

pub(crate) fn panic_line(location: &str, thread: &str, text: PanicText) -> String {
    let hint = match text {
        PanicText::HiddenWithHint => "; run with --verbose to see the panic message",
        PanicText::Hidden | PanicText::Shown => "",
    };
    format!("nab: internal error (a panic) in thread '{thread}' at {location}{hint}")
}

/// The panic's message as text, when it is one.
fn message_of(info: &PanicHookInfo<'_>) -> Option<String> {
    let payload = info.payload();
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
}

/// Install the hook; `text` says what it prints besides the fixed line.
pub(crate) fn install(text: PanicText) {
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map_or_else(|| "an unknown location".to_owned(), ToString::to_string);
        let thread = std::thread::current();
        let line = panic_line(&location, thread.name().unwrap_or("<unnamed>"), text);
        // A failed write must not panic inside the hook (stderr may be gone).
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "{line}");
        if text == PanicText::Shown
            && let Some(message) = message_of(info)
        {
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

    /// The fixed line names the thread and the location; the `--verbose` hint
    /// is there only when the program has that switch; no mode holds panic text.
    #[test]
    fn the_fixed_line_names_the_thread_and_the_place() {
        let hinted = panic_line("src/x.rs:7:9", "worker-1", PanicText::HiddenWithHint);
        assert!(hinted.contains("thread 'worker-1'"), "{hinted}");
        assert!(hinted.contains("src/x.rs:7:9"), "{hinted}");
        assert!(hinted.contains("--verbose"), "{hinted}");
        for text in [PanicText::Hidden, PanicText::Shown] {
            let line = panic_line("src/x.rs:7:9", "worker-1", text);
            assert!(!line.contains("--verbose"), "{line}");
        }
    }
}
