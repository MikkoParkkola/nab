//! Code-fence rules shared by the block parsers in this module (CommonMark): the
//! budget and the focus filter must agree on what opens and closes a fence.

/// `line` stripped of its indent, provided the indent is three spaces or less.
/// Four spaces or a tab make indented code, and no fence starts there.
pub(crate) fn fence_indent(line: &str) -> Option<&str> {
    let rest = line.trim_start_matches(' ');
    ((line.len() - rest.len()) <= 3 && !rest.starts_with('\t')).then_some(rest)
}

/// Split a fence line into its marker (backtick or tilde), the length of the
/// marker run (at least three) and the text after the run. `content` has no
/// indent.
pub(crate) fn fence_line(content: &str) -> Option<(char, usize, &str)> {
    let marker = content.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run = content.chars().take_while(|&c| c == marker).count();
    (run >= 3).then(|| (marker, run, &content[run..]))
}

/// The marker and run length when `line` opens a fence. A backtick fence cannot
/// carry a backtick in its info string; such a line is inline code.
pub(crate) fn opens_fence(line: &str) -> Option<(char, usize)> {
    let (marker, run, rest) = fence_line(fence_indent(line)?)?;
    (marker == '~' || !rest.contains('`')).then_some((marker, run))
}

/// Whether `line` ends the fence that `open` started.
pub(crate) fn closes_fence(line: &str, open: (char, usize)) -> bool {
    fence_indent(line)
        .and_then(fence_line)
        .is_some_and(|(marker, run, rest)| fence_closes(open, marker, run, rest))
}

/// The single closing rule: same marker as the opener, a run at least as long,
/// and only whitespace afterwards.
pub(crate) fn fence_closes(open: (char, usize), marker: char, run: usize, rest: &str) -> bool {
    marker == open.0 && run >= open.1 && rest.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fence_needs_three_markers_and_at_most_three_spaces() {
        assert_eq!(opens_fence("```rust"), Some(('`', 3)));
        assert_eq!(opens_fence("   ~~~~"), Some(('~', 4)));
        assert_eq!(opens_fence("    ```"), None);
        assert_eq!(opens_fence("\t```"), None);
        assert_eq!(opens_fence("``"), None);
        assert_eq!(opens_fence("```a`b"), None);
    }

    #[test]
    fn a_fence_closes_only_with_its_own_marker_run_and_nothing_after() {
        let open = ('`', 4);
        assert!(closes_fence("````", open));
        assert!(closes_fence("`````  ", open));
        assert!(!closes_fence("```", open));
        assert!(!closes_fence("~~~~", open));
        assert!(!closes_fence("````rust", open));
        assert!(!closes_fence("    ````", open));
    }
}
