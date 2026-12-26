// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! What one caller may change about the hops of one checked request (MIK-11415
//! PROXY.20): a total time per hop and which expected cross-origin hops need no
//! dropped-headers notice. Both are crate-private and default to what every
//! other caller gets.

use std::time::Duration;

use anyhow::Result;
use url::Url;

use super::{
    AcceleratedClient, DroppedHeaders, HopGate, HopRules, HopTransport, PreLookup, ReadBody,
    SafeFetchResponse, SafeRequestOptions,
};

/// A judgement on one cross-origin hop, given the origin it left and the
/// origin it went to (`scheme://host[:port]`): `true` when the hop is the
/// expected one and its dropped headers need no notice.
pub(crate) type ExpectedHop = fn(&str, &str) -> bool;

/// Per-request settings of the hop loop. `Default` is no change.
#[derive(Clone, Copy, Default)]
pub(crate) struct HopTuning {
    /// A total time for each hop, from connecting to the end of its body,
    /// instead of the client's own. The client default is 30 s, too short for
    /// an answer the server prepares before its first byte (a large export).
    pub(crate) total_timeout: Option<Duration>,
    /// Hops that are expected for this caller: their dropped headers are not
    /// reported. A redirect that was not followed is always reported.
    pub(crate) expected_hop: Option<ExpectedHop>,
}

/// Removes the entries of `dropped` that `expected` calls expected. A hop that
/// was not followed (`followed == false`) stays: it is a refusal, not a drop.
pub(crate) fn without_expected(dropped: &mut Vec<DroppedHeaders>, expected: Option<ExpectedHop>) {
    if let Some(expected) = expected {
        dropped.retain(|hop| !hop.followed || !expected(&hop.from, &hop.to));
    }
}

impl AcceleratedClient {
    /// A checked request like [`AcceleratedClient::request_safe_with_gate`],
    /// with the caller's [`HopTuning`] applied to its hops; every other rule
    /// is the same.
    pub(crate) async fn request_safe_tuned(
        &self,
        url: &str,
        options: SafeRequestOptions,
        gate: &dyn HopGate,
        read_body: ReadBody,
        tuning: HopTuning,
    ) -> Result<SafeFetchResponse> {
        let first = options.ssrf_policy.clone();
        let later = options.ssrf_policy.clone();
        let names = PreLookup::default();
        let lookup = self.tor_guard().is_none().then_some(&names);
        let rules = HopRules {
            gate,
            read_body,
            lookup,
            browser_rows: None,
            carry: None,
            transport: HopTransport::Browser,
            tuning,
            own_jar: None,
        };
        self.request_safe_noticed(
            url,
            options,
            move |hop: &Url| self.validate_first_url_with(hop, &first, lookup),
            move |hop: &Url| self.validate_redirect_hop_with(hop, &later, lookup),
            rules,
            &mut std::io::stderr(),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dropped(from: &str, to: &str, followed: bool) -> DroppedHeaders {
        DroppedHeaders {
            from: from.to_owned(),
            to: to.to_owned(),
            names: vec!["cookie".to_owned()],
            followed,
        }
    }

    fn only_a_to_b(from: &str, to: &str) -> bool {
        from == "https://a.test" && to == "https://b.test"
    }

    /// The expected hop leaves no entry; the unexpected one stays.
    #[test]
    fn an_expected_hop_is_not_reported_and_another_is() {
        let mut entries = vec![
            dropped("https://a.test", "https://b.test", true),
            dropped("https://b.test", "https://c.test", true),
        ];
        without_expected(&mut entries, Some(only_a_to_b));
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].to, "https://c.test");
    }

    /// A refused redirect is always reported, even between the expected pair.
    #[test]
    fn a_redirect_that_was_not_followed_is_always_reported() {
        let mut entries = vec![dropped("https://a.test", "https://b.test", false)];
        without_expected(&mut entries, Some(only_a_to_b));
        assert_eq!(entries.len(), 1, "{entries:?}");
    }

    /// With no judgement every entry stays.
    #[test]
    fn no_judgement_keeps_every_entry() {
        let mut entries = vec![dropped("https://a.test", "https://b.test", true)];
        without_expected(&mut entries, None);
        assert_eq!(entries.len(), 1, "{entries:?}");
    }
}
