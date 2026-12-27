// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Tests for the typed-password login flow (MIK-11321): the password is
//! collected on a loopback page opened by URL-mode elicitation, never by a
//! form-mode elicitation.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rust_mcp_sdk::error::SdkResult;
use rust_mcp_sdk::schema::schema_utils::{
    ClientMessage, MessageFromServer, NotificationFromServer, RequestFromServer, ResultFromClient,
    ServerMessage,
};
use rust_mcp_sdk::schema::{
    ClientJsonrpcResponse, ElicitRequestParams, ElicitResult, ElicitResultAction,
    ElicitResultContent, ElicitResultContentPrimitive, InitializeRequestParams, RequestId,
};
use rust_mcp_sdk::task_store::{ClientTaskStore, ServerTaskStore};
use rust_mcp_sdk::{McpServer, SessionId};

use crate::elicitation::elicit_credentials_within;

/// What the fake client saw.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    /// A form-mode prompt and the names of its fields.
    Form(Vec<String>),
    /// A URL-mode prompt: elicitation id and URL.
    Url { id: String, url: String },
    /// A completion notice for an elicitation id.
    Complete(String),
}

/// How the fake client answers a URL-mode prompt.
#[derive(Clone)]
enum Browser {
    /// Accept at once, then the "user" posts this password a moment later.
    Types(&'static str),
    /// Accept at once, the user never submits.
    OpensButNeverSubmits,
    Declines,
    /// The client never answers.
    Hangs,
}

struct FakeClient {
    url_mode: bool,
    form_mode: bool,
    http_session: bool,
    browser: Browser,
    seen: Mutex<Vec<Seen>>,
}

impl FakeClient {
    fn new(url_mode: bool, http_session: bool, browser: Browser) -> Arc<Self> {
        Arc::new(Self {
            url_mode,
            form_mode: true,
            http_session,
            browser,
            seen: Mutex::new(Vec::new()),
        })
    }

    /// A client that opens URLs but cannot show forms.
    fn url_only() -> Arc<Self> {
        Arc::new(Self {
            url_mode: true,
            form_mode: false,
            http_session: false,
            browser: Browser::Types("hunter2"),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("seen").clone()
    }
}

fn answer(
    action: ElicitResultAction,
    content: Option<BTreeMap<String, ElicitResultContent>>,
) -> ClientMessage {
    ClientMessage::Response(ClientJsonrpcResponse::new(
        RequestId::Integer(1),
        ResultFromClient::ElicitResult(ElicitResult {
            action,
            content,
            meta: None,
        }),
    ))
}

/// The initialize parameters of a client that can show forms and, when
/// `url_mode`, can open URLs too.
fn client_details(url_mode: bool, form_mode: bool) -> InitializeRequestParams {
    let mut elicitation = serde_json::json!({});
    if form_mode {
        elicitation["form"] = serde_json::json!({});
    }
    if url_mode {
        elicitation["url"] = serde_json::json!({});
    }
    serde_json::from_value(serde_json::json!({
        "protocolVersion": rust_mcp_sdk::schema::LATEST_PROTOCOL_VERSION,
        "capabilities": { "elicitation": elicitation },
        "clientInfo": { "name": "fake", "version": "0.0.0" },
    }))
    .expect("client details")
}

fn username_answer() -> ClientMessage {
    let mut content = BTreeMap::new();
    content.insert(
        "username".to_owned(),
        ElicitResultContent::Primitive(ElicitResultContentPrimitive::String(
            "ann@example.com".to_owned(),
        )),
    );
    answer(ElicitResultAction::Accept, Some(content))
}

fn type_into_page_later(target: String, password: &'static str) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let browser = nab::tls::reqwest_builder(nab::tls::Alpn::Http1)
            .no_proxy()
            .build()
            .expect("client");
        let _ = browser
            .post(target)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("password={password}"))
            .send()
            .await;
    });
}

#[async_trait::async_trait]
impl McpServer for FakeClient {
    fn client_info(&self) -> Option<InitializeRequestParams> {
        Some(client_details(self.url_mode, self.form_mode))
    }

    fn session_id(&self) -> Option<SessionId> {
        self.http_session.then(|| "session-1".to_owned())
    }

