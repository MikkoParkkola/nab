//! Tests of the `--stealth` route's host guard and redirect text (MIK-6365).

use super::*;

fn list(entries: &[&str]) -> Vec<String> {
    entries.iter().map(|entry| (*entry).to_owned()).collect()
}

#[test]
fn a_host_matches_an_entry_exactly_or_below_it_and_nothing_else() {
    let allowed = list(&["example.com", "docs.partner.test"]);
    for host in [
        "example.com",
        "EXAMPLE.com",
        "www.example.com",
        "a.b.example.com",
        "example.com.",
        "docs.partner.test",
        "x.docs.partner.test",
    ] {
        assert!(host_listed(&allowed, host), "{host} should match");
    }
    for host in [
        "evil-example.com",
        "xexample.com",
        "example.com.evil.test",
        "partner.test",
        "example.org",
        "",
    ] {
        assert!(!host_listed(&allowed, host), "{host} must not match");
    }
}

#[test]
fn an_empty_list_matches_nothing_not_even_the_built_in_domain() {
    assert!(!host_listed(&[], "www.linkedin.com"));
    assert!(!host_listed(&[], "example.com"));
}

#[test]
fn the_guard_refuses_everything_the_list_does_not_hold() {
    let allowed = list(&["example.com"]);
    let refused = [
        (
            "https://www.linkedin.com/in/x",
            "not on NAB_STEALTH_ALLOWLIST",
        ),
        ("https://other.test/", "not on NAB_STEALTH_ALLOWLIST"),
        ("http://example.com/", "not https"),
        ("https://ada:secret@example.com/", "user info"),
        ("not a url", "not a URL"),
    ];
    for (url, reason) in refused {
        let message = stealth_refusal(&allowed, url).unwrap_or_default();
        assert!(
            message.starts_with("--stealth: refused,"),
            "{url}: {message}"
        );
        assert!(message.contains(reason), "{url}: {message}");
        assert!(!message.contains("secret"), "{message}");
    }
    assert_eq!(
        stealth_refusal(&allowed, "https://www.example.com/a?b=c"),
        None
    );
}

#[test]
fn with_an_empty_list_the_guard_refuses_linkedin_too() {
    let message = stealth_refusal(&[], "https://www.linkedin.com/in/x").unwrap_or_default();
    assert!(
        message.contains("not on NAB_STEALTH_ALLOWLIST"),
        "{message}"
    );
}

#[tokio::test]
async fn the_stealth_route_refuses_before_any_connection() {
    // None of these hosts can be reached from a test: the refusal is the guard's.
    for url in [
        "https://www.linkedin.com/in/x",
        "https://unlisted.test/",
        "http://listed.test/",
        "https://user:pw@listed.test/",
    ] {
        let error = request_impersonated_for(&list(&["listed.test"]), url, None)
            .await
            .err()
            .expect("must refuse");
        let text = error.to_string();
        assert!(text.starts_with("--stealth: refused,"), "{url}: {text}");
        assert!(!text.contains("pw"), "{text}");
    }
}

#[test]
fn a_redirect_is_named_by_status_scheme_and_host_only() {
    let text = stealth_redirect_text(
        StatusCode::FOUND,
        "https://ada:secret@other.example:8443/private/path?token=abc#frag",
    );
    assert!(text.contains("302"), "{text}");
    assert!(text.contains("https://other.example:8443"), "{text}");
    for leaked in ["secret", "ada", "/private", "token", "frag"] {
        assert!(!text.contains(leaked), "{leaked} in {text}");
    }
    // The text tells what to do next.
    assert!(text.contains("NAB_STEALTH_ALLOWLIST"), "{text}");
}

#[test]
fn the_existing_route_keeps_its_built_in_guard_and_its_message() {
    assert!(needs_impersonation("https://www.linkedin.com/in/someuser"));
    assert!(!needs_impersonation("https://listed.test/"));
}
