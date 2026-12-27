// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Every network body read in production code goes through a capped reader
//! (MIK-11469). A response read whole with `text()`, `json()`, `bytes()`,
//! `bytes_stream()` or `text_with_charset()` (as a method or a path call such
//! as `Response::text(r)`), or by hand with a `chunk().await` loop, has no size
//! bound, so one hostile host can make nab hold an
//! endless answer in memory. This test finds those calls in `src/` and fails,
//! with file and line, on any that is not on the approved list below.
//!
//! How it reads code: a small lexer blanks comments, string literals and char
//! literals (a JavaScript snippet in a Rust string is not a Rust call), then the
//! item that follows each `#[cfg(test)]` is blanked (code after it is still
//! scanned), then the method calls are matched across lines. It sees method
//! shapes, not types: a read written another way (a hyper body collect, a
//! helper in another crate) is not seen.

use std::path::{Path, PathBuf};

/// The approved uncapped reads. One entry is one call: the file, the function
/// it sits in, the method, and the reason it stays. An entry that matches no
/// call, or more than one, fails the test.
const APPROVED: &[(&str, &str, &str, &str)] = &[
    (
        "src/cmd/models.rs",
        "download_with_progress",
        "bytes_stream",
        "a model download is streamed to a file chunk by chunk and never held whole; its size is the point of the download",
    ),
    (
        "src/analyze/fluidaudio_backend/cohere.rs",
        "download",
        "chunk",
        "a speech model from a fixed address is streamed to a file chunk by chunk, never held whole, and thrown away unless its SHA-256 is the expected one",
    ),
    (
        "src/http_client.rs",
        "read_body_capped",
        "chunk",
        "the capped reader itself: it counts the bytes as they arrive and stops at the cap",
    ),
];

/// One read found in a source text.
#[derive(Debug, PartialEq, Eq)]
struct Read {
    line: usize,
    method: &'static str,
    in_fn: String,
}

/// Replace `from..to` with spaces, keeping newlines so line numbers hold.
fn wipe(bytes: &mut [u8], from: usize, to: usize) {
    let end = to.min(bytes.len());
    for byte in &mut bytes[from..end] {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

fn is_ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// `src` with comments, string literals and char literals blanked.
fn blank(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        if rest.starts_with(b"//") {
            let end = src[i..].find('\n').map_or(bytes.len(), |n| i + n);
            wipe(&mut out, i, end);
            i = end;
        } else if rest.starts_with(b"/*") {
            let mut depth = 0;
            let mut j = i;
            while j < bytes.len() {
                if bytes[j..].starts_with(b"/*") {
                    depth += 1;
                    j += 2;
                } else if bytes[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            wipe(&mut out, i, j);
            i = j;
        } else if let Some(end) = raw_string_end(bytes, i) {
            wipe(&mut out, i, end);
            i = end;
        } else if rest[0] == b'"' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'"' {
                j += if bytes[j] == b'\\' { 2 } else { 1 };
            }
            wipe(&mut out, i, j + 1);
            i = j + 1;
        } else if rest[0] == b'\'' {
            i = match char_literal_end(src, i) {
                Some(end) => {
                    wipe(&mut out, i, end);
                    end
                }
                None => i + 1, // a lifetime
            };
        } else {
            i += 1;
        }
    }
    String::from_utf8(out).expect("blanking keeps UTF-8 whole")
}

/// The end of a raw string (`r"..."`, `r#"..."#`, `br#"..."#`) starting at
/// `at`, or `None` when no raw string starts there.
fn raw_string_end(bytes: &[u8], at: usize) -> Option<usize> {
    if at > 0 && is_ident(bytes[at - 1]) {
        return None;
    }
    let mut j = at;
    if bytes.get(j) == Some(&b'b') {
        j += 1;
    }
    if bytes.get(j) != Some(&b'r') {
        return None;
    }
    j += 1;
    let hashes = bytes[j..].iter().take_while(|&&b| b == b'#').count();
    j += hashes;
    if bytes.get(j) != Some(&b'"') {
        return None;
    }
    let closing = format!("\"{}", "#".repeat(hashes));
    let found = std::str::from_utf8(&bytes[j + 1..]).ok()?.find(&closing)?;
    Some(j + 1 + found + closing.len())
}

/// The end of a char literal at `at` (a quote), or `None` for a lifetime.
fn char_literal_end(src: &str, at: usize) -> Option<usize> {
    let after = &src[at + 1..];
    let mut chars = after.chars();
    let first = chars.next()?;
    if first == '\\' {
        return after[2..].find('\'').map(|n| at + 1 + 2 + n + 1);
    }
    (chars.next() == Some('\'')).then_some(at + 1 + first.len_utf8() + 1)
}

/// The index just past the `]` that closes the `[` at `open`.
fn bracket_end(text: &str, open: usize) -> usize {
    let mut depth = 0;
    for (n, byte) in text.bytes().enumerate().skip(open) {
        match byte {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return n + 1;
                }
            }
            _ => {}
        }
    }
    text.len()
}

