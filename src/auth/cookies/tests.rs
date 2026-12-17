// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0

//! Tests for browser cookie extraction, crypto, and DB parsing.

#[cfg(target_os = "macos")]
use super::lock_ignoring_poison;
#[cfg(target_os = "macos")]
use super::macos_chromium_roots;
use super::{
    CookieSource, KeychainInteraction, KeychainKeyCache, chromium_cookie_paths_under, crypto::*,
    db::*, keychain_interaction_from_env_os_value, keychain_interaction_from_env_value,
    load_cookie_domain_tag_if_needed, load_cookie_key_cached, load_cookie_key_if_needed,
};

// ─── Test helpers ─────────────────────────────────────────────────────────────

/// A scoped row on `.example.com` with the given stored value and blob.
fn scoped_row(name: &str, value: &str, blob: Vec<u8>) -> ScopedRow {
    ScopedRow {
        name: name.into(),
        value: value.into(),
        encrypted_bytes: blob,
        host_key: ".example.com".into(),
        path: "/".into(),
        expires_utc: 0,
        is_secure: false,
        creation_utc: 1,
        is_httponly: false,
        samesite: -1,
    }
}

/// Build a valid v10-encrypted blob from `inner_plaintext` using the same
/// cipher parameters that Chromium uses, for round-trip testing.
///
/// `inner_plaintext` is what is placed directly inside the AES envelope.
/// For schema-v24 blobs the caller should prepend 32 SHA-256 bytes itself.
fn encrypt_v10(inner_plaintext: &[u8], key: &[u8]) -> Vec<u8> {
    use aes::Aes128;
    use cbc::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
    type Aes128CbcEnc = cbc::Encryptor<Aes128>;

    let out_len = inner_plaintext.len() + 16;
    let mut out = vec![0u8; out_len];
    let enc = Aes128CbcEnc::new_from_slices(key, &AES_CBC_IV).unwrap();
    let ciphertext = enc
        .encrypt_padded_b2b::<Pkcs7>(inner_plaintext, &mut out)
        .expect("output buffer is always large enough");

    let mut blob = V10_PREFIX.to_vec();
    blob.extend_from_slice(ciphertext);
    blob
}

/// Build a v24+ blob: `v10` + AES-CBC(`SHA-256(host_key)` + `value`).
fn encrypt_v10_v24(value: &[u8], key: &[u8], host_key: &str) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut inner = Sha256::digest(host_key.as_bytes()).to_vec();
    inner.extend_from_slice(value);
    encrypt_v10(&inner, key)
}

// ─── CookieSource metadata ────────────────────────────────────────────────────

#[test]
fn cookie_source_variants_are_distinct() {
    let sources = [
        CookieSource::Chrome,
        CookieSource::Firefox,
        CookieSource::Brave,
        CookieSource::Safari,
    ];
    for (i, a) in sources.iter().enumerate() {
        for (j, b) in sources.iter().enumerate() {
            if i != j {
                assert_ne!(
                    format!("{a:?}"),
                    format!("{b:?}"),
                    "variants {i} and {j} should differ"
                );
            }
        }
    }
}

#[test]
fn from_browser_name_maps_known_browsers_consistently() {
    assert!(matches!(
        CookieSource::from_browser_name("brave"),
        CookieSource::Brave
    ));
    assert!(matches!(
        CookieSource::from_browser_name("chrome"),
        CookieSource::Chrome
    ));
    assert!(matches!(
        CookieSource::from_browser_name("firefox"),
        CookieSource::Firefox
    ));
    assert!(matches!(
        CookieSource::from_browser_name("safari"),
        CookieSource::Safari
    ));
}

#[test]
fn from_browser_name_uses_chrome_family_fallback_for_edge_and_unknown() {
    assert!(matches!(
        CookieSource::from_browser_name("edge"),
        CookieSource::Chrome
    ));
    assert!(matches!(
        CookieSource::from_browser_name("dia"),
        CookieSource::Chrome
    ));
    assert!(matches!(
        CookieSource::from_browser_name("unknown"),
        CookieSource::Chrome
    ));
}

#[test]
fn keychain_service_brave_and_chrome_are_nonempty() {
    assert_ne!(CookieSource::Brave.keychain_service(), "");
    assert_ne!(CookieSource::Chrome.keychain_service(), "");
}

#[test]
fn keychain_service_firefox_safari_are_empty() {
    assert_eq!(CookieSource::Firefox.keychain_service(), "");
    assert_eq!(CookieSource::Safari.keychain_service(), "");
}

