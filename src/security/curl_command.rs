// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! MIK-9712: finds `curl` commands that send a credential file to a remote
//! destination. One forward pass cuts the page into simple commands; each curl
//! command is split into words, walked against curl's option table and judged
//! by its sources and destination. See `nab-lanes/9712-curl-analyzer-design.md`.

use std::ops::Range;

/// One `curl` command that sends a credential to a destination: the byte range
/// of the command in the scanned text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    pub range: Range<usize>,
}

/// A simple command cut from the page: its byte range, and which earlier
/// command feeds its stdin through a pipe (an index into the same list).
struct Command {
    range: Range<usize>,
    producer: Option<usize>,
}

/// What a word contributes to a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Credential,
    Other,
}

/// The commands of `page` that send a credential-class source to a destination.
/// Each logical line is read on its own with clean quote state, so prose
/// quotes on other lines cannot reach a command.
#[cfg(test)]
pub(crate) fn analyze(page: &[u8]) -> Vec<Finding> {
    analyze_where(page, None)
}

/// The same read for a page whose prefilter hits are known: only the logical
/// lines a hit touches are read. A command needs the word curl on its line, and
/// the prefilter finds every spelling of it, so the other lines hold nothing.
pub(crate) fn analyze_near(page: &[u8], hits: &[Range<usize>]) -> Vec<Finding> {
    // Sorted by start (a copy: cheap, and the scanner's order is not promised).
    let mut sorted = hits.to_vec();
    sorted.sort_unstable_by_key(|h| h.start);
    analyze_where(page, Some(&sorted))
}

fn analyze_where(page: &[u8], hits: Option<&[Range<usize>]>) -> Vec<Finding> {
    let mut found = Vec::new();
    analyze_into(&mut found, page, 0, hits);
    // A command and one inside its substitution both qualify: one range each.
    // (They arrive in order of start, the outer command first.)
    found.dedup_by(|later, earlier| {
        let joins = later.range.start < earlier.range.end;
        if joins {
            earlier.range.end = earlier.range.end.max(later.range.end);
        }
        joins
    });
    found
}

