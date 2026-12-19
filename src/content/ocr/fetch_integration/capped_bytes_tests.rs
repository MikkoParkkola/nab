//! MIK-11469 increment 4b: an image fetched with the caller's own client is held
//! to the size cap, as the checked path already is.

use super::*;
use crate::http_client::BodyTooLarge;
use crate::test_loopback::{http_reply, serve_reply};

async fn image_from(body: &[u8]) -> Result<bytes::Bytes> {
    let (port, _) = serve_reply(http_reply("200 OK", "Content-Type: image/png\r\n", body));
    let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .no_proxy()
        .build()
        .expect("a client");
    ImageSource::Plain(&client)
        .bytes(&format!("http://127.0.0.1:{port}/a.png"))
        .await
}

/// An image of exactly the cap is read whole.
#[tokio::test]
async fn an_image_of_exactly_the_cap_is_whole() {
    let cap = crate::ssrf::DEFAULT_MAX_BODY_SIZE;
    let bytes = image_from(&vec![7u8; cap]).await.expect("the cap itself");
    assert_eq!(bytes.len(), cap);
}

/// An image one byte over the cap is refused with the typed error.
#[tokio::test]
async fn an_image_over_the_cap_is_refused() {
    let cap = crate::ssrf::DEFAULT_MAX_BODY_SIZE;
    let error = image_from(&vec![7u8; cap + 1])
        .await
        .expect_err("one byte over");
    assert!(
        error
            .chain()
            .any(|cause| cause.downcast_ref::<BodyTooLarge>().is_some()),
        "not the typed refusal: {error:#}"
    );
}