    async fn send(
        &self,
        message: MessageFromServer,
        _id: Option<RequestId>,
        _wait: Option<Duration>,
    ) -> SdkResult<Option<ClientMessage>> {
        match message {
            MessageFromServer::RequestFromServer(RequestFromServer::ElicitRequest(
                ElicitRequestParams::FormParams(form),
            )) => {
                let names = form.requested_schema.properties.keys().cloned().collect();
                self.seen.lock().expect("seen").push(Seen::Form(names));
                Ok(Some(username_answer()))
            }
            MessageFromServer::RequestFromServer(RequestFromServer::ElicitRequest(
                ElicitRequestParams::UrlParams(asked),
            )) => {
                self.seen.lock().expect("seen").push(Seen::Url {
                    id: asked.elicitation_id.clone(),
                    url: asked.url.clone(),
                });
                match &self.browser {
                    Browser::Types(password) => {
                        type_into_page_later(asked.url.clone(), password);
                        Ok(Some(answer(ElicitResultAction::Accept, None)))
                    }
                    Browser::OpensButNeverSubmits => {
                        Ok(Some(answer(ElicitResultAction::Accept, None)))
                    }
                    Browser::Declines => Ok(Some(answer(ElicitResultAction::Decline, None))),
                    Browser::Hangs => std::future::pending().await,
                }
            }
            MessageFromServer::NotificationFromServer(
                NotificationFromServer::ElicitationCompleteNotification(done),
            ) => {
                self.seen
                    .lock()
                    .expect("seen")
                    .push(Seen::Complete(done.elicitation_id));
                Ok(None)
            }
            other => panic!("unexpected message from the tool: {other:?}"),
        }
    }

    // Everything below is required by the trait and unused by these tests.
    async fn send_batch(
        &self,
        _batch: Vec<ServerMessage>,
        _wait: Option<Duration>,
    ) -> SdkResult<Option<Vec<ClientMessage>>> {
        panic!("not used")
    }
    async fn stderr_message(&self, _line: String) -> SdkResult<()> {
        Ok(())
    }
    fn client_task_store(&self) -> Option<Arc<ClientTaskStore>> {
        Option::None
    }
    fn task_store(&self) -> Option<Arc<ServerTaskStore>> {
        Option::None
    }
    async fn wait_for_initialization(&self) {
        // initialised from the start
    }
    async fn update_auth_info(&self, _info: Option<rust_mcp_sdk::auth::AuthInfo>) {
        // no auth in these tests
    }
    async fn auth_info_cloned(&self) -> Option<rust_mcp_sdk::auth::AuthInfo> {
        Option::None
    }
    async fn auth_info(
        &self,
    ) -> tokio::sync::RwLockReadGuard<'_, Option<rust_mcp_sdk::auth::AuthInfo>> {
        panic!("not used")
    }
    fn server_info(&self) -> &rust_mcp_sdk::schema::InitializeResult {
        panic!("not used")
    }
    async fn set_client_details(&self, _details: InitializeRequestParams) -> SdkResult<()> {
        panic!("not used")
    }
    async fn start(self: Arc<Self>) -> SdkResult<()> {
        panic!("not used")
    }
}

const SITE: &str = "https://example.com/login";

async fn collect(
    client: &Arc<FakeClient>,
    deadline: Duration,
) -> Result<(String, zeroize::Zeroizing<String>), String> {
    let runtime: Arc<dyn McpServer> = client.clone();
    elicit_credentials_within(Some(&runtime), SITE, deadline)
        .await
        .map_err(|e| e.to_string())
}