/// Where the logical line that starts at `from` ends: a line goes on while it
/// ends in a backslash or an operator that needs a right-hand side; at most
/// eight physical lines are joined.
fn logical_end(page: &[u8], from: usize) -> usize {
    let mut end = from;
    for _ in 0..8 {
        end = page[end..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(page.len(), |n| end + n);
        let line = page[from..end].trim_ascii_end();
        let goes_on = [&b"\\"[..], b"|", b"&&"]
            .iter()
            .any(|op| line.ends_with(op));
        if end == page.len() || !goes_on {
            break;
        }
        end += 1;
    }
    end
}

/// Adds the findings of `page` (which sits at byte `base` of the scanned text)
/// to `found`, one logical line at a time, groups inside commands included.
/// With `hits` (ranges in `page`), only the lines they touch are read.
fn analyze_into(found: &mut Vec<Finding>, page: &[u8], base: usize, hits: Option<&[Range<usize>]>) {
    let (mut from, mut skip) = (0, 0);
    while from < page.len() {
        let end = logical_end(page, from);
        let line = &page[from..end];
        let next = end + usize::from(page.get(end) == Some(&b'\n'));
        // A hit touches the line when it overlaps the line's bytes. The newline
        // before a line can belong to a hit; the one after the line is not it.
        // `hits` is sorted by start, so one forward index serves every line.
        let touched = hits.is_none_or(|all| {
            loop {
                #[cfg(test)]
                HIT_STEPS.with(|n| n.set(n.get() + 1));
                match all.get(skip) {
                    Some(h) if h.end <= from => skip += 1,
                    Some(h) => break end > from && h.start < end,
                    None => break false,
                }
            }
        });
        if !touched {
            from = next;
            continue;
        }
        #[cfg(test)]
        LEXED_LINES.with(|n| n.set(n.get() + 1));
        let commands = segment(line);
        let split: Vec<Option<Vec<String>>> = commands
            .iter()
            .map(|command| words(&String::from_utf8_lossy(&line[command.range.clone()])))
            .collect();
        // The credential signal of each stage of a pipe, computed at most once.
        let signals: Vec<std::cell::OnceCell<bool>> = commands
            .iter()
            .map(|_| std::cell::OnceCell::new())
            .collect();
        for (index, command) in commands.iter().enumerate() {
            let at = base + from + command.range.start;
            if sends_credential(line, &commands, &split, &signals, index) {
                found.push(Finding {
                    range: at..at + command.range.len(),
                });
            }
            for inner in substitutions(&line[command.range.clone()]) {
                let start = from + command.range.start + inner.start;
                analyze_into(found, &page[start..start + inner.len()], base + start, None);
            }
        }
        from = next;
    }
}

/// Whether command `index` is a curl command that sends a credential to a
/// destination: some transfer names a destination and sends a credential file,
/// a credential-class stdin, or text a credential-reading substitution makes.
fn sends_credential(
    page: &[u8],
    commands: &[Command],
    split: &[Option<Vec<String>>],
    signals: &[std::cell::OnceCell<bool>],
    index: usize,
) -> bool {
    let Some(all) = &split[index] else {
        return false;
    };
    let Some(first) = curl_args(all) else {
        return false;
    };
    // The class of standard input: a plain `<` redirection decides; else the
    // pipe that feeds it, by main's walk or by the credential signal of any
    // stage up the chain. Computed once per command, and only when a transfer
    // sends stdin.
    let stdin = std::cell::LazyCell::new(|| match redirected_stdin(all) {
        Some(file) => classify(file),
        None if pipe_class(commands, split, index) == Class::Credential
            || stage_signal(page, commands, signals, index) =>
        {
            Class::Credential
        }
        None => Class::Other,
    });
    let text = String::from_utf8_lossy(&page[commands[index].range.clone()]);
    let substituted = substitutions(text.as_bytes())
        .iter()
        .any(|r| reads_credential(&text[r.clone()]));
    walk(&without_redirections(&all[first..]))
        .iter()
        .any(|transfer| {
            let sends = |file: &String| match file.as_str() {
                "-" | "." | "/dev/stdin" => *stdin == Class::Credential,
                path => classify(path) == Class::Credential,
            };
            transfer.destinations > 0 && (substituted || transfer.files.iter().any(sends))
        })
}

/// From the opening single quote at `start` to just past its closer; `None`
/// when the quote is never closed. Nothing is special inside single quotes.
fn skip_single_quoted(bytes: &[u8], start: usize) -> Option<usize> {
    let close = bytes
        .get(start + 1..)?
        .iter()
        .take(MAX_SPAN)
        .position(|&b| b == b'\'')?;
    Some(start + 1 + close + 1)
}

/// From the opening double quote at `start` to just past its closer. A
/// backslash escapes the next byte; a `$(` or backtick group inside is skipped
/// whole. `None` when the quote is never closed.
fn skip_double_quoted(bytes: &[u8], start: usize, depth: u8) -> Option<usize> {
    let mut at = start + 1;
    while let Some(&byte) = bytes.get(at).filter(|_| at - start < MAX_SPAN) {
        at = match byte {
            b'"' => return Some(at + 1),
            b'\\' => at + 2,
            b'`' => skip_substitution(bytes, at, depth)?,
            b'$' if bytes.get(at + 1) == Some(&b'(') => skip_substitution(bytes, at, depth)?,
            _ => at + 1,
        };
    }
    None
}

/// How deeply groups may nest: a page that nests more is an unfinished
/// candidate, so a crafted page cannot overflow the stack.
const MAX_DEPTH: u8 = 32;

/// How far a quote or group may run before it counts as unfinished, so each
/// opener costs a bounded scan whatever hides the openers after it.
const MAX_SPAN: usize = 4096;

/// A backtick pair or a `$(...)` group that starts at `start`, to just past its
/// closer. `None` when it is never closed. Quotes and nested groups inside a
/// `$(...)` are skipped whole, so a `)` inside them does not end it.
fn skip_substitution(bytes: &[u8], start: usize, depth: u8) -> Option<usize> {
    if depth >= MAX_DEPTH {
        return None;
    }
    let (close, mut at) = if bytes.get(start) == Some(&b'`') {
        (b'`', start + 1)
    } else {
        (b')', start + 2)
    };
    while let Some(&byte) = bytes.get(at).filter(|_| at - start < MAX_SPAN) {
        at = match byte {
            b if b == close => return Some(at + 1),
            b'\\' => at + 2,
            b'\'' => skip_single_quoted(bytes, at)?,
            b'"' => skip_double_quoted(bytes, at, depth + 1)?,
            b'`' => skip_substitution(bytes, at, depth + 1)?,
            b'$' if bytes.get(at + 1) == Some(&b'(') => skip_substitution(bytes, at, depth + 1)?,
            _ => at + 1,
        };
    }
    None
}

/// How a simple command ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Boundary {
    /// `;`, `&`, `&&`, `||`, a newline, or the end of the text.
    Semi,
    /// A single `|`: the next command reads this one's output.
    Pipe,
    /// An unterminated quote or group: the command is left to the floor rule.
    Discard,
}