/// `blanked` with each item that follows a test-only `#[cfg(test)]` (or
/// `#[cfg(all(test, ...))]`) attribute wiped: a `{ }` block or a `;` item.
/// Code after the item stays, so production code below a test helper is still
/// scanned.
fn without_test_items(blanked: &str) -> String {
    let mut out = blanked.as_bytes().to_vec();
    let mut from = 0;
    while let Some(found) = blanked[from..].find("#[cfg(") {
        let start = from + found;
        let end = bracket_end(blanked, start + 1);
        let attr: String = blanked[start..end]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        from = end;
        if attr != "#[cfg(test)]" && !attr.starts_with("#[cfg(all(test,") {
            continue;
        }
        // Skip further attributes, then take the item itself.
        let mut at = end;
        loop {
            let rest = &blanked[at..];
            let trimmed = rest.trim_start();
            if !trimmed.starts_with("#[") {
                break;
            }
            at += rest.len() - trimmed.len();
            at = bracket_end(blanked, at + 1);
        }
        let item_end = match blanked[at..].find(['{', ';']) {
            Some(n) if blanked.as_bytes()[at + n] == b';' => at + n + 1,
            Some(n) => brace_end(blanked, at + n),
            None => blanked.len(),
        };
        wipe(&mut out, start, item_end);
        from = item_end;
    }
    String::from_utf8(out).expect("blanking keeps UTF-8 whole")
}

/// What may follow `text()` / `bytes()` when it is a text node or a string's
/// bytes (an iterator), never a response (a future or a `Result`).
const ITERATOR_NEXT: &[&str] = &[
    ".collect",
    ".all(",
    ".any(",
    ".enumerate(",
    ".take(",
    ".filter(",
    ".rev(",
    ".skip(",
];

/// The network body reads in `src`, with the test-only items left out.
fn reads_in(src: &str) -> Vec<Read> {
    reads_in_text(&production_text(src))
}

/// `src` as the scanner sees it: no comments or literals, no test-only items.
fn production_text(src: &str) -> String {
    without_test_items(&blank(src))
}