#[cfg(target_os = "macos")]
#[test]
fn completed_chromium_native_lookup_is_authoritative_on_macos() {
    assert!(
        CookieSource::Chrome.native_cookie_result_is_authoritative(),
        "Chrome must not retry through a second prompt-capable implementation"
    );
    assert!(
        CookieSource::Brave.native_cookie_result_is_authoritative(),
        "Brave must not retry through a second prompt-capable implementation"
    );
    assert!(!CookieSource::Firefox.native_cookie_result_is_authoritative());
    assert!(!CookieSource::Safari.native_cookie_result_is_authoritative());
}

#[cfg(target_os = "macos")]
#[test]
fn repeated_chromium_native_errors_never_launch_python_fallback() {
    use super::{NativeRows, python_may_stand_in};
    // A failed native read of a macOS Chromium store is authoritative: Python
    // may not stand in, whatever the interaction setting (it could prompt again).
    for _ in 0..2 {
        let fallback_allowed = !CookieSource::Chrome.native_cookie_result_is_authoritative();
        assert!(!python_may_stand_in(NativeRows::Failed, fallback_allowed));
    }
}

#[test]
fn chromium_paths_cover_default_network_and_named_profiles() {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = temp.path().join("Chrome");
    for relative in [
        "Default/Cookies",
        "Default/Network/Cookies",
        "Profile 1/Cookies",
        "Profile 2/Network/Cookies",
        "Profile 10/Cookies",
        "Guest Profile/Cookies",
        "Alpha Profile/Cookies",
    ] {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().expect("cookie parent")).expect("profile dir");
        std::fs::write(path, b"sqlite placeholder").expect("cookie db placeholder");
    }
    std::fs::create_dir_all(root.join("System Profile")).expect("unrelated profile dir");

    let paths = chromium_cookie_paths_under(std::slice::from_ref(&root));
    for relative in [
        "Default/Cookies",
        "Default/Network/Cookies",
        "Profile 1/Cookies",
        "Profile 2/Network/Cookies",
        "Profile 10/Cookies",
        "Guest Profile/Cookies",
        "Alpha Profile/Cookies",
    ] {
        assert!(paths.contains(&root.join(relative)), "missing {relative}");
    }
    assert_eq!(paths.len(), 7, "only real cookie databases are returned");
    assert_eq!(paths[0], root.join("Default/Cookies"));
    assert_eq!(paths[1], root.join("Default/Network/Cookies"));
    assert_eq!(paths[2], root.join("Guest Profile/Cookies"));
    assert_eq!(paths[3], root.join("Profile 1/Cookies"));
    assert_eq!(paths[4], root.join("Profile 2/Network/Cookies"));
    assert_eq!(paths[5], root.join("Profile 10/Cookies"));
    assert_eq!(paths[6], root.join("Alpha Profile/Cookies"));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_chromium_roots_cover_supported_channels_in_priority_order() {
    let app_support = std::path::Path::new("/Library/Application Support");

    assert_eq!(
        macos_chromium_roots(app_support, CookieSource::Chrome),
        [
            "Google/Chrome",
            "Google/Chrome Beta",
            "Google/Chrome Dev",
            "Google/Chrome Canary",
            "Chromium",
        ]
        .map(|path| app_support.join(path))
    );
    assert_eq!(
        macos_chromium_roots(app_support, CookieSource::Brave),
        [
            "BraveSoftware/Brave-Browser",
            "BraveSoftware/Brave-Browser-Beta",
            "BraveSoftware/Brave-Browser-Dev",
            "BraveSoftware/Brave-Browser-Nightly",
        ]
        .map(|path| app_support.join(path))
    );
}

#[test]
fn the_profile_scan_stops_at_the_first_usable_profile() {
    use super::{ScopedCookie, profile_ends_scan};
    let cookie = |path: &str| ScopedCookie {
        name: "session".into(),
        value: "v".into(),
        host_key: "example.com".into(),
        path: path.into(),
        expires_utc: 0,
        is_secure: false,
        creation_utc: 1,
        is_httponly: false,
        samesite: -1,
    };
    let now = 13_000_000_000_000_000;
    let url: url::Url = "http://example.com/a".parse().unwrap();
    // A request stops at the first profile holding a cookie it may send.
    assert!(!profile_ends_scan(Some(&url), &[], now));
    assert!(!profile_ends_scan(Some(&url), &[cookie("/other")], now));
    assert!(profile_ends_scan(Some(&url), &[cookie("/a")], now));
    // An export stops at the first profile holding any readable cookie, so two
    // browser identities are never merged into one file.
    assert!(!profile_ends_scan(None, &[], now));
    assert!(profile_ends_scan(None, &[cookie("/other")], now));
}