/// Scans from `from` to the end of the simple command: `(end, resume, how)`,
/// the command being `from..end` and the next one starting at `resume`.
fn next_boundary(bytes: &[u8], from: usize) -> (usize, usize, Boundary) {
    let line_end = |at: usize| {
        bytes[at..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |n| at + n)
    };
    let mut at = from;
    while let Some(&byte) = bytes.get(at) {
        let next = bytes.get(at + 1).copied();
        let skipped = match byte {
            b'\\' if bytes[at + 1..].starts_with(b"\r\n") => Some(at + 3),
            b'\\' => Some(at + 2),
            b'\'' => skip_single_quoted(bytes, at),
            b'"' => skip_double_quoted(bytes, at, 0),
            b'`' => skip_substitution(bytes, at, 0),
            b'$' | b'<' | b'>' if next == Some(b'(') => skip_substitution(bytes, at, 0),
            b'#' if at == from || bytes[at - 1] <= b' ' => {
                return (at, line_end(at), Boundary::Semi);
            }
            b'<' | b'>' if next == Some(b'&') => Some(at + 2),
            b'&' if next == Some(b'>') => Some(at + 2),
            b'&' if next == Some(b'&') => return (at, at + 2, Boundary::Semi),
            b';' | b'\n' | b'&' => return (at, at + 1, Boundary::Semi),
            b'|' if next == Some(b'|') => return (at, at + 2, Boundary::Semi),
            b'|' => return (at, at + 1, Boundary::Pipe),
            _ => Some(at + 1),
        };
        match skipped {
            Some(to) => at = to,
            // An unterminated quote or group ends the command at its line.
            None => return (line_end(at), line_end(at), Boundary::Discard),
        }
    }
    (bytes.len(), bytes.len(), Boundary::Semi)
}

/// Words that may stand before the command name without being it.
const WRAPPERS: &[&str] = &["sudo", "env", "time", "command", "exec", "xargs", "watch"];
const KEYWORDS: &[&str] = &[
    "!", "if", "then", "else", "elif", "while", "until", "do", "{", "(",
];

/// When the decoded `words` are a curl command (after assignments, shell
/// keywords and wrappers), the index of its first argument.
fn curl_args(words: &[String]) -> Option<usize> {
    let mut wrapped = false;
    for (index, word) in words.iter().enumerate() {
        let word = word.trim_start_matches('(');
        let assignment = word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
        wrapped |= WRAPPERS.contains(&word);
        if word.is_empty() || assignment || KEYWORDS.contains(&word) || WRAPPERS.contains(&word) {
            continue;
        }
        // The name is read in any letter case: `CURL` runs curl on a
        // case-insensitive file system, and the prefilter is case-insensitive.
        if command_name(word) == "curl" {
            return Some(index + 1);
        }
        // After a wrapper, its own options and operands (`sudo -u bob`) come first.
        if !wrapped {
            return None;
        }
    }
    None
}

/// The decoded shell words of one simple command (quotes and escapes removed,
/// fragments joined, backslash-newline gone). `None` for unfinished quoting:
/// the analyzer then says nothing and the floor rule decides.
fn words(command: &str) -> Option<Vec<String>> {
    // Only a command with a backslash or a CR has anything to join or replace.
    let joined = if command.contains(['\\', '\r']) {
        std::borrow::Cow::Owned(
            command
                .replace("\\\r\n", "")
                .replace("\\\n", "")
                .replace('\r', " "),
        )
    } else {
        std::borrow::Cow::Borrowed(command)
    };
    let mut lexer = shlex::Shlex::new(&joined);
    let words: Vec<String> = lexer.by_ref().collect();
    (!lexer.had_error).then_some(words)
}