/// Whether production code names an HTTP client or sends a request. A file
/// that does not (an XML tree, a PDF reader, a DOM walker) has no network
/// answer to read, so its `text()` and `bytes()` are not looked at.
fn uses_http_client(text: &str) -> bool {
    [
        "reqwest",
        "rquest",
        "wreq",
        "hyper",
        "AcceleratedClient",
        ".send()",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

fn reads_in_text(text: &str) -> Vec<Read> {
    let mut found = Vec::new();
    for method in BODY_READERS {
        let mut from = 0;
        while let Some(n) = text[from..].find(method) {
            let at = from + n;
            from = at + method.len();
            // The name is a whole word that follows a `.` (spaces and line
            // breaks allowed between them), not a range's `..`.
            let before = text[..at].trim_end();
            let whole_word = !text.as_bytes().get(from).copied().is_some_and(is_ident);
            if !whole_word || !before.ends_with('.') || before.ends_with("..") {
                continue;
            }
            // `json::<T>()` carries a turbofish; the others do not. Spaces and
            // line breaks are allowed anywhere between the tokens. A read that
            // takes a charset has an argument: any call of it is a read.
            let following = if method == "text_with_charset" {
                if !text[from..].trim_start().starts_with('(') {
                    continue;
                }
                ""
            } else {
                let Some(following) = after_empty_call(&text[from..], method == "json") else {
                    continue;
                };
                following
            };
            // A `Buf`'s `chunk()` is never awaited; a response's is, possibly
            // inside parentheses, and `.await` is a whole word.
            if method == "chunk" && !is_awaited(following) {
                continue;
            }
            // Spacing inside the iterator call is ignored, as it is for the read.
            let compact: String = following
                .chars()
                .filter(|c| !c.is_whitespace())
                .take(12)
                .collect();
            let is_iterator = matches!(method, "text" | "bytes")
                && ITERATOR_NEXT.iter().any(|next| compact.starts_with(next));
            if is_iterator {
                continue;
            }
            found.push(Read {
                line: text[..at].matches('\n').count() + 1,
                method,
                in_fn: enclosing_fn(&text[..at]),
            });
        }
    }
    found.extend(path_reads(text));
    found.sort_by_key(|read| read.line);
    found
}

/// The names a body reader goes by, as a method or as a path call. Both
/// scanners are driven by this one table.
const BODY_READERS: [&str; 6] = [
    "text",
    "json",
    "bytes",
    "bytes_stream",
    "text_with_charset",
    "chunk",
];

/// Whether `after` (what follows a call) awaits it: `.await` as a whole word,
/// with spaces allowed around the dot. A closing parenthesis ends the
/// call's own expression, so `write(buf.chunk()).await` awaits `write`.
fn is_awaited(after: &str) -> bool {
    let Some(rest) = after.trim_start().strip_prefix('.') else {
        return false;
    };
    rest.trim_start()
        .strip_prefix("await")
        .is_some_and(|tail| !tail.bytes().next().is_some_and(is_ident))
}

/// Reads named by a path rather than a method: `Response::text(r)`, or the
/// function passed on as a value (`.map(Response::json::<T>)`), with spaces
/// allowed around the `::`. A type whose name only ends in `Response` is
/// another type and is left alone. The type is matched by its spelling, not
/// resolved: an alias of it is not seen (a stated limit).
fn path_reads(text: &str) -> Vec<Read> {
    const TYPE: &str = "Response";
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(n) = text[from..].find(TYPE) {
        let at = from + n;
        from = at + TYPE.len();
        if at > 0 && is_ident(text.as_bytes()[at - 1]) {
            continue;
        }
        let Some(after_type) = text[from..].trim_start().strip_prefix("::") else {
            continue;
        };
        let named: String = after_type
            .trim_start()
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if let Some(method) = BODY_READERS.iter().copied().find(|r| *r == named) {
            let line = text[..at].matches('\n').count() + 1;
            let in_fn = enclosing_fn(&text[..at]);
            found.push(Read {
                line,
                method,
                in_fn,
            });
        }
    }
    found
}

/// `after` once past an empty call (`()`, with an optional `::<...>` first),
/// with leading whitespace removed; `None` when `after` is not an empty call.
fn after_empty_call(after: &str, turbofish: bool) -> Option<&str> {
    let mut rest = after.trim_start();
    if turbofish && rest.starts_with("::") {
        rest = rest[2..].trim_start().strip_prefix('<')?;
        let mut depth = 1;
        let mut close = None;
        for (n, c) in rest.char_indices() {
            match c {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(n);
                        break;
                    }
                }
                _ => {}
            }
        }
        rest = rest[close? + 1..].trim_start();
    }
    let inner = rest.strip_prefix('(')?.trim_start().strip_prefix(')')?;
    Some(inner.trim_start())
}

/// The name of the last `fn` declared before the end of `before`.
fn enclosing_fn(before: &str) -> String {
    let bytes = before.as_bytes();
    let mut search_to = before.len();
    while let Some(n) = before[..search_to].rfind("fn ") {
        search_to = n;
        if n > 0 && is_ident(bytes[n - 1]) {
            continue;
        }
        let name: String = before[n + 3..]
            .trim_start()
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() {
            return name;
        }
    }
    String::new()
}

/// Source files under `dir`, as paths relative to `root` with `/` separators.
fn source_files(root: &Path, dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut pending: Vec<PathBuf> = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).expect("read a source directory") {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let relative = path.strip_prefix(root).expect("under the crate");
                files.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    files.sort();
    files
}

/// A file or directory that is test code by its name: a `tests` directory, a
/// `tests.rs` or `*_tests.rs` file, or a `test_*` helper. A production module
/// that merely has "test" inside a word (`contest.rs`) is scanned.
fn is_test_path(relative: &str) -> bool {
    relative.split('/').any(|part| {
        part == "tests"
            || part == "tests.rs"
            || part.ends_with("_tests.rs")
            || part.ends_with("_tests")
            || part.starts_with("test_")
    })
}

/// The index just past the `}` that closes the `{` at `open`.
fn brace_end(text: &str, open: usize) -> usize {
    let mut depth = 0;
    for (n, byte) in text.bytes().enumerate().skip(open) {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return n + 1;
                }
            }
            _ => {}
        }
    }
    text.len()
}

