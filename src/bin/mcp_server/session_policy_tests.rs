//! MIK-11539: the per-call private-address allowance of the MCP `fetch` tool
//! also holds when the call names a session.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::helpers::fetch_with_session_response;

/// The private address every case asks for.
const PRIVATE_URL: &str = "http://10.252.0.5/page";

/// The page the proxy serves for every request.
const PAGE: &str = "inside";

/// What the proxy writes back for every request.
fn page_reply() -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PAGE}",
        PAGE.len()
    )
}

/// Reads one request head from `stream`, up to the empty line.
async fn read_head(stream: tokio::net::TcpStream) -> (String, tokio::net::TcpStream) {
    let mut lines = BufReader::new(stream).lines();
    let mut head = String::new();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.is_empty() {
            break;
        }
        head.push_str(&line);
        head.push('\n');
    }
    (head, lines.into_inner().into_inner())
}

/// A proxy that records the head of each request it gets and serves `PAGE`.
/// Returns its URL and the recorded heads.
async fn recording_proxy() -> (String, Arc<Mutex<Vec<String>>>) {
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = socket.local_addr().unwrap();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&heads);
    tokio::spawn(async move {
        while let Ok((stream, _)) = socket.accept().await {
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let (head, mut stream) = read_head(stream).await;
                recorded.lock().unwrap().push(head);
                let _ = stream.write_all(page_reply().as_bytes()).await;
            });
        }
    });
    (format!("http://{address}"), heads)
}

/// A client that sends everything through `proxy`, with the cookie jar `jar`.
fn client_through(proxy: &str, jar: &Arc<reqwest::cookie::Jar>) -> nab::AcceleratedClient {
    let proxied = nab::tls::reqwest_builder(nab::tls::Alpn::Http1)
        .proxy(reqwest::Proxy::http(proxy).unwrap())
        .cookie_provider(Arc::clone(jar))
        .build()
        .unwrap();
    nab::AcceleratedClient::from_clients(proxied.clone(), proxied).unwrap()
}

/// The policy of a call that allows the private block of `PRIVATE_URL`.
fn allowing() -> nab::SsrfPolicy {
    nab::SsrfPolicy::deny_all().with_allowlist_entries(["10.252.0.0/16"])
}

type Fetched =
    Result<crate::helpers::FetchedPage, rust_mcp_sdk::schema::schema_utils::CallToolError>;

async fn fetch(client: &nab::AcceleratedClient, policy: &nab::SsrfPolicy) -> Fetched {
    fetch_with_session_response(client, PRIVATE_URL, policy, std::time::Instant::now()).await
}

fn fresh_jar() -> Arc<reqwest::cookie::Jar> {
    Arc::new(reqwest::cookie::Jar::default())
}

/// Set in the child process of the end-to-end case below.
const CHILD_MARK: &str = "NAB_TEST_SESSPOL_CHILD";

/// SESSPOL.1 on the real path: the real `FetchTool` with a session, whose own
/// client the tool builds, reaches a private address the call allowed and gets
/// the server's body; the same call without the allowance is refused and sends
/// nothing. Loopback can never be allowed (the SSRF policy keeps it denied
/// whatever a call asks), so the private address is served by the environment
/// proxy, which only a separate process can set without touching the other
/// tests: the case starts this test binary again for `session_fetch_child`.
#[tokio::test]
async fn the_fetch_tool_with_a_session_gets_the_body_from_an_allowed_private_address() {
    let (proxy, heads) = recording_proxy().await;
    let state = tempfile::tempdir().expect("state dir");
    let exe = std::env::current_exe().expect("test binary");
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(exe)
            .args([
                "--exact",
                "session_policy_tests::session_fetch_child",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD_MARK, "1")
            .env("NAB_STATE_DIR", state.path())
            .env("HTTP_PROXY", &proxy)
            .env("http_proxy", &proxy)
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .output()
            .expect("start the child")
    })
    .await
    .expect("child wait");
    assert!(
        output.status.success(),
        "child failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        heads.lock().unwrap().len(),
        1,
        "the allowed call sent one request and the refused call none"
    );
}

