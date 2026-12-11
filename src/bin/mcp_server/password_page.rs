//! The one-shot loopback page that collects a typed password (MIK-11321).
//!
//! A password must never pass through the MCP client, so the MCP spec routes
//! it through URL-mode elicitation: the client opens this page in the user's
//! browser and the password goes from the page straight to nab.

use std::io;

use tokio::sync::oneshot;

/// A running password page. Dropping it shuts the listener down.
#[allow(dead_code, reason = "red stage: wired into the login in the fix")]
pub(crate) struct PasswordPage {
    url: String,
}

#[allow(dead_code, reason = "red stage: wired into the login in the fix")]
impl PasswordPage {
    /// Bind a loopback listener and serve the form for `site` and `username`.
    /// The returned receiver yields the password the first valid POST carries.
    pub(crate) async fn start(
        _site: &str,
        _username: &str,
    ) -> io::Result<(Self, oneshot::Receiver<String>)> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "password page not implemented",
        ))
    }

    /// The URL the user opens, token included.
    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn http() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("test client")
    }

    async fn page() -> (PasswordPage, oneshot::Receiver<String>) {
        PasswordPage::start("https://example.com/login", "ann@example.com")
            .await
            .expect("the page starts")
    }

    fn host_of(url: &str) -> String {
        let u = reqwest::Url::parse(url).expect("page url");
        format!(
            "{}:{}",
            u.host_str().expect("host"),
            u.port().expect("port")
        )
    }

    async fn post(url: &str, body: &str) -> reqwest::Response {
        http()
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body.to_owned())
            .send()
            .await
            .expect("post")
    }

    #[tokio::test]
    async fn the_page_is_served_on_loopback_with_the_token_in_the_path() {
        let (page, _rx) = page().await;
        let url = reqwest::Url::parse(page.url()).expect("url");
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        let token = url.path().strip_prefix("/login/").expect("/login/ path");
        assert_eq!(token.len(), 64, "32 random bytes as hex");
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn the_form_carries_the_security_headers_and_escapes_what_it_shows() {
        let (page, _rx) = PasswordPage::start("https://x.test/<b>login</b>", "<i>ann</i>&co")
            .await
            .expect("the page starts");
        let res = http().get(page.url()).send().await.expect("get");
        assert_eq!(res.status(), 200);
        let h = res.headers().clone();
        assert_eq!(h["cache-control"], "no-store");
        let csp = h["content-security-policy"].to_str().expect("csp");
        assert!(csp.contains("default-src 'none'"), "csp: {csp}");
        assert!(csp.contains("form-action 'self'"), "csp: {csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "csp: {csp}");
        assert_eq!(h["referrer-policy"], "no-referrer");
        assert_eq!(h["x-content-type-options"], "nosniff");
        let body = res.text().await.expect("body");
        assert!(body.contains("&lt;b&gt;login&lt;/b&gt;"), "site escaped");
        assert!(
            body.contains("&lt;i&gt;ann&lt;/i&gt;&amp;co"),
            "user escaped"
        );
        assert!(!body.contains("<b>login"), "no raw markup");
        assert!(body.contains("type=\"password\""));
        let token = page.url().rsplit('/').next().expect("token");
        assert!(!body.contains(token), "the token is not echoed in the page");
    }

    #[tokio::test]
    async fn a_wrong_token_a_wrong_method_and_a_wrong_host_are_refused() {
        let (page, mut rx) = page().await;
        let wrong =
            page.url().rsplit_once('/').expect("split").0.to_owned() + "/" + &"0".repeat(64);
        assert_eq!(http().get(&wrong).send().await.expect("get").status(), 404);
        assert_eq!(post(&wrong, "password=x").await.status(), 404);
        let put = http()
            .put(page.url())
            .body("password=x")
            .send()
            .await
            .expect("put");
        assert_eq!(put.status(), 405);
        let rebinding = http()
            .get(page.url())
            .header("host", "evil.example")
            .send()
            .await
            .expect("get");
        assert!(rebinding.status().is_client_error(), "wrong Host refused");
        let cross_origin = http()
            .post(page.url())
            .header("content-type", "application/x-www-form-urlencoded")
            .header("origin", "http://evil.example")
            .body("password=x")
            .send()
            .await
            .expect("post");
        assert!(
            cross_origin.status().is_client_error(),
            "wrong Origin refused"
        );
        let cross_site = http()
            .post(page.url())
            .header("content-type", "application/x-www-form-urlencoded")
            .header("sec-fetch-site", "cross-site")
            .body("password=x")
            .send()
            .await
            .expect("post");
        assert!(cross_site.status().is_client_error(), "cross-site refused");
        assert!(rx.try_recv().is_err(), "nothing was submitted");
        // None of that consumed the slot.
        assert_eq!(post(page.url(), "password=right").await.status(), 200);
        assert_eq!(rx.await.expect("password"), "right");
    }

    #[tokio::test]
    async fn only_form_posts_within_the_size_limit_are_taken() {
        let (page, rx) = page().await;
        let json = http()
            .post(page.url())
            .header("content-type", "application/json")
            .body("{\"password\":\"x\"}")
            .send()
            .await
            .expect("post");
        assert_eq!(json.status(), 415);
        let big = format!("password={}", "a".repeat(8 * 1024));
        assert_eq!(post(page.url(), &big).await.status(), 413);
        let charset = http()
            .post(page.url())
            .header(
                "content-type",
                "application/x-www-form-urlencoded; charset=utf-8",
            )
            .body("username=other&password=p%40ss+word")
            .send()
            .await
            .expect("post");
        assert_eq!(charset.status(), 200, "a charset parameter is fine");
        assert_eq!(rx.await.expect("password"), "p@ss word");
    }

    #[tokio::test]
    async fn an_empty_password_redisplays_the_form_and_keeps_the_slot_open() {
        let (page, rx) = page().await;
        let empty = post(page.url(), "password=").await;
        assert_eq!(empty.status(), 200);
        assert!(
            empty
                .text()
                .await
                .expect("body")
                .contains("type=\"password\"")
        );
        assert_eq!(post(page.url(), "password=hunter2").await.status(), 200);
        assert_eq!(rx.await.expect("password"), "hunter2");
    }

    #[tokio::test]
    async fn the_reply_never_echoes_the_password_and_a_second_post_finds_the_slot_gone() {
        let (page, rx) = page().await;
        let ok = post(page.url(), "password=s3cretvalue").await;
        assert_eq!(ok.status(), 200);
        for (name, value) in ok.headers() {
            assert!(
                !value.to_str().unwrap_or_default().contains("s3cretvalue"),
                "header {name} echoes the password"
            );
        }
        assert!(!ok.text().await.expect("body").contains("s3cretvalue"));
        assert_eq!(rx.await.expect("password"), "s3cretvalue");
        // Use the same host header the listener expects; the listener may be
        // closed by now, which is also "gone".
        if let Ok(again) = http()
            .post(page.url())
            .header("host", host_of(page.url()))
            .header("content-type", "application/x-www-form-urlencoded")
            .body("password=second")
            .send()
            .await
        {
            assert_eq!(again.status(), 410);
        }
    }

    #[tokio::test]
    async fn concurrent_posts_have_exactly_one_winner() {
        let (page, rx) = page().await;
        let url = page.url().to_owned();
        let posts = (0..8).map(|i| {
            let url = url.clone();
            tokio::spawn(async move { post(&url, &format!("password=p{i}")).await.status() })
        });
        let mut ok = 0;
        for p in posts {
            if p.await.expect("join") == 200 {
                ok += 1;
            }
        }
        assert_eq!(ok, 1, "exactly one POST wins");
        assert!(rx.await.expect("password").starts_with('p'));
    }

    #[tokio::test]
    async fn dropping_the_page_closes_the_listener() {
        let (page, _rx) = page().await;
        let addr = host_of(page.url());
        assert!(tokio::net::TcpStream::connect(&addr).await.is_ok());
        drop(page);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            tokio::net::TcpStream::connect(&addr).await.is_err(),
            "the listener is gone after the drop"
        );
    }
}