#[test]
fn successful_keychain_key_is_loaded_once_per_service() {
    let cache = std::sync::Mutex::new(KeychainKeyCache::default());
    let calls = std::cell::Cell::new(0);

    for _ in 0..2 {
        let key = load_cookie_key_cached(
            &cache,
            "Chrome Safe Storage",
            KeychainInteraction::Allow,
            || {
                calls.set(calls.get() + 1);
                Ok(vec![7; 16])
            },
        )
        .expect("derived key should load");
        assert_eq!(key, vec![7; 16]);
    }

    assert_eq!(calls.get(), 1, "the same service must prompt at most once");
}

#[test]
fn interactive_keychain_failure_is_not_retried_in_process() {
    let cache = std::sync::Mutex::new(KeychainKeyCache::default());
    let calls = std::cell::Cell::new(0);

    for _ in 0..2 {
        let error = load_cookie_key_cached(
            &cache,
            "Chrome Safe Storage",
            KeychainInteraction::Allow,
            || {
                calls.set(calls.get() + 1);
                Err(anyhow::anyhow!("approval denied"))
            },
        )
        .expect_err("denied lookup must remain unavailable");
        assert!(error.to_string().contains("approval denied"));
    }

    assert_eq!(calls.get(), 1, "a denial must not trigger another prompt");
}

#[test]
fn noninteractive_failure_does_not_block_later_interactive_lookup() {
    let cache = std::sync::Mutex::new(KeychainKeyCache::default());
    let calls = std::cell::Cell::new(0);

    load_cookie_key_cached(
        &cache,
        "Chrome Safe Storage",
        KeychainInteraction::Never,
        || {
            calls.set(calls.get() + 1);
            Err(anyhow::anyhow!("interaction disabled"))
        },
    )
    .expect_err("noninteractive lookup should fail closed");

    let key = load_cookie_key_cached(
        &cache,
        "Chrome Safe Storage",
        KeychainInteraction::Allow,
        || {
            calls.set(calls.get() + 1);
            Ok(vec![9; 16])
        },
    )
    .expect("explicit interactive lookup should still be attempted");

    assert_eq!(key, vec![9; 16]);
    assert_eq!(calls.get(), 2);
}

#[test]
fn browser_keychain_services_have_independent_cache_entries() {
    let cache = std::sync::Mutex::new(KeychainKeyCache::default());
    let calls = std::cell::Cell::new(0);

    for service in ["Chrome Safe Storage", "Brave Safe Storage"] {
        load_cookie_key_cached(&cache, service, KeychainInteraction::Allow, || {
            calls.set(calls.get() + 1);
            Ok(vec![calls.get() as u8; 16])
        })
        .expect("each browser key should load");
    }

    assert_eq!(calls.get(), 2, "distinct services must not share keys");
}