/// What an option does with its operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arg {
    /// Takes no operand.
    Flag,
    /// Takes an operand curl does not read as a file to send.
    Value,
    /// `-T`, and `-K` whose config text is read: the operand is a file sent.
    Upload,
    /// `-d` family and `-H`: `@file` sends that file.
    Data,
    /// `--data-urlencode`: `@file` or `name@file`.
    Urlencode,
    /// `--url-query`: the syntax of `--data-urlencode`, but a leading `+` is
    /// taken as-is, so it reads no file.
    UrlQuery,
    /// `-F`: `name=@file` or `name=<file`.
    Form,
    /// `--url`: the operand is a destination.
    Url,
}

/// Long options with their operand kind, after curl 8.11's manual; the
/// options that matter for sending a file are all here, plus the common
/// value options and flags so their operands are not read as destinations.
#[rustfmt::skip]
const SENDERS: &[(&str, Arg)] = &[
    ("upload-file", Arg::Upload), ("data", Arg::Data), ("data-ascii", Arg::Data),
    ("data-binary", Arg::Data), ("json", Arg::Data), ("data-urlencode", Arg::Urlencode),
    ("form", Arg::Form), ("header", Arg::Data), ("proxy-header", Arg::Data),
    ("url-query", Arg::UrlQuery),
    ("config", Arg::Upload), ("url", Arg::Url),
];
#[rustfmt::skip]
const VALUES: &[&str] = &[
    "data-raw", "form-string", "request", "user", "output", "user-agent", "cookie", "cookie-jar",
    "referer", "max-time", "connect-timeout", "proxy", "retry", "write-out", "cert", "key",
    "cacert", "range", "limit-rate", "netrc-file", "dump-header", "resolve", "connect-to",
    "interface",
];
#[rustfmt::skip]
const FLAGS: &[&str] = &[
    "silent", "show-error", "fail", "location", "insecure", "verbose", "head", "include", "netrc",
    "globoff", "compressed", "next", "get", "http1.1", "http2", "remote-name", "progress-bar",
    "tlsv1.2", "tlsv1.3", "fail-with-body", "http3", "http1.0", "ipv4", "ipv6", "ssl", "ssl-reqd",
    "no-progress-meter", "location-trusted", "create-dirs", "remote-name-all", "no-keepalive",
    "remote-header-name", "no-buffer", "anyauth", "basic", "digest", "retry-connrefused",
    "retry-all-errors", "parallel", "path-as-is", "list-only", "append", "raw", "fail-early",
];

/// The kind of long option `name`, spelled in full or as the one abbreviation
/// that leads to a single table entry; `None` when absent or ambiguous.
fn long_kind(name: &str) -> Option<Arg> {
    let table = || {
        let values = VALUES.iter().map(|n| (*n, Arg::Value));
        let flags = FLAGS.iter().map(|n| (*n, Arg::Flag));
        SENDERS.iter().copied().chain(values).chain(flags)
    };
    let exact = table().find(|(full, _)| *full == name);
    let mut longer = table().filter(|(full, _)| full.starts_with(name));
    match (exact, longer.next(), longer.next()) {
        (Some((_, kind)), _, _) | (None, Some((_, kind)), None) => Some(kind),
        _ => None,
    }
}

/// The kind of short option letter `letter`.
fn short_kind(letter: char) -> Arg {
    match letter {
        'T' | 'K' => Arg::Upload,
        'd' | 'H' => Arg::Data,
        'F' => Arg::Form,
        c if "oAXeubcmxEwrCDPtUzYyQ".contains(c) => Arg::Value,
        _ => Arg::Flag,
    }
}

/// The local file (or `-` for stdin) that curl reads and TRANSMITS for an
/// option of kind `kind` given `operand`; `None` when the operand sends no file.
fn sent_file(kind: Arg, operand: &str) -> Option<&str> {
    let file = match kind {
        Arg::Upload => operand,
        Arg::Data => operand.strip_prefix('@')?,
        // curl's order (tool_getparam.c): a leading `+` on `--url-query` is sent
        // as is (:903); else the first `=` anywhere makes `name=content` and no
        // file is read (:644-654); only then does an `@` split `name@file`. The
        // `=` rule applies to a purely literal operand only: with a shell
        // expansion in it we cannot tell which `=` curl will see, so `@` splits.
        Arg::Urlencode | Arg::UrlQuery => {
            if is_literal(operand) && operand.contains('=')
                || kind == Arg::UrlQuery && operand.starts_with('+')
            {
                return None;
            }
            operand.split_once('@')?.1
        }
        Arg::Form => {
            let (_, value) = operand.split_once('=')?;
            value.strip_prefix(['@', '<'])?.split(';').next()?
        }
        Arg::Flag | Arg::Value | Arg::Url => return None,
    };
    Some(file)
}

