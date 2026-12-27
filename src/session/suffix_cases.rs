// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11536 row 11536.2: hostile `Set-Cookie` shapes, run end to end through
//! both real jars (the client's own reqwest jar and the impersonating client's
//! rquest jar), so a wrapper and a library parser that read a shape differently
//! show up as a failing row. Each row names the cookies a jar must keep: `sid`
//! is the one a public suffix `Domain` would put under `co.uk`, `ok` is the
//! control that sits under a registrable domain.

use std::net::SocketAddr;

pub(crate) const CTRL: &str = "ok=1; Domain=example.co.uk; Path=/";

pub(crate) struct Row {
    pub(crate) name: &'static str,
    /// One `Set-Cookie` header value per entry.
    pub(crate) lines: &'static [&'static str],
    pub(crate) sid_kept: bool,
    pub(crate) ok_kept: bool,
}

pub(crate) const ROWS: &[Row] = &[
    Row {
        name: "plain suffix",
        lines: &["sid=1; Domain=co.uk; Path=/", CTRL],
        sid_kept: false,
        ok_kept: true,
    },
    Row {
        name: "leading dot",
        lines: &["sid=1; Domain=.co.uk; Path=/", CTRL],
        sid_kept: false,
        ok_kept: true,
    },
    Row {
        name: "trailing dot",
        lines: &["sid=1; Domain=co.uk.; Path=/", CTRL],
        sid_kept: false,
        ok_kept: true,
    },
    Row {
        name: "upper case name and value",
        lines: &["sid=1; DOMAIN=CO.UK; path=/", CTRL],
        sid_kept: false,
        ok_kept: true,
    },
    Row {
        name: "spaces around the attribute",
        lines: &["sid=1;   Domain =  co.uk  ; Path=/", CTRL],
        sid_kept: false,
        ok_kept: true,
    },
    Row {
        name: "quoted value",
        lines: &["sid=1; Domain=\"co.uk\"; Path=/", CTRL],
        sid_kept: false,
        ok_kept: true,
    },
    Row {
        name: "two Domains, the last is the suffix",
        lines: &["sid=1; Domain=example.co.uk; Domain=co.uk; Path=/", CTRL],
        sid_kept: false,
        ok_kept: true,
    },
    Row {
        name: "two Domains, the last is registrable",
        lines: &["sid=1; Domain=co.uk; Domain=example.co.uk; Path=/", CTRL],
        sid_kept: true,
        ok_kept: true,
    },
    Row {
        name: "folded in one value, the last Domain is registrable",
        lines: &["sid=1; Domain=co.uk, ok=1; Domain=example.co.uk; Path=/"],
        sid_kept: true,
        ok_kept: false,
    },
    Row {
        name: "folded in one value, the last Domain is the suffix",
        lines: &["ok=1; Domain=example.co.uk, sid=1; Domain=co.uk; Path=/"],
        sid_kept: false,
        ok_kept: false,
    },
];

/// Serve the row on every connection: a bare 200 whose headers are the row's
/// cookies plus `X-Seen`, the `Cookie` header the request carried. A second
/// request through the same jar therefore shows which cookies were sent back.
pub(crate) async fn serve(lines: &'static [&'static str]) -> SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let socket_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind a free port");
    let bound = socket_listener.local_addr().expect("the bound address");
    tokio::spawn(async move {
        while let Ok((mut stream, _peer)) = socket_listener.accept().await {
            let mut request = vec![0u8; 4096];
            let got = stream.read(&mut request).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&request[..got]).into_owned();
            let seen = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("cookie").then(|| value.trim())
                })
                .unwrap_or("");
            let mut answer = String::from("HTTP/1.1 200 OK\r\n");
            for value in lines {
                answer.push_str("Set-Cookie: ");
                answer.push_str(value);
                answer.push_str("\r\n");
            }
            answer.push_str("X-Seen: ");
            answer.push_str(seen);
            answer.push_str("\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _sent = stream.write_all(answer.as_bytes()).await;
        }
    });
    bound
}

/// The cookie names a `Cookie` header (`a=1; b=2`) carries.
pub(crate) fn names_sent(cookie_header: &str) -> Vec<String> {
    cookie_header
        .split(';')
        .filter_map(|pair| pair.split_once('='))
        .map(|(name, _value)| name.trim().to_owned())
        .collect()
}

/// How the jar's kept cookie names differ from what the row wants, if they do.
pub(crate) fn mismatch(row: &Row, kept: &[String]) -> Option<String> {
    let has = |wanted: &str| kept.iter().any(|name| name == wanted);
    let (sid, ok) = (has("sid"), has("ok"));
    (sid != row.sid_kept || ok != row.ok_kept).then(|| {
        format!(
            "{}: sid kept {sid} (want {}), ok kept {ok} (want {})",
            row.name, row.sid_kept, row.ok_kept
        )
    })
}