fn only_url(seen: &[Seen]) -> (String, String) {
    let urls: Vec<_> = seen
        .iter()
        .filter_map(|s| match s {
            Seen::Url { id, url } => Some((id.clone(), url.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(urls.len(), 1, "exactly one URL-mode prompt: {seen:?}");
    urls.into_iter().next().expect("one url")
}

async fn listener_is_closed(url: &str) -> bool {
    let u = reqwest::Url::parse(url).expect("url");
    let addr = format!(
        "{}:{}",
        u.host_str().expect("host"),
        u.port().expect("port")
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    tokio::net::TcpStream::connect(addr).await.is_err()
}

#[tokio::test]
async fn a_typed_password_is_collected_on_a_url_mode_page_never_in_a_form() {
    let client = FakeClient::new(true, false, Browser::Types("hunter2"));
    let (username, password) = collect(&client, Duration::from_secs(10))
        .await
        .expect("the login details");
    assert_eq!(
        (username.as_str(), password.as_str()),
        ("ann@example.com", "hunter2")
    );

    let seen = client.seen();
    for s in &seen {
        if let Seen::Form(fields) = s {
            assert!(
                !fields.iter().any(|f| f.to_lowercase().contains("pass")),
                "a form-mode prompt asked for a password: {fields:?}"
            );
        }
    }
    let (id, url) = only_url(&seen);
    assert!(url.starts_with("http://127.0.0.1:"), "loopback page: {url}");
    // The username is non-secret and may be asked in form mode (ELICIT.3).
    assert!(seen.contains(&Seen::Form(vec!["username".to_owned()])));
    // One completion notice, carrying the elicitation id, not the token.
    assert_eq!(
        seen.iter()
            .filter(|s| matches!(s, Seen::Complete(_)))
            .count(),
        1
    );
    assert!(seen.contains(&Seen::Complete(id.clone())));
    let token = url.rsplit('/').next().expect("token");
    assert!(
        !id.contains(token),
        "the elicitation id must not leak the token"
    );
    assert!(
        listener_is_closed(&url).await,
        "the page is gone after the login"
    );
}

#[tokio::test]
async fn a_client_without_url_mode_gets_a_clear_error_and_no_prompt_at_all() {
    let client = FakeClient::new(false, false, Browser::Types("hunter2"));
    let error = collect(&client, Duration::from_secs(5))
        .await
        .expect_err("refused");
    assert!(error.contains("1Password"), "{error}");
    assert!(error.to_lowercase().contains("cookies"), "{error}");
    assert!(error.contains("URL-mode"), "{error}");
    assert!(
        client.seen().is_empty(),
        "nothing was asked: {:?}",
        client.seen()
    );
}

#[tokio::test]
async fn a_streamable_http_session_is_refused_before_any_listener_or_prompt() {
    let client = FakeClient::new(true, true, Browser::Types("hunter2"));
    let error = collect(&client, Duration::from_secs(5))
        .await
        .expect_err("refused");
    assert!(error.contains("stdio"), "{error}");
    assert!(error.contains("1Password"), "{error}");
    assert!(
        client.seen().is_empty(),
        "nothing was asked: {:?}",
        client.seen()
    );
}

#[tokio::test]
async fn a_client_that_only_opens_urls_is_refused_before_any_prompt() {
    let client = FakeClient::url_only();
    let error = collect(&client, Duration::from_secs(5))
        .await
        .expect_err("refused");
    assert!(error.contains("form-mode"), "{error}");
    assert!(error.contains("1Password"), "{error}");
    assert!(
        client.seen().is_empty(),
        "nothing was asked: {:?}",
        client.seen()
    );
}

#[tokio::test]
async fn a_login_url_without_a_web_origin_is_refused_before_any_prompt() {
    let client = FakeClient::new(true, false, Browser::Types("hunter2"));
    let runtime: Arc<dyn McpServer> = client.clone();
    for url in ["not a url", "file:///etc/passwd", "ftp://example.com/"] {
        let error = elicit_credentials_within(Some(&runtime), url, Duration::from_secs(5))
            .await
            .expect_err("refused");
        assert!(error.to_string().contains("http or https"), "{error}");
    }
    assert!(
        client.seen().is_empty(),
        "nothing was asked: {:?}",
        client.seen()
    );
}

#[tokio::test]
async fn declining_the_page_ends_the_login_and_closes_the_listener() {
    let client = FakeClient::new(true, false, Browser::Declines);
    let error = collect(&client, Duration::from_secs(5))
        .await
        .expect_err("declined");
    assert!(error.to_lowercase().contains("cancel"), "{error}");
    let (_, url) = only_url(&client.seen());
    assert!(listener_is_closed(&url).await);
    assert!(!client.seen().iter().any(|s| matches!(s, Seen::Complete(_))));
}

#[tokio::test]
async fn an_unanswered_prompt_times_out_and_closes_the_listener() {
    let client = FakeClient::new(true, false, Browser::Hangs);
    let error = collect(&client, Duration::from_millis(400))
        .await
        .expect_err("timed out");
    assert!(error.to_lowercase().contains("timed out"), "{error}");
    let (_, url) = only_url(&client.seen());
    assert!(listener_is_closed(&url).await);
}

#[tokio::test]
async fn an_accepted_prompt_keeps_waiting_for_the_password_until_the_deadline() {
    let client = FakeClient::new(true, false, Browser::OpensButNeverSubmits);
    let started = std::time::Instant::now();
    let error = collect(&client, Duration::from_millis(600))
        .await
        .expect_err("timed out");
    assert!(
        started.elapsed() >= Duration::from_millis(550),
        "gave up early"
    );
    assert!(error.to_lowercase().contains("timed out"), "{error}");
    let (_, url) = only_url(&client.seen());
    assert!(listener_is_closed(&url).await);
}

#[tokio::test]
async fn dropping_the_login_future_closes_the_listener() {
    let client = FakeClient::new(true, false, Browser::Hangs);
    let runtime: Arc<dyn McpServer> = client.clone();
    let attempt = tokio::time::timeout(
        Duration::from_millis(400),
        elicit_credentials_within(Some(&runtime), SITE, Duration::from_secs(30)),
    )
    .await;
    assert!(
        attempt.is_err(),
        "the login was still waiting when it was dropped"
    );
    let (_, url) = only_url(&client.seen());
    assert!(listener_is_closed(&url).await);
}