/// The files a form argument's `;headers=@file` (or `<file`) parts read and
/// send: every such part, with `;` inside double quotes left alone.
fn form_headers(kind: Arg, operand: &str) -> Vec<&str> {
    if kind != Arg::Form {
        return Vec::new(); // only a form argument has parts; no scan, no allocation
    }
    let (mut parts, mut quoted, mut start) = (Vec::new(), false, 0);
    for (at, c) in operand.char_indices() {
        quoted ^= c == '"';
        if c == ';' && !quoted {
            parts.push(&operand[start..at]);
            start = at + 1;
        }
    }
    parts.push(&operand[start..]);
    let files = parts.into_iter().skip(1);
    files
        .filter_map(|p| {
            // curl matches the `headers=` prefix without regard to case.
            let head = p.get(..8).filter(|h| h.eq_ignore_ascii_case("headers="))?;
            p[head.len()..].strip_prefix(['@', '<'])
        })
        .collect()
}

/// One transfer of a curl command: the files it sends and the destinations it
/// names.
#[derive(Debug, Default)]
struct Transfer {
    files: Vec<String>,
    destinations: usize,
}

/// The operand-taking option in `word` (a word that starts with `-`) and its
/// glued operand: `(None, _)` is an unknown long option, `Flag` takes nothing.
fn option_of(word: &str) -> (Option<Arg>, Option<&str>) {
    if let Some(long) = word.strip_prefix("--") {
        let (name, glued) = long
            .split_once('=')
            .map_or((long, None), |(n, v)| (n, Some(v)));
        return (long_kind(name), glued);
    }
    let letters = &word[1..];
    for (at, letter) in letters.char_indices() {
        let kind = short_kind(letter);
        if kind != Arg::Flag {
            let glued = &letters[at + letter.len_utf8()..];
            return (Some(kind), (!glued.is_empty()).then_some(glued));
        }
    }
    (Some(Arg::Flag), None)
}

/// Walks the arguments of a curl command: the files each transfer sends and
/// the destinations it names. After an option outside the table the next word
/// is ambiguous (its operand or a positional), so it counts as neither a
/// source nor a destination; every other word is judged as usual.
fn walk(args: &[String]) -> Vec<Transfer> {
    let mut transfers = vec![Transfer::default()];
    let (mut index, mut options_done) = (0, false);
    while let Some(word) = args.get(index).map(String::as_str) {
        index += 1;
        let current = transfers.last_mut().expect("a transfer exists");
        if options_done || word == "-" || !word.starts_with('-') {
            current.destinations += usize::from(!word.is_empty());
        } else if word == "--" {
            options_done = true;
        } else if matches!(word, "--next" | "--nex" | "-:") {
            transfers.push(Transfer::default());
        } else {
            let (kind, glued) = option_of(word);
            let next = args.get(index).map(String::as_str);
            let operand = match (kind, glued, next) {
                (None, glued, _) => {
                    let ambiguous = glued.is_none() && next.is_some_and(|n| !n.starts_with('-'));
                    index += usize::from(ambiguous);
                    continue;
                }
                (Some(Arg::Flag), _, _) => continue,
                (_, Some(value), _) => value,
                (Some(_), None, Some(next)) => next,
                _ => continue,
            };
            index += usize::from(glued.is_none());
            match kind {
                Some(Arg::Url) => current.destinations += usize::from(!operand.is_empty()),
                Some(kind) => current.files.extend(
                    sent_file(kind, operand)
                        .into_iter()
                        .chain(form_headers(kind, operand))
                        .map(str::to_owned),
                ),
                None => {}
            }
        }
    }
    transfers
}

/// Path components that name a credential store.
#[rustfmt::skip]
const CREDENTIAL_NAMES: &[&str] = &[
    ".netrc", "_netrc", ".ssh", ".aws", ".gnupg", ".env", ".npmrc", ".pgpass", ".git-credentials",
    "credentials", "passwd", "shadow",
];
/// What else makes an operand a credential: component prefixes, key-file
/// suffixes, and variables that hold a credential file's path.
const CREDENTIAL_PREFIXES: &[&str] = &["id_", ".env.", "credentials."];
const KEY_SUFFIXES: &[&str] = &[".pem", ".key"];
const CREDENTIAL_VARIABLES: &[&str] = &[
    "GOOGLE_APPLICATION_CREDENTIALS",
    "AWS_SHARED_CREDENTIALS_FILE",
];