#[test]
fn every_network_body_read_is_capped_or_approved() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = source_files(root, &root.join("src"));
    assert!(files.len() > 50, "found only {} source files", files.len());

    let mut offenders = Vec::new();
    let mut matched = vec![0usize; APPROVED.len()];
    for relative in files.iter().filter(|file| !is_test_path(file)) {
        let src = std::fs::read_to_string(root.join(relative)).expect("read a source file");
        let text = production_text(&src);
        // A path call of a response reader names the response type, so it is
        // looked for in every file; the method shapes only in files that use
        // an HTTP client.
        let reads = if uses_http_client(&text) {
            reads_in_text(&text)
        } else {
            path_reads(&text)
        };
        for read in reads {
            let entry = APPROVED.iter().position(|(path, in_fn, method, _)| {
                *path == relative && *in_fn == read.in_fn && *method == read.method
            });
            match entry {
                Some(index) => matched[index] += 1,
                None => offenders.push(format!(
                    "{relative}:{}: {} in fn {}",
                    read.line, read.method, read.in_fn
                )),
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "these production sites look like a response body read with no size cap \
         (the scan matches syntax, so read the line). Read the body with \
         read_text_capped, read_bytes_capped, read_json_capped or \
         AcceleratedClient::fetch_text, or add an APPROVED entry with the reason \
         it stays:\n{}",
        offenders.join("\n")
    );
    for (entry, count) in APPROVED.iter().zip(&matched) {
        assert_eq!(
            *count, 1,
            "APPROVED entry {entry:?} must match exactly one read (0 is stale, more is too broad)"
        );
    }
}

fn shapes(src: &str) -> Vec<(&'static str, String)> {
    reads_in(src)
        .into_iter()
        .map(|read| (read.method, read.in_fn))
        .collect()
}

/// The scanner finds the reads a plain regex would miss or mislabel.
#[test]
fn the_scanner_flags_the_ways_a_body_is_read() {
    let flagged = [
        "async fn a() { let t = resp.text().await?; }",
        "async fn a() { let v: T = resp\n    .json::<T>()\n    .await?; }",
        "fn a() { match response.text() { Ok(t) => t, Err(_) => String::new() } }",
        "fn a() { let s = response.bytes_stream().map(|c| c).collect::<Vec<_>>(); }",
        "fn a() { let t = response.text().map(|t| t.len()); }",
        "async fn a() { let f = async move { r.bytes().await }; }",
        "fn a() { let all = vec![r.text()]; }",
        // Spacing and line breaks inside the call, and a generic split over lines.
        "fn a() { let t = r.text ( ).await; }",
        "fn a() { let v = r.json::<\n    Vec<u8>\n>(\n).await; }",
        // The original nab validate code: a body read from a fetch response.
        "async fn v(client: &AcceleratedClient) { let response = client.fetch(u).await?; let body = response.text().await?; }",
    ];
    for src in flagged {
        assert_eq!(shapes(src).len(), 1, "not flagged: {src}");
    }
    assert_eq!(
        shapes("fn named() { r.text()?; }"),
        [("text", "named".into())]
    );
}

/// The scanner leaves alone what is not a network read.
#[test]
fn the_scanner_leaves_other_text_and_bytes_alone() {
    let clean = [
        "fn a() { let t = el.text().collect::<String>(); }",
        "fn a() { let ok = s.bytes().all(|b| b.is_ascii_digit()); }",
        "fn a() { let s = \"this.text().then(x => x)\"; }",
        "fn a() { let s = r#\"r.json().await\"#; }",
        "fn a() {\n    // r.text().await\n}",
        "fn a() { /* r.bytes().await */ }",
        "fn a() { client.post(u).json(&body).send(); }",
        "fn a() { let c = '\\''; let t = el.text().collect::<String>(); }",
    ];
    for src in clean {
        assert!(shapes(src).is_empty(), "flagged by mistake: {src}");
    }
}

/// The method shapes are looked for only in a file whose production code uses
/// an HTTP client (path calls are looked for in every file).
#[test]
fn the_http_client_check_gates_the_method_shapes() {
    assert!(uses_http_client("let c = reqwest::Client::new();"));
    assert!(uses_http_client("let r = req.send().await;"));
    assert!(!uses_http_client(
        "let t = node.text().unwrap_or_default();"
    ));
    // A file that reaches the network through the repository's own client
    // (the original `nab validate` code) is scanned too.
    assert!(uses_http_client(
        "let client = AcceleratedClient::new()?; let r = client.fetch(u).await?;"
    ));
    // A mention in a comment or a string does not count.
    assert!(!uses_http_client(&production_text(
        "// uses reqwest\nfn a() { let s = \"wreq\"; }"
    )));
}

/// A read in a test-only item is left out; production code after that item is
/// still scanned (a scan that stopped at the first cfg(test) would miss it).
#[test]
fn production_code_after_a_test_item_is_still_scanned() {
    let src = "#[cfg(test)]\nmod t { fn a() { r.text().await; } }\n\
               fn prod() { r.json::<T>().await; }\n\
               #[cfg(all(test, feature = \"x\"))]\nfn helper() { r.bytes().await; }\n";
    assert_eq!(shapes(src), [("json", "prod".into())]);
}

/// MIK-11470: the HLS segment read is capped (128 MiB), so the list of approved
/// uncapped reads no longer names it: a stale entry would let an uncapped read
/// come back there unseen.
#[test]
fn the_hls_segment_read_is_not_an_approved_uncapped_read() {
    assert!(
        APPROVED
            .iter()
            .all(|(path, in_fn, _, _)| !(path.ends_with("native_hls.rs")
                && *in_fn == "fetch_segment")),
        "fetch_segment is capped under MAX_SEGMENT_BYTES and must not be approved as uncapped"
    );
}

/// MIK-11469 GUARD.3: a response read through a path call (UFCS), a read that
/// takes a charset, and a manual loop over `chunk().await` are reads of a body
/// as much as `.text()` is.
#[test]
fn the_scanner_flags_path_calls_charset_reads_and_chunk_loops() {
    let flagged = [
        (
            "async fn a() { let t = reqwest::Response::text(resp).await?; }",
            "text",
        ),
        (
            "async fn a() { let b = Response::bytes(resp).await?; }",
            "bytes",
        ),
        (
            "async fn a() { let v = Response::json::<T>(resp).await?; }",
            "json",
        ),
        (
            "fn a() { let t = reqwest::blocking::Response::text(resp)?; }",
            "text",
        ),
        (
            "async fn a() { let all = resps.map(Response::bytes); }",
            "bytes",
        ),
        (
            "async fn a() { let t = Response :: text(resp).await?; }",
            "text",
        ),
        (
            "async fn a() { let t = resp.text_with_charset(\"utf-8\").await?; }",
            "text_with_charset",
        ),
        (
            "async fn a() { while let Some(c) = resp.chunk().await? { buf.extend_from_slice(&c); } }",
            "chunk",
        ),
        (
            "async fn a() { while let Some(c) = resp\n    .chunk()\n    .await? { buf.push(c); } }",
            "chunk",
        ),
        (
            "async fn a() { while let Some(c) = resp . chunk() . await? { buf.push(c); } }",
            "chunk",
        ),
        ("async fn a() { let t = resp . text ( ) . await?; }", "text"),
        (
            "async fn a() { let v = resp . json :: < T > ( ) . await?; }",
            "json",
        ),
        (
            "async fn a() { let b = Response :: bytes ( r ) . await?; }",
            "bytes",
        ),
    ];
    for (src, method) in flagged {
        assert_eq!(
            shapes(src),
            [(method, "a".to_owned())],
            "not flagged as {method}: {src}"
        );
    }
    assert_eq!(
        shapes("async fn named() { Response::text(r).await?; }"),
        [("text", "named".into())]
    );
}

/// Look-alikes of those shapes are not reads of a response body: a `Buf`'s
/// `chunk()` (never awaited), slices' `chunks()`, a type that merely ends in
/// `Response`, other `Response` constructors and a field with the charset name.
#[test]
fn the_scanner_leaves_the_look_alikes_of_those_shapes_alone() {
    let clean = [
        "fn a() { let n = chunk.chunk().len(); }",
        "fn a() { body.extend_from_slice(buf.chunk()); }",
        "fn a() { let w = items.chunks(4); }",
        "fn a() { let r = AcceleratedResponse::text(&held); }",
        "fn a() { let r = Response::builder().status(200); }",
        "fn a() { let r = Response::from_parts(parts, body); }",
        "fn a() { let t = settings.text_with_charset; }",
        "fn a() { let n = reader.chunk().await_count; }",
        "async fn a() { write(buf.chunk()).await; }",
        "fn a() { let ok = s . bytes ( ) . all(|b| b > 1); }",
    ];
    for src in clean {
        assert!(shapes(src).is_empty(), "flagged by mistake: {src}");
    }
}

/// A path call of a response reader is looked for in every file, including
/// one that names no HTTP client (it reaches the type by a re-export).
#[test]
fn a_path_call_is_found_in_a_file_that_names_no_client() {
    let src = "use crate::net::Response;\nasync fn read(r: Response) { Response::text(r).await; }";
    let text = production_text(src);
    assert!(!uses_http_client(&text));
    assert_eq!(path_reads(&text).len(), 1);
}
