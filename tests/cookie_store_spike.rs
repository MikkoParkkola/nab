//! MIK-11441 step 2, spike: what `cookie_store` 0.22 does with browser-import rows.
//!
//! This file observes; it is the first commit of step 2 and is replaced by the
//! real tests. Each case prints `case: result` (run with `--nocapture`) and
//! asserts what a reading of the crate source predicts, so a wrong reading
//! fails loudly. Facts the design relies on: the store has no `__Secure-` or
//! `__Host-` rule (the importer must apply them), Secure is judged at send time
//! and not at insert time, and a host-only row and a Domain row for the same
//! host, path and name share one slot.

use cookie_store::{CookieStore, RawCookie};
use url::Url;

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

fn raw(s: &str) -> RawCookie<'static> {
    RawCookie::parse(s.to_owned()).unwrap()
}

fn wire(store: &CookieStore, at: &str) -> String {
    store
        .get_request_values(&url(at))
        .map(|(n, v)| format!("{n}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn insert(store: &mut CookieStore, row: &str, first: &str) -> String {
    format!("{:?}", store.insert_raw(&raw(row), &url(first)))
}

#[test]
fn spike_prefix_rows_are_not_judged_by_the_store() {
    let first = "https://www.example.com/a/start";
    let cases = [
        ("secure prefix, no Secure", "__Secure-a=1; Path=/"),
        ("secure prefix, Secure", "__Secure-a=1; Secure; Path=/"),
        ("host prefix valid", "__Host-a=1; Secure; Path=/"),
        ("host prefix with Domain", "__Host-a=1; Secure; Path=/; Domain=example.com"),
        ("host prefix, path /a", "__Host-a=1; Secure; Path=/a"),
        ("host prefix, no Path", "__Host-a=1; Secure"),
    ];
    for (label, row) in cases {
        let mut store = CookieStore::new();
        let result = insert(&mut store, row, first);
        eprintln!("{label}: insert={result} wire_https={}", wire(&store, first));
        assert!(result.starts_with("Ok"), "{label}: store judged a prefix row: {result}");
    }
}

#[test]
fn spike_secure_is_judged_when_sending() {
    let mut store = CookieStore::new();
    let on_http = insert(&mut store, "s=1; Secure; Path=/", "http://www.example.com/");
    eprintln!("secure row from an http first url: insert={on_http}");
    eprintln!("wire http={:?} https={:?}", wire(&store, "http://www.example.com/"), wire(&store, "https://www.example.com/"));
    assert!(on_http.starts_with("Ok"));
    assert_eq!(wire(&store, "http://www.example.com/"), "");
    assert_eq!(wire(&store, "https://www.example.com/"), "s=1");
}

#[test]
fn spike_host_only_and_domain_rows_share_a_slot() {
    let first = "https://www.example.com/a/start";
    let mut store = CookieStore::new();
    insert(&mut store, "sid=host; Path=/", first);
    let second = insert(&mut store, "sid=domain; Domain=www.example.com; Path=/", first);
    eprintln!("same host: second insert={second} wire={:?}", wire(&store, first));
    assert!(second.contains("UpdatedExisting"), "{second}");
    assert_eq!(wire(&store, first), "sid=domain");

    // A parent-domain row is a different slot: both rows survive.
    let mut store = CookieStore::new();
    insert(&mut store, "sid=host; Path=/", first);
    let parent = insert(&mut store, "sid=parent; Domain=example.com; Path=/", first);
    eprintln!("parent domain: insert={parent} wire={:?}", wire(&store, first));
    assert!(parent.contains("Inserted"), "{parent}");
    assert_eq!(store.iter_unexpired().count(), 2);
}

#[test]
fn spike_server_updates_and_deletions() {
    let first = "https://www.example.com/a/start";
    let mut store = CookieStore::new();
    insert(&mut store, "sid=host; Path=/", first);

    // Deleting with the parent Domain names a different slot: the host-only row stays.
    let parent_delete = format!(
        "{:?}",
        store.parse("sid=; Max-Age=0; Domain=example.com; Path=/", &url(first))
    );
    eprintln!("parent-domain delete: {parent_delete} wire={:?}", wire(&store, first));
    assert_eq!(wire(&store, first), "sid=host");

    // Deleting with no Domain names the same slot.
    let same_delete = format!("{:?}", store.parse("sid=; Max-Age=0; Path=/", &url(first)));
    eprintln!("same-host delete: {same_delete} wire={:?}", wire(&store, first));
    assert!(same_delete.contains("ExpiredExisting"), "{same_delete}");
    assert_eq!(wire(&store, first), "");

    // A rejected update (a Domain the response host does not match) leaves the row alone.
    let mut store = CookieStore::new();
    insert(&mut store, "sid=host; Path=/", first);
    let rejected = format!("{:?}", store.parse("sid=evil; Domain=other.example; Path=/", &url(first)));
    eprintln!("rejected update: {rejected} wire={:?}", wire(&store, first));
    assert!(rejected.starts_with("Err"), "{rejected}");
    assert_eq!(wire(&store, first), "sid=host");
}

#[test]
fn spike_paths_order_session_and_expiry() {
    let first = "https://www.example.com/a/start";
    let mut store = CookieStore::new();
    insert(&mut store, "n=root; Path=/", first);
    insert(&mut store, "n=deep; Path=/a", first);
    eprintln!("two paths, same name, /a/start: wire={:?}", wire(&store, first));
    assert_eq!(store.iter_unexpired().count(), 2);

    let mut store = CookieStore::new();
    insert(&mut store, "p=1; Path=/a", first);
    eprintln!("path /a: /a/deep={:?} /ab/next={:?} /b/next={:?}", wire(&store, "https://www.example.com/a/deep"), wire(&store, "https://www.example.com/ab/next"), wire(&store, "https://www.example.com/b/next"));
    assert_eq!(wire(&store, "https://www.example.com/a/deep"), "p=1");
    assert_eq!(wire(&store, "https://www.example.com/ab/next"), "");
    assert_eq!(wire(&store, "https://www.example.com/b/next"), "");

    let mut store = CookieStore::new();
    let session = insert(&mut store, "s=1; Path=/", first);
    let expired = insert(&mut store, "e=1; Path=/; Max-Age=0", first);
    let dotted = insert(&mut store, "d=1; Path=/; Domain=.example.com", first);
    eprintln!("session={session} expired={expired} dotted-domain={dotted} wire={:?}", wire(&store, first));
    assert!(session.starts_with("Ok"));
    assert!(expired.starts_with("Err"), "{expired}");
}