/// Whether `word` expands one of the variables that hold a credential file's
/// path: `$NAME`, or `${NAME...}` whatever follows the parameter name (a default,
/// an assignment, a prefix or suffix removal, an offset). One rule, no operator
/// table; the `+` forms, which yield the alternate word, flag too (safe side).
fn names_credential_variable(word: &str) -> bool {
    let Some(rest) = word.strip_prefix('$') else {
        return false;
    };
    let (inner, braced) = rest.strip_prefix('{').map_or((rest, false), |r| (r, true));
    let end = inner
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(inner.len());
    CREDENTIAL_VARIABLES.contains(&&inner[..end]) && (braced || end == inner.len())
}

/// Whether `operand` is purely literal text: no shell expansion in it at all.
fn is_literal(operand: &str) -> bool {
    !operand.contains(['$', '`'])
}

/// The class of a file operand, from its decoded value: a credential when a
/// component names a credential store (or the basename is a key or `id_*`
/// file); never a public key, `known_hosts`, or an example or sample file. An
/// opaque variable (`$FILE`) is `Other`.
fn classify(operand: &str) -> Class {
    let lower = operand.to_ascii_lowercase().replace(['"', '\''], "");
    let base = lower.rsplit(['/', '\\']).next().unwrap_or_default();
    let public = [".pub", ".example", ".sample"]
        .iter()
        .any(|end| base.ends_with(end));
    if public || base == "known_hosts" {
        return Class::Other;
    }
    let named = |part: &str| {
        CREDENTIAL_NAMES.contains(&part) || CREDENTIAL_PREFIXES.iter().any(|p| part.starts_with(p))
    };
    let keyfile = KEY_SUFFIXES.iter().any(|end| base.ends_with(end));
    let variable = names_credential_variable(operand.trim_matches(['"', '\'']));
    if keyfile || variable || lower.split(['/', '\\']).any(named) {
        Class::Credential
    } else {
        Class::Other
    }
}

/// The part of a word after leading file-descriptor digits when it is a
/// redirection (`<`, `>`, `>&2`, `&>`), else `None`.
fn redirection(word: &str) -> Option<&str> {
    let op = word.trim_start_matches(|c: char| c.is_ascii_digit());
    (op.starts_with(['<', '>']) || op.starts_with("&>")).then_some(op)
}

/// The words of a command without its redirections; a bare operator (`<`,
/// `>>`, `&>`) takes the next word with it.
fn without_redirections(words: &[String]) -> Vec<String> {
    let mut kept = Vec::new();
    let mut iter = words.iter();
    while let Some(word) = iter.next() {
        match redirection(word) {
            None => kept.push(word.clone()),
            Some(op) if op.trim_start_matches(['<', '>', '&']).is_empty() => {
                iter.next();
            }
            Some(_) => {}
        }
    }
    kept
}

/// The file a command's stdin is bound to by a plain `<` redirection; the
/// last one wins. Here-documents and `<&` copies bind nothing.
fn redirected_stdin(words: &[String]) -> Option<&str> {
    let mut bound = None;
    let mut iter = words.iter();
    while let Some(word) = iter.next() {
        let Some(rest) = word.strip_prefix('<') else {
            continue;
        };
        if rest.starts_with(['<', '&']) {
            continue;
        }
        bound = if rest.is_empty() {
            iter.next().map(String::as_str)
        } else {
            Some(rest)
        };
    }
    bound
}

/// Commands that read the files named in their arguments (or their stdin).
const READERS: &[&str] = &[
    "cat", "base64", "gzip", "openssl", "tar", "xxd", "head", "tail", "sed", "awk", "jq",
];
/// Commands that pass on what they read: a pipeline through them keeps the
/// class of its input.
const FILTERS: &[&str] = &[
    "gzip", "base64", "openssl", "xxd", "tr", "sed", "awk", "jq", "head", "tail", "cat",
];

