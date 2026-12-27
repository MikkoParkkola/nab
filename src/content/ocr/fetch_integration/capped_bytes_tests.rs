// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11469 increment 4b: an image fetched with the caller's own client is held
//! to the size cap, as the checked path already is. The fixture sends a finite
//! body and closes; a result carries only the length it read, so a failing
//! assertion prints a number, never the body.

use std::time::Duration;

use super::*;
use crate::http_client::BodyTooLarge;
use crate::test_loopback::{http_reply, serve_reply};

async fn image_len(body: &[u8]) -> Result<usize> {
    let (port, _) = serve_reply(http_reply("200 OK", "Content-Type: image/png\r\n", body));
    let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .build()
        .expect("a client");
    let source = ImageSource::Plain(&client);
    let url = format!("http://127.0.0.1:{port}/a.png");
    let read = source.bytes(&url);
    tokio::time::timeout(Duration::from_secs(60), read)
        .await
        .expect("the read ended")
        .map(|bytes| bytes.len())
}

/// An image of exactly the cap is read whole.
#[tokio::test]
async fn an_image_of_exactly_the_cap_is_whole() {
    let cap = crate::ssrf::DEFAULT_MAX_BODY_SIZE;
    let read = image_len(&vec![7u8; cap]).await.expect("the cap itself");
    assert_eq!(read, cap);
}

/// An image one byte over the cap is refused with the typed error.
#[tokio::test]
async fn an_image_over_the_cap_is_refused() {
    let cap = crate::ssrf::DEFAULT_MAX_BODY_SIZE;
    match image_len(&vec![7u8; cap + 1]).await {
        Ok(read) => panic!("{read} bytes were read past the cap"),
        Err(error) => assert!(
            error
                .chain()
                .any(|cause| cause.downcast_ref::<BodyTooLarge>().is_some()),
            "not the typed refusal: {error:#}"
        ),
    }
}

/// The debug line says why an image was skipped: the size cap by name, any
/// other failure by a fixed line that never repeats the image's URL.
#[test]
fn the_skip_reason_names_the_cap_and_never_a_url() {
    let capped: anyhow::Error = BodyTooLarge { cap: 123 }.into();
    assert!(skip_reason(&capped).contains("123-byte cap"));

    let other = anyhow::anyhow!("error sending request for url (https://h.test/a.png?sig=SECRET)");
    let reason = skip_reason(&other);
    assert!(
        !reason.contains("SECRET") && !reason.contains("h.test"),
        "{reason}"
    );
    assert!(reason.contains("could not be fetched"), "{reason}");
}