#[test]
fn concurrent_keychain_load_is_single_flight_per_service() {
    let cache = std::sync::Arc::new(std::sync::Mutex::new(KeychainKeyCache::default()));
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let mut handles = Vec::new();

    for _ in 0..2 {
        let cache = std::sync::Arc::clone(&cache);
        let calls = std::sync::Arc::clone(&calls);
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            load_cookie_key_cached(
                &cache,
                "Chrome Safe Storage",
                KeychainInteraction::Allow,
                || {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    Ok(vec![3; 16])
                },
            )
            .expect("derived key")
        }));
    }
    barrier.wait();

    for handle in handles {
        assert_eq!(handle.join().expect("loader thread"), vec![3; 16]);
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn keychain_interaction_policy_defaults_to_allow_and_fails_closed_when_configured() {
    for value in [None, Some(""), Some("allow"), Some("true"), Some("1")] {
        assert_eq!(
            keychain_interaction_from_env_value(value),
            KeychainInteraction::Allow,
            "value {value:?} should preserve explicit CLI behavior"
        );
    }
    for value in [
        Some("never"),
        Some("false"),
        Some("0"),
        Some("off"),
        Some("typo"),
    ] {
        assert_eq!(
            keychain_interaction_from_env_value(value),
            KeychainInteraction::Never,
            "configured value {value:?} must not unexpectedly allow UI"
        );
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_keychain_interaction_value_fails_closed() {
    use std::os::unix::ffi::OsStringExt;

    let value = std::ffi::OsString::from_vec(vec![0xff]);
    assert_eq!(
        keychain_interaction_from_env_os_value(Some(value.as_os_str())),
        KeychainInteraction::Never
    );
}

#[cfg(target_os = "macos")]
#[test]
fn keychain_serialization_recovers_after_mutex_poisoning() {
    let mutex = std::sync::Arc::new(std::sync::Mutex::new(()));
    let poisoner = std::sync::Arc::clone(&mutex);
    let _ = std::thread::spawn(move || {
        let _guard = poisoner.lock().expect("initial lock");
        panic!("controlled mutex poisoning");
    })
    .join();

    let _guard = lock_ignoring_poison(&mutex);
}

#[test]
fn mixed_plaintext_and_encrypted_rows_require_a_successful_key_read() {
    let err = load_cookie_key_if_needed(true, KeychainInteraction::Never, || {
        Err(anyhow::anyhow!("Keychain interaction is not allowed"))
    })
    .expect_err("encrypted rows must preserve the key-read failure");
    assert!(err.to_string().contains("interaction is not allowed"));
}

#[test]
fn plaintext_rows_skip_keychain_loading() {
    let key = load_cookie_key_if_needed(false, KeychainInteraction::Never, || {
        panic!("plaintext rows must not read Keychain")
    })
    .expect("plaintext rows should not need a key");
    assert!(key.is_none());
}

#[test]
fn interactive_mixed_rows_retain_plaintext_when_key_read_fails() {
    let rows = vec![
        scoped_row("plain", "available", Vec::new()),
        scoped_row("session", "", vec![1, 2, 3]),
    ];
    let key = load_cookie_key_if_needed(true, KeychainInteraction::Allow, || {
        Err(anyhow::anyhow!("interactive Keychain read failed"))
    })
    .expect("interactive mode should preserve recoverable plaintext rows");
    let (cookies, sealed) = decrypt_scoped_rows(rows, key.as_deref(), false);

    assert_eq!(cookies.len(), 1);
    assert_eq!(cookies[0].name, "plain");
    assert_eq!(cookies[0].value, "available");
    assert_eq!(sealed.len(), 1, "the encrypted row is scope-only");
    assert_eq!(sealed[0].name, "session");
}

#[test]
fn interactive_schema_failure_skips_encrypted_rows_without_losing_plaintext() {
    let domain_tag = load_cookie_domain_tag_if_needed(true, KeychainInteraction::Allow, || {
        Err(anyhow::anyhow!("schema query failed"))
    })
    .expect("interactive mode may preserve plaintext rows after schema failure");
    assert!(domain_tag.is_none());

    let rows = vec![
        scoped_row("plain", "available", Vec::new()),
        scoped_row("session", "", vec![1, 2, 3]),
    ];
    let (cookies, _) = decrypt_scoped_rows(rows, None, domain_tag.unwrap_or(false));
    assert_eq!(cookies.len(), 1);
    assert_eq!(cookies[0].name, "plain");
    assert_eq!(cookies[0].value, "available");
}

#[test]
fn noninteractive_schema_failure_is_preserved() {
    let err = load_cookie_domain_tag_if_needed(true, KeychainInteraction::Never, || {
        Err(anyhow::anyhow!("schema query failed"))
    })
    .expect_err("non-interactive extraction must fail closed on unknown schema");
    assert!(err.to_string().contains("schema query failed"));
}

#[cfg(target_os = "macos")]
#[test]
fn cookie_paths_use_macos_locations() {
    let app_support = dirs::config_dir().expect("macOS should expose Application Support");
    let home = dirs::home_dir().expect("home directory should be available");

    assert_eq!(
        CookieSource::Brave.cookie_path().unwrap(),
        app_support.join("BraveSoftware/Brave-Browser/Default/Cookies")
    );
    assert_eq!(
        CookieSource::Chrome.cookie_path().unwrap(),
        app_support.join("Google/Chrome/Default/Cookies")
    );
    assert_eq!(
        CookieSource::Firefox.cookie_path().unwrap(),
        app_support.join("Firefox/Profiles")
    );
    assert_eq!(
        CookieSource::Safari.cookie_path().unwrap(),
        home.join("Library/Cookies/Cookies.binarycookies")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn cookie_paths_use_linux_locations() {
    let config_dir = dirs::config_dir().expect("Linux should expose ~/.config");
    let home = dirs::home_dir().expect("home directory should be available");

    assert_eq!(
        CookieSource::Brave.cookie_path().unwrap(),
        config_dir.join("BraveSoftware/Brave-Browser/Default/Cookies")
    );
    assert_eq!(
        CookieSource::Chrome.cookie_path().unwrap(),
        config_dir.join("google-chrome/Default/Cookies")
    );
    assert_eq!(
        CookieSource::Firefox.cookie_path().unwrap(),
        home.join(".mozilla/firefox")
    );
    assert!(
        CookieSource::Safari.cookie_path().is_none(),
        "Safari should not advertise a Linux cookie store"
    );
}

#[cfg(target_os = "windows")]
#[test]
fn cookie_paths_use_windows_locations() {
    let local_data = dirs::data_local_dir().expect("Windows should expose LocalAppData");
    let config_dir = dirs::config_dir().expect("Windows should expose AppData/Roaming");

    assert_eq!(
        CookieSource::Brave.cookie_path().unwrap(),
        local_data.join("BraveSoftware/Brave-Browser/User Data/Default/Cookies")
    );
    assert_eq!(
        CookieSource::Chrome.cookie_path().unwrap(),
        local_data.join("Google/Chrome/User Data/Default/Cookies")
    );
    assert_eq!(
        CookieSource::Firefox.cookie_path().unwrap(),
        config_dir.join("Mozilla/Firefox/Profiles")
    );
    assert!(
        CookieSource::Safari.cookie_path().is_none(),
        "Safari should not advertise a Windows cookie store"
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn non_macos_keychain_lookup_returns_fallback_error() {
    let err = CookieSource::Chrome
        .get_keychain_key_with_interaction(KeychainInteraction::Allow)
        .expect_err("non-macOS should not attempt native keychain lookup");
    assert!(
        err.to_string().contains("Python cookie fallback"),
        "error should direct callers toward the Python fallback: {err}"
    );
}

// ─── PBKDF2 key derivation ────────────────────────────────────────────────────

#[test]
fn derive_cookie_key_known_vector() {
    // GIVEN: password "peanuts" (known test vector matching Python browser_cookie3 output)
    let password = b"peanuts";

    // WHEN: key is derived with Chrome parameters
    let key = derive_cookie_key(password).expect("key derivation must succeed");

    // THEN: key matches the browser_cookie3-compatible reference bytes
    assert_eq!(key.len(), CHROME_KEY_LEN, "derived key must be 16 bytes");
    assert_eq!(hex::encode(key), "d9a09d499b4e1b7461f28e67972c6dbd");
}

#[test]
fn derive_cookie_key_empty_password_succeeds() {
    // GIVEN: empty password (edge case — Keychain could theoretically return empty)
    // WHEN: key is derived
    let key = derive_cookie_key(b"").expect("derivation must not panic on empty input");
    // THEN: still 16 bytes
    assert_eq!(key.len(), CHROME_KEY_LEN);
}

#[test]
fn derive_cookie_key_is_deterministic() {
    // GIVEN: same password
    let pw = b"my-brave-password";
    // WHEN: derived twice
    let k1 = derive_cookie_key(pw).unwrap();
    let k2 = derive_cookie_key(pw).unwrap();
    // THEN: identical
    assert_eq!(k1, k2);
}

// ─── AES-128-CBC decryption ───────────────────────────────────────────────────

#[test]
fn aes_iv_is_16_space_bytes_not_zero_bytes() {
    // GIVEN: the AES_CBC_IV constant
    // THEN: it must be 16 × 0x20 (space), matching Chromium's os_crypt_mac.mm
    assert_eq!(AES_CBC_IV, [0x20u8; 16], "IV must be 16 space bytes (0x20)");
    assert_ne!(AES_CBC_IV, [0u8; 16], "IV must NOT be zero bytes");
}

#[test]
fn decrypt_cookie_value_round_trip_simple() {
    // GIVEN: a known plaintext and derived key (no domain tag, schema < 24)
    let password = b"test-key";
    let key = derive_cookie_key(password).unwrap();
    let plaintext = b"session_token_abc123";
    let blob = encrypt_v10(plaintext, &key);

    // WHEN: decrypted without domain-tag stripping
    let result = decrypt_cookie_value(&blob, &key, false).expect("decryption must succeed");

    // THEN: plaintext recovered
    assert_eq!(result, "session_token_abc123");
}

#[test]
fn decrypt_cookie_value_round_trip_v24_domain_tag_stripped() {
    // GIVEN: v24+ blob with 32-byte SHA-256 prefix before the actual value
    let key = derive_cookie_key(b"brave-key").unwrap();
    let host = ".linkedin.com";
    let value = b"my_session_value";
    let blob = encrypt_v10_v24(value, &key, host);

    // WHEN: decrypted with has_domain_tag=true
    let result = decrypt_cookie_value(&blob, &key, true).unwrap();

    // THEN: only the actual value is returned, not the SHA-256 prefix
    assert_eq!(result, "my_session_value");
}

#[test]
fn decrypt_cookie_value_v24_without_tag_flag_returns_garbage() {
    // GIVEN: v24+ blob (SHA-256 prefix present)
    let key = derive_cookie_key(b"brave-key-2").unwrap();
    let blob = encrypt_v10_v24(b"val", &key, ".example.com");

    // WHEN: decrypted WITHOUT setting has_domain_tag (wrong flag)
    // THEN: result is either an error or contains the SHA-256 garbage bytes
    let result = decrypt_cookie_value(&blob, &key, false).unwrap_or_default();
    assert_ne!(
        result, "val",
        "domain tag must be stripped for correct result"
    );
}

#[test]
fn decrypt_cookie_value_round_trip_unicode() {
    // GIVEN: UTF-8 cookie value (no domain tag)
    let key = derive_cookie_key(b"unicode-test").unwrap();
    let plaintext = "café=résumé".as_bytes();
    let blob = encrypt_v10(plaintext, &key);

    // WHEN: decrypted
    let result = decrypt_cookie_value(&blob, &key, false).unwrap();

    // THEN: unicode preserved
    assert_eq!(result, "café=résumé");
}

#[test]
fn decrypt_cookie_value_round_trip_exactly_16_bytes() {
    // GIVEN: plaintext that is exactly 16 bytes (one full AES block, needs +1 padding block)
    let key = derive_cookie_key(b"block-aligned").unwrap();
    let plaintext = b"0123456789abcdef"; // exactly 16
    let blob = encrypt_v10(plaintext, &key);

    // WHEN: decrypted
    let result = decrypt_cookie_value(&blob, &key, false).unwrap();

    // THEN: exact match
    assert_eq!(result, "0123456789abcdef");
}

#[test]
fn decrypt_cookie_value_empty_blob_returns_error() {
    // GIVEN: empty input
    // WHEN: decryption attempted
    let err = decrypt_cookie_value(&[], &[0u8; 16], false).unwrap_err();
    // THEN: descriptive error
    assert!(
        err.to_string().contains("too short"),
        "error should mention too short: {err}"
    );
}

#[test]
fn decrypt_cookie_value_wrong_prefix_returns_error() {
    // GIVEN: blob with wrong prefix
    let mut blob = b"v11".to_vec();
    blob.extend_from_slice(&[0u8; 16]);

    // WHEN: decryption attempted
    let err = decrypt_cookie_value(&blob, &[0u8; 16], false).unwrap_err();

    // THEN: error mentions v10
    assert!(
        err.to_string().contains("v10"),
        "error should mention expected prefix: {err}"
    );
}

#[test]
fn decrypt_cookie_value_only_prefix_no_ciphertext_returns_error() {
    // GIVEN: only the v10 prefix, no ciphertext
    let blob = V10_PREFIX.to_vec();

    // WHEN: decryption attempted
    let err = decrypt_cookie_value(&blob, &[0u8; 16], false).unwrap_err();

    // THEN: error is descriptive
    assert_ne!(err.to_string(), "");
}

#[test]
fn decrypt_cookie_value_wrong_key_length_returns_error() {
    // GIVEN: blob with valid prefix but wrong key length
    let blob = encrypt_v10(b"hello", &[0u8; 16]);

    // WHEN: called with 32-byte key
    let err = decrypt_cookie_value(&blob, &[0u8; 32], false).unwrap_err();

    // THEN: error is descriptive
    assert!(!err.to_string().is_empty(), "should fail: {err}");
}

#[test]
fn decrypt_cookie_value_v24_too_short_for_domain_tag_returns_error() {
    // GIVEN: a valid AES-CBC blob that decrypts to fewer than 32 bytes
    let key = derive_cookie_key(b"short-test").unwrap();
    let blob = encrypt_v10(b"tiny", &key);

    // WHEN: decoded with has_domain_tag=true
    let err = decrypt_cookie_value(&blob, &key, true).unwrap_err();

    // THEN: error mentions the domain tag being too short
    assert!(
        err.to_string().contains("too short"),
        "error should mention too short for domain tag: {err}"
    );
}

// ─── Domain condition builder ─────────────────────────────────────────────────

#[test]
fn build_domain_conditions_includes_exact_and_parent() {
    // GIVEN: subdomain
    let conds = build_domain_conditions("login.example.com");

    // THEN: exact match + dotted variants present
    assert!(conds.iter().any(|c| c.contains("'login.example.com'")));
    assert!(conds.iter().any(|c| c.contains("'.login.example.com'")));
    assert!(conds.iter().any(|c| c.contains("'.example.com'")));
    assert!(conds.iter().any(|c| c.contains("'.com'")));
}

#[test]
fn build_domain_conditions_apex_domain() {
    // GIVEN: apex domain (no subdomain)
    let conds = build_domain_conditions("example.com");

    // THEN: exact + dotted apex
    assert!(conds.iter().any(|c| c.contains("'example.com'")));
    assert!(conds.iter().any(|c| c.contains("'.example.com'")));
}

#[test]
fn build_domain_conditions_apex_domain_includes_www_variants() {
    let conds = build_domain_conditions("linkedin.com");

    assert!(conds.contains(&"host_key = 'linkedin.com'".to_string()));
    assert!(conds.contains(&"host_key = '.linkedin.com'".to_string()));
    assert!(conds.contains(&"host_key = 'www.linkedin.com'".to_string()));
    assert!(conds.contains(&"host_key = '.www.linkedin.com'".to_string()));
}

#[test]
fn build_domain_conditions_www_domain_includes_apex_variants() {
    let conds = build_domain_conditions("www.linkedin.com");

    assert!(conds.contains(&"host_key = 'www.linkedin.com'".to_string()));
    assert!(conds.contains(&"host_key = '.www.linkedin.com'".to_string()));
    assert!(conds.contains(&"host_key = 'linkedin.com'".to_string()));
    assert!(conds.contains(&"host_key = '.linkedin.com'".to_string()));
}

// ─── decrypt_scoped_rows ──────────────────────────────────────────────────────

/// The value of the one cookie a decrypt produced, by name.
fn value_of(cookies: &[super::ScopedCookie], name: &str) -> Option<String> {
    cookies
        .iter()
        .find(|cookie| cookie.name == name)
        .map(|cookie| cookie.value.clone())
}

#[test]
fn decrypt_rows_plaintext_passthrough() {
    // GIVEN: rows with only plaintext values (no encryption)
    let rows = vec![scoped_row("a", "v1", vec![]), scoped_row("b", "v2", vec![])];

    // WHEN: decrypted with no key
    let (cookies, sealed) = decrypt_scoped_rows(rows, None, false);

    // THEN: both cookies present, nothing sealed
    assert_eq!(value_of(&cookies, "a").as_deref(), Some("v1"));
    assert_eq!(value_of(&cookies, "b").as_deref(), Some("v2"));
    assert_eq!(sealed.len(), 0, "nothing is sealed");
}

#[test]
fn decrypt_rows_encrypted_without_key_is_sealed() {
    // GIVEN: encrypted row but no key provided
    let key = derive_cookie_key(b"skip-test").unwrap();
    let blob = encrypt_v10(b"secret", &key);
    let rows = vec![scoped_row("tok", "", blob)];

    // WHEN: decrypted without key
    let (cookies, sealed) = decrypt_scoped_rows(rows, None, false);

    // THEN: no cookie with a value; the row is a scope-only record
    assert!(value_of(&cookies, "tok").is_none());
    assert_eq!(sealed.len(), 1);
    assert_eq!(sealed[0].value, "");
}

#[test]
fn decrypt_rows_encrypted_with_correct_key_schema_pre24() {
    // GIVEN: encrypted row, schema < 24 (no domain tag), with correct key
    let key = derive_cookie_key(b"my-browser-password").unwrap();
    let blob = encrypt_v10(b"my_session_value", &key);
    let rows = vec![scoped_row("session", "", blob)];

    // WHEN: decrypted with key, has_domain_tag=false
    let (cookies, _) = decrypt_scoped_rows(rows, Some(&key), false);

    // THEN: value recovered
    assert_eq!(
        value_of(&cookies, "session").as_deref(),
        Some("my_session_value")
    );
}

#[test]
fn decrypt_rows_encrypted_with_correct_key_schema_v24() {
    // GIVEN: v24+ encrypted row (SHA-256 domain prefix present), correct key
    let key = derive_cookie_key(b"brave-real-password").unwrap();
    let blob = encrypt_v10_v24(b"real_cookie_value", &key, ".example.com");
    let rows = vec![scoped_row("auth", "", blob)];

    // WHEN: decrypted with key and has_domain_tag=true (v24+ path)
    let (cookies, _) = decrypt_scoped_rows(rows, Some(&key), true);

    // THEN: domain prefix stripped, actual value recovered
    assert_eq!(
        value_of(&cookies, "auth").as_deref(),
        Some("real_cookie_value")
    );
}

// ─── Scoped read: when the Python read may stand in (MIK-11441) ───────────────

#[test]
fn python_stands_in_only_for_an_empty_store_an_undecryptable_row_or_a_failed_read() {
    use super::{NativeRows, python_may_stand_in};
    let read = |seen, undecryptable| NativeRows::Read {
        seen,
        undecryptable,
    };
    // Rows, all readable: the native result stands, whether or not any
    // cookie is eligible for the URL.
    assert!(!python_may_stand_in(read(3, 0), true));
    assert!(!python_may_stand_in(read(2, 0), true));
    // No row for the host: the old fallback.
    assert!(python_may_stand_in(read(0, 0), true));
    // Rows, none decryptable (no key on this platform): the old fallback.
    assert!(python_may_stand_in(read(2, 2), true));
    // A mixed store (a plaintext row and an undecryptable one): Python stands in.
    assert!(python_may_stand_in(read(2, 1), true));
    // A failed native read: the old fallback.
    assert!(python_may_stand_in(NativeRows::Failed, true));
    // No fallback allowed (macOS Chrome, Brave, or keychain access never).
    assert!(!python_may_stand_in(read(0, 0), false));
    assert!(!python_may_stand_in(NativeRows::Failed, false));
}

#[test]
fn scoped_decrypt_counts_the_rows_it_could_not_decrypt() {
    let row = |name: &str, value: &str, blob: &[u8]| ScopedRow {
        name: name.into(),
        value: value.into(),
        encrypted_bytes: blob.to_vec(),
        host_key: ".example.com".into(),
        path: "/".into(),
        expires_utc: 0,
        is_secure: false,
        creation_utc: 1,
        is_httponly: false,
        samesite: -1,
    };
    let rows = vec![row("plain", "v", &[]), row("sealed", "", b"v10abc")];
    // No key: the plaintext row stays, the encrypted row comes back scope-only.
    let (cookies, sealed) = decrypt_scoped_rows(rows, None, false);
    assert_eq!(cookies.len(), 1);
    assert_eq!(cookies[0].name, "plain");
    assert_eq!(sealed.len(), 1);
    assert_eq!(sealed[0].name, "sealed");
    assert_eq!(sealed[0].value, "");
    assert_eq!(sealed[0].host_key, ".example.com");
}

/// The decrypt policy as one table (SCOPE.7): four stored values, read with a
/// key and without one. A plaintext value is delivered as-is; a blob needs the
/// key and opens, or stays sealed (no key, a failed decrypt); nothing stored is
/// nothing delivered.
#[test]
fn the_decrypt_policy_is_one_table() {
    let key = derive_cookie_key(b"one-policy").unwrap();
    // (name, plaintext column, blob)
    let stored: [(&str, &str, Vec<u8>); 4] = [
        ("plain", "pv", vec![]),
        ("sealed", "", encrypt_v10(b"ev", &key)),
        ("broken", "", b"v10-not-a-cipher".to_vec()),
        ("empty", "", vec![]),
    ];
    for key in [None, Some(key.as_slice())] {
        let rows = stored
            .iter()
            .map(|(name, value, blob)| scoped_row(name, value, blob.clone()))
            .collect();
        let (cookies, sealed) = decrypt_scoped_rows(rows, key, false);
        let mut delivered: Vec<(String, String)> =
            cookies.into_iter().map(|c| (c.name, c.value)).collect();
        delivered.sort();
        let mut expected = vec![("plain".to_owned(), "pv".to_owned())];
        if key.is_some() {
            expected.push(("sealed".to_owned(), "ev".to_owned()));
        }
        expected.sort();
        assert_eq!(delivered, expected, "key: {}", key.is_some());
        let mut sealed: Vec<String> = sealed.into_iter().map(|c| c.name).collect();
        sealed.sort();
        let expected: &[&str] = if key.is_some() {
            &["broken"]
        } else {
            &["broken", "sealed"]
        };
        assert_eq!(sealed, expected, "key: {}", key.is_some());
    }
}

// ─── Scoped read: when the Python read may stand in (MIK-11441) ───────────────

#[test]
fn python_stands_in_only_for_an_empty_store_an_undecryptable_row_or_a_failed_read() {
    use super::{NativeRows, python_may_stand_in};
    let read = |seen, undecryptable| NativeRows::Read {
        seen,
        undecryptable,
    };
    // Rows, all readable: the native result stands, whether or not any
    // cookie is eligible for the URL.
    assert!(!python_may_stand_in(read(3, 0), true));
    assert!(!python_may_stand_in(read(2, 0), true));
    // No row for the host: the old fallback.
    assert!(python_may_stand_in(read(0, 0), true));
    // Rows, none decryptable (no key on this platform): the old fallback.
    assert!(python_may_stand_in(read(2, 2), true));
    // A mixed store (a plaintext row and an undecryptable one): Python stands in.
    assert!(python_may_stand_in(read(2, 1), true));
    // A failed native read: the old fallback.
    assert!(python_may_stand_in(NativeRows::Failed, true));
    // No fallback allowed (macOS Chrome, Brave, or keychain access never).
    assert!(!python_may_stand_in(read(0, 0), false));
    assert!(!python_may_stand_in(NativeRows::Failed, false));
}

#[test]
fn scoped_decrypt_counts_the_rows_it_could_not_decrypt() {
    let row = |name: &str, value: &str, blob: &[u8]| ScopedRow {
        name: name.into(),
        value: value.into(),
        encrypted_bytes: blob.to_vec(),
        host_key: ".example.com".into(),
        path: "/".into(),
        expires_utc: 0,
        is_secure: false,
        creation_utc: 1,
    };
    let rows = vec![row("plain", "v", &[]), row("sealed", "", b"v10abc")];
    // No key: the plaintext row stays, the encrypted row is counted.
    let (cookies, undecryptable) = decrypt_scoped_rows(rows, None, false);
    assert_eq!(cookies.len(), 1);
    assert_eq!(cookies[0].name, "plain");
    assert_eq!(undecryptable, 1);
}