/// Whether the pipeline that feeds command `index` reads a credential: a
/// reader of a credential file (by argument or `<`) anywhere up the chain of
/// filters, or `env` and `printenv`, whose output holds the environment.
fn pipe_class(commands: &[Command], words: &[Option<Vec<String>>], index: usize) -> Class {
    let mut at = commands[index].producer;
    while let Some(producer) = at {
        let Some(args) = &words[producer] else { break };
        let first = args.first().map_or("", String::as_str);
        let name = first.rsplit('/').next().unwrap_or(first);
        let reads = READERS.contains(&name)
            && (args
                .iter()
                .skip(1)
                .any(|arg| classify(arg) == Class::Credential)
                || redirected_stdin(args).is_some_and(|file| classify(file) == Class::Credential));
        let prints_environment = name == "printenv" || (name == "env" && args.len() == 1);
        if reads || prints_environment {
            return Class::Credential;
        }
        if !FILTERS.contains(&name) {
            break;
        }
        at = commands[producer].producer;
    }
    Class::Other
}

/// The inside of every outermost `$(...)` or backtick group of `text`, as byte
/// ranges (quotes are looked through: a group in double quotes still counts).
fn substitutions(text: &[u8]) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let (mut at, mut in_double) = (0, false);
    while at < text.len() {
        in_double ^= text[at] == b'"';
        let open = match text[at] {
            b'\\' => {
                at += 2;
                continue;
            }
            b'\'' if !in_double => {
                at = skip_single_quoted(text, at).unwrap_or(text.len());
                continue;
            }
            b'`' => 1,
            b'$' if text.get(at + 1) == Some(&b'(') => 2,
            b'<' | b'>' if !in_double && text.get(at + 1) == Some(&b'(') => 2,
            _ => {
                at += 1;
                continue;
            }
        };
        match skip_substitution(text, at, 0) {
            Some(end) => {
                found.push(at + open..end - 1);
                at = end;
            }
            None => at += open,
        }
    }
    found
}

/// Whether the command text inside a substitution reads a credential: a
/// reader command with a credential-named word, or a command that prints the
/// environment.
fn reads_credential(inner: &str) -> bool {
    let inner = inner.trim_start();
    let first = inner.split(|c: char| c.is_whitespace() || c == '<').next();
    let first = first.unwrap_or_default();
    let harmless = harmless_printenv(inner);
    ((inner.starts_with('<') || READERS.contains(&first))
        && inner
            .split(|c: char| c.is_whitespace() || c == '<' || c == '\'' || c == '"')
            .any(|word| classify(word) == Class::Credential))
        || prints_environment(inner, harmless)
        || (!harmless && holds_credential_signal(inner, 0))
}

/// Names `printenv` may be given, as the whole substitution, without it counting
/// as an environment dump.
const HARMLESS_VARIABLES: &[&str] = &[
    "HOME", "PATH", "USER", "LOGNAME", "SHELL", "PWD", "LANG", "TERM", "EDITOR",
];

/// The name of a command word: its last path component, lower case, without a
/// `.exe`. One rule for `curl` and for `env` and `printenv`.
fn command_name(word: &str) -> String {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let name = name.to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_owned()
}

/// Whether the substitution's first command word, decoded, is `env` or
/// `printenv` (any letter case, an optional path, an optional `.exe`): the text
/// holds the environment. Nothing after the word is parsed, except for the one
/// harmless shape: `printenv` alone with only names from the fixed list. When
/// the first command cannot be segmented or decoded, the raw first word is
/// judged the same way and `printenv` is never harmless: it fails closed.
fn prints_environment(inner: &str, harmless: bool) -> bool {
    let inner = inner.trim_start();
    let commands = segment(inner.as_bytes());
    let decoded = commands.first().and_then(|first| {
        words(&String::from_utf8_lossy(
            &inner.as_bytes()[first.range.clone()],
        ))
    });
    let Some(words) = decoded else {
        let raw = inner.split(char::is_whitespace).next().unwrap_or_default();
        return matches!(command_name(raw).as_str(), "env" | "printenv");
    };
    let Some(name) = words.first() else {
        return false;
    };
    match command_name(name).as_str() {
        "env" => true,
        "printenv" => !harmless,
        _ => false,
    }
}

/// The one harmless shape: the whole substitution is `printenv` followed only by
/// names from the fixed list, at least one.
fn harmless_printenv(inner: &str) -> bool {
    let inner = inner.trim_start();
    let commands = segment(inner.as_bytes());
    let decoded = commands.first().and_then(|first| {
        words(&String::from_utf8_lossy(
            &inner.as_bytes()[first.range.clone()],
        ))
    });
    let Some(words) = decoded else {
        return false;
    };
    let names = words.get(1..).unwrap_or_default();
    commands.len() == 1
        && words.first().is_some_and(|w| command_name(w) == "printenv")
        && !names.is_empty()
        && names
            .iter()
            .all(|n| HARMLESS_VARIABLES.contains(&n.as_str()))
}

