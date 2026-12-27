// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Live probe of the anonymous Reddit path (ignored by default).
//!
//! Reddit is moving to logged-in access only. This test reads one thread
//! without cookies and fails loudly, naming the refusal, when Reddit stops
//! answering anonymous requests.
//!
//! Run: `NAB_LIVE_REDDIT_URL=<thread url> cargo test --test reddit_live -- --ignored`

use nab::AcceleratedClient;

#[tokio::test]
#[ignore = "live network: run with --ignored and NAB_LIVE_REDDIT_URL set"]
async fn anonymous_reddit_thread_is_readable() {
    let url = std::env::var("NAB_LIVE_REDDIT_URL")
        .expect("set NAB_LIVE_REDDIT_URL to a public Reddit thread URL");
    let providers = nab::site::rules::load_site_rules();
    let reddit = providers
        .iter()
        .find(|p| p.name() == "reddit")
        .expect("the embedded reddit rule is loaded");
    let client = AcceleratedClient::new().expect("client");

    match reddit.extract(&url, &client, None, None).await {
        Ok(content) => {
            assert!(
                !content.markdown.trim().is_empty(),
                "Reddit answered {url} anonymously but the thread came back empty"
            );
        }
        Err(e) => panic!("Reddit refused or broke the anonymous read of {url}: {e:#}"),
    }
}