/// The child of the case above; ignored so a plain run skips it.
#[tokio::test]
#[ignore = "runs only as the child of the end-to-end case"]
async fn session_fetch_child() {
    if std::env::var_os(CHILD_MARK).is_none() {
        return;
    }
    let call = |allowed: bool| {
        let mut call = serde_json::json!({
            "url": PRIVATE_URL,
            "session": "mik-11539-end-to-end",
        });
        if allowed {
            call["allow_private_ip"] = serde_json::json!(["10.252.0.5/32"]);
        }
        serde_json::from_value::<crate::tools::FetchTool>(call).expect("fetch arguments")
    };
    let access = || crate::tools::fetch::ArticleAccess::Remote;

    let refused = call(false)
        .run(access())
        .await
        .expect_err("no allowance, no request");
    assert!(
        refused.to_string().contains("denied range"),
        "refused for another reason: {refused}"
    );

    let answer = call(true).run(access()).await.expect("the allowed call");
    assert!(
        format!("{answer:?}").contains(PAGE),
        "the server's body is missing: {answer:?}"
    );
}

/// SESSPOL.1: a call that allows the address reaches it; the same call without
/// the allowance is refused and sends nothing.
#[tokio::test]
async fn a_session_fetch_reaches_a_private_address_the_call_allowed() {
    let (proxy, heads) = recording_proxy().await;
    let client = client_through(&proxy, &fresh_jar());

    let page = fetch(&client, &allowing()).await.expect("the allowed call");
    assert_eq!(&page.body[..], PAGE.as_bytes());
    assert_eq!(heads.lock().unwrap().len(), 1);

    let refused = fetch(&client, &nab::SsrfPolicy::deny_all())
        .await
        .expect_err("the same call without the allowance");
    assert!(
        refused.to_string().contains("denied range"),
        "refused for another reason: {refused}"
    );
    assert_eq!(
        heads.lock().unwrap().len(),
        1,
        "a refused call sent a request"
    );
}

/// SESSPOL.2: the allowance covers one call; the next call on the same client
/// without it is refused again.
#[tokio::test]
async fn the_next_session_call_without_the_allowance_is_refused_again() {
    let (proxy, heads) = recording_proxy().await;
    let client = client_through(&proxy, &fresh_jar());

    fetch(&client, &allowing()).await.expect("the allowed call");
    let again = fetch(&client, &nab::SsrfPolicy::deny_all()).await;
    assert!(again.is_err(), "the allowance outlived its call");
    fetch(&client, &allowing())
        .await
        .expect("a call that names the allowance still works");
    assert_eq!(heads.lock().unwrap().len(), 2);
}

/// SESSPOL.3: a session cookie for another host is not sent to the allowed
/// private address.
#[tokio::test]
async fn a_session_cookie_for_another_host_is_not_sent_to_the_allowed_address() {
    let (proxy, heads) = recording_proxy().await;
    let jar = fresh_jar();
    let other: url::Url = "https://other.example/".parse().unwrap();
    jar.add_cookie_str("sid=secret; Domain=other.example; Path=/", &other);
    let client = client_through(&proxy, &jar);

    fetch(&client, &allowing()).await.expect("the allowed call");
    let heads = heads.lock().unwrap();
    assert_eq!(heads.len(), 1, "the allowed call sent nothing");
    assert!(
        !heads[0].to_ascii_lowercase().contains("cookie:"),
        "a cookie for another host was sent: {}",
        heads[0]
    );
}

/// The tool itself hands the call's allowance to a session fetch. Nothing
/// answers at the private address, so the allowed call ends in a connection
/// error or is still connecting when the wait ends; what it must not be is an
/// address refusal. The same call without the allowance is refused at once.
#[tokio::test]
async fn the_fetch_tool_with_a_session_honours_the_calls_private_address_allowance() {
    let arguments = |allowed: bool| {
        let mut call = serde_json::json!({
            "url": "http://10.252.0.5:9/",
            "session": "mik-11539-session-policy",
        });
        if allowed {
            call["allow_private_ip"] = serde_json::json!(["10.252.0.0/16"]);
        }
        let tool: crate::tools::FetchTool = serde_json::from_value(call).expect("fetch arguments");
        tool
    };
    let wait = std::time::Duration::from_secs(3);

    let refused = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        arguments(false).run(crate::tools::fetch::ArticleAccess::Remote),
    )
    .await
    .expect("a refusal is immediate")
    .expect_err("no allowance, no request");
    assert!(
        refused.to_string().contains("denied range"),
        "refused for another reason: {refused}"
    );

    match tokio::time::timeout(
        wait,
        arguments(true).run(crate::tools::fetch::ArticleAccess::Remote),
    )
    .await
    {
        Err(_still_connecting) => {}
        Ok(Err(error)) => assert!(
            !error.to_string().contains("denied range"),
            "the allowance did not reach the session fetch: {error}"
        ),
        Ok(Ok(_)) => panic!("nothing answers at the private address"),
    }
}