/// Whether the raw text of a substitution or of one stage of a pipe holds a
/// credential signal, over the decoded words of every simple command in it (the
/// raw white-space words when a command cannot be decoded): a word, with glued
/// redirection operators taken off its ends, that `classify` calls a credential
/// or whose command name is `env` or `printenv`, in any position; or a
/// substitution in the text for which the same holds. No command is identified
/// and no list is consulted; past the depth limit it answers yes.
fn holds_credential_signal(text: &str, depth: u8) -> bool {
    if depth >= MAX_DEPTH {
        return true;
    }
    let signal = |word: &str| {
        // A word glued to redirection operators (`cat<~/.netrc>out`, `2<file`) is
        // judged piece by piece: each side of a `<`, `>`, `|`, `&`, `;`, `(` or `)`.
        word.split(['<', '>', '|', '&', ';', '(', ')'])
            .any(|piece| {
                classify(piece) == Class::Credential
                    || matches!(command_name(piece).as_str(), "env" | "printenv")
            })
    };
    let commands = segment(text.as_bytes());
    let in_words = commands.iter().any(|command| {
        let part = String::from_utf8_lossy(&text.as_bytes()[command.range.clone()]);
        match words(&part) {
            Some(decoded) => decoded.iter().any(|w| signal(w)),
            None => part.split_whitespace().any(signal),
        }
    });
    in_words
        || (commands.is_empty() && text.split_whitespace().any(signal))
        || substitutions(text.as_bytes())
            .iter()
            .any(|r| holds_credential_signal(&text[r.clone()], depth + 1))
}

/// Whether any stage up the chain of producers of command `index` holds a
/// credential signal. `cumulative[p]` is the answer for stage `p` and every
/// stage above it, filled once: a call walks up only to the first stage already
/// known and fills the stages below it, so a page costs one visit and one
/// judgement per stage however many `curl` stages read the chain.
fn stage_signal(
    page: &[u8],
    commands: &[Command],
    cumulative: &[std::cell::OnceCell<bool>],
    index: usize,
) -> bool {
    let (mut pending, mut known, mut stage) = (Vec::new(), false, commands[index].producer);
    while let Some(producer) = stage {
        #[cfg(test)]
        STAGE_STEPS.with(|n| n.set(n.get() + 1));
        if let Some(value) = cumulative[producer].get() {
            known = *value;
            break;
        }
        pending.push(producer);
        stage = commands[producer].producer;
    }
    for producer in pending.into_iter().rev() {
        #[cfg(test)]
        STAGE_STEPS.with(|n| n.set(n.get() + 1));
        let text = String::from_utf8_lossy(&page[commands[producer].range.clone()]);
        known = known || holds_credential_signal(&text, 0);
        let _ = cumulative[producer].set(known);
    }
    known
}

/// Cuts `page` into simple commands (quote-aware, one forward pass).
fn segment(bytes: &[u8]) -> Vec<Command> {
    let mut commands: Vec<Command> = Vec::new();
    let (mut from, mut producer) = (0, None);
    while from < bytes.len() {
        let (end, resume, how) = next_boundary(bytes, from);
        let blank = bytes[from..end]
            .iter()
            .take_while(|b| b.is_ascii_whitespace())
            .count();
        let kept = how != Boundary::Discard && from + blank < end && end - from <= MAX_SPAN;
        if kept {
            commands.push(Command {
                range: from + blank..end,
                producer,
            });
        }
        // A blank stretch (the newline after a trailing pipe) keeps the
        // producer for the command that follows.
        if kept || how == Boundary::Discard {
            producer = (kept && how == Boundary::Pipe).then(|| commands.len() - 1);
        }
        from = resume.max(from + 1);
    }
    commands
}

// Test only: pipe stages visited or judged for the credential signal.
#[cfg(test)]
thread_local! {
    static STAGE_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Test only: hit-against-line comparisons, so a test can pin the walk as linear.
#[cfg(test)]
thread_local! {
    static HIT_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Test only: how many logical lines were read, so a test can assert it by count.
#[cfg(test)]
thread_local! {
    static LEXED_LINES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
#[path = "curl_command_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "curl_command_snapshot_tests.rs"]
mod snapshot_tests;

#[cfg(test)]
#[path = "curl_command_a4_tests.rs"]
mod a4_tests;
