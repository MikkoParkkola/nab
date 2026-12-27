// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Lookalike-domain check (MIK-8749 AC1): is a host name written with
//! lookalike characters to pass for a well-known domain?
//!
//! Warn-only: a real IDN site stays fetchable, and the warning names the
//! domain it imitates. The check compares the host's own registered domain
//! with the registered domain of its confusable skeleton, so a legitimate IDN
//! subdomain of a listed domain does not warn. ASCII typosquats (`paypa1.com`)
//! are not homographs and are out of scope, as is anything beyond the table
//! of single-character lookalikes below (it is not the full UTS #39 table).

/// Well-known domains a lookalike is compared with: registered domains of
/// search, mail, social, banks, payment, code hosts, and OS and cloud vendors.
const WELL_KNOWN: &[&str] = &[
    "google.com",
    "gmail.com",
    "youtube.com",
    "microsoft.com",
    "live.com",
    "outlook.com",
    "office.com",
    "apple.com",
    "icloud.com",
    "amazon.com",
    "amazonaws.com",
    "facebook.com",
    "instagram.com",
    "whatsapp.com",
    "meta.com",
    "twitter.com",
    "x.com",
    "linkedin.com",
    "github.com",
    "gitlab.com",
    "bitbucket.org",
    "atlassian.com",
    "slack.com",
    "zoom.us",
    "dropbox.com",
    "paypal.com",
    "stripe.com",
    "ebay.com",
    "netflix.com",
    "spotify.com",
    "adobe.com",
    "cloudflare.com",
    "wikipedia.org",
    "reddit.com",
    "yahoo.com",
    "bing.com",
    "duckduckgo.com",
    "openai.com",
    "anthropic.com",
    "docker.com",
    "npmjs.com",
    "pypi.org",
    "crates.io",
    "rust-lang.org",
    "mozilla.org",
    "telegram.org",
    "discord.com",
    "twitch.tv",
    "tiktok.com",
    "pinterest.com",
    "medium.com",
    "stackoverflow.com",
    "salesforce.com",
    "oracle.com",
    "ibm.com",
    "intel.com",
    "nvidia.com",
    "samsung.com",
    "sony.com",
    "walmart.com",
    "alibaba.com",
    "baidu.com",
    "yandex.ru",
    "vk.com",
    "mail.ru",
    "naver.com",
    "bankofamerica.com",
    "chase.com",
    "wellsfargo.com",
    "citi.com",
    "hsbc.com",
    "americanexpress.com",
    "visa.com",
    "mastercard.com",
    "coinbase.com",
    "binance.com",
    "kraken.com",
    "metamask.io",
    "steampowered.com",
    "epicgames.com",
    "roblox.com",
    "fedex.com",
    "ups.com",
    "dhl.com",
    "usps.com",
    "okta.com",
    "1password.com",
    "lastpass.com",
    "bitwarden.com",
    "proton.me",
    "godaddy.com",
    "namecheap.com",
    "shopify.com",
    "wordpress.com",
    "digitalocean.com",
    "heroku.com",
    "vercel.com",
    "netlify.com",
    "notion.so",
    "figma.com",
    "canva.com",
    "trello.com",
    "asana.com",
];

/// Single characters that look like an ASCII letter, mapped to it. Hosts reach
/// this table lowercased and normalised by IDNA, so only lowercase forms occur.
const CONFUSABLE: &[(char, char)] = &[
    // Cyrillic
    ('а', 'a'),
    ('е', 'e'),
    ('о', 'o'),
    ('р', 'p'),
    ('с', 'c'),
    ('х', 'x'),
    ('у', 'y'),
    ('і', 'i'),
    ('ј', 'j'),
    ('ѕ', 's'),
    ('һ', 'h'),
    ('ԁ', 'd'),
    ('ԛ', 'q'),
    ('ԝ', 'w'),
    ('ӏ', 'l'),
    ('ѵ', 'v'),
    ('ԍ', 'g'),
    ('к', 'k'),
    // Greek
    ('ο', 'o'),
    ('ν', 'v'),
    ('α', 'a'),
    ('ρ', 'p'),
    ('ι', 'i'),
    ('υ', 'u'),
    ('κ', 'k'),
    ('ϲ', 'c'),
    ('ϳ', 'j'),
    ('γ', 'y'),
    ('χ', 'x'),
    ('ω', 'w'),
    // Latin Extended and IPA letters
    ('ɑ', 'a'),
    ('ɡ', 'g'),
    ('ɩ', 'i'),
    ('ı', 'i'),
    ('ł', 'l'),
    ('ǀ', 'l'),
    ('ʋ', 'v'),
    ('ɴ', 'n'),
    ('ᴜ', 'u'),
    ('ᴠ', 'v'),
    ('ᴡ', 'w'),
    ('ᴢ', 'z'),
    ('ᴄ', 'c'),
    ('ᴏ', 'o'),
    // Armenian
    ('օ', 'o'),
    ('ս', 'u'),
    ('ո', 'n'),
    ('ց', 'g'),
    ('հ', 'h'),
];

/// The well-known domain `host` is written to imitate, when it is a lookalike.
///
/// `host` is the host as `url` gives it (ASCII, with `xn--` labels). `None`
/// for a host with no IDN label, for an IDN that is not a lookalike of a
/// listed domain, and for a host on the listed domain itself or below it.
#[must_use]
pub(crate) fn lookalike_of(host: &str) -> Option<&'static str> {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    // Only the registered domain can pass for a listed one; a subdomain label
    // with a character the table does not know must not hide it.
    let own = crate::util::registered_domain(&host)?;
    let (unicode, decoded) = idna::domain_to_unicode(&own);
    // No IDN label: an ASCII domain is never a homograph.
    if decoded.is_err() || unicode == own {
        return None;
    }
    let skeleton: String = unicode
        .chars()
        .map(|c| {
            CONFUSABLE
                .iter()
                .find(|(from, _)| *from == c)
                .map_or(c, |(_, to)| *to)
        })
        .collect();
    // A plain IDN (no lookalike character), or one that stays non-ASCII.
    if skeleton == unicode || !skeleton.is_ascii() {
        return None;
    }
    let imitated = crate::util::registered_domain(&skeleton)?;
    WELL_KNOWN
        .iter()
        .find(|domain| **domain == imitated)
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ASCII (punycode) form a URL carries for a Unicode host.
    fn ascii(unicode: &str) -> String {
        idna::domain_to_ascii(unicode).expect("a valid host")
    }

    #[test]
    fn a_cyrillic_a_in_a_listed_domain_is_a_lookalike_naming_it() {
        // MIK-8749 AC1: "аpple.com" with a Cyrillic а.
        assert_eq!(lookalike_of(&ascii("\u{430}pple.com")), Some("apple.com"));
        // Mixed script in the middle of the name.
        assert_eq!(lookalike_of(&ascii("p\u{430}ypal.com")), Some("paypal.com"));
        // Greek omicron twice, and a subdomain label on the lookalike.
        assert_eq!(
            lookalike_of(&ascii("g\u{3BF}\u{3BF}gle.com")),
            Some("google.com")
        );
        assert_eq!(
            lookalike_of(&ascii("login.g\u{3BF}\u{3BF}gle.com")),
            Some("google.com")
        );
    }

    #[test]
    fn a_plain_idn_that_imitates_nothing_does_not_warn() {
        for host in [
            "b\u{FC}cher.example",
            "\u{65E5}\u{672C}\u{8A9E}.jp",
            "caf\u{E9}.fr",
        ] {
            assert_eq!(lookalike_of(&ascii(host)), None, "{host}");
        }
    }

    #[test]
    fn the_real_domain_and_its_subdomains_do_not_warn() {
        for host in ["apple.com", "id.apple.com", "www.github.com", "example.org"] {
            assert_eq!(lookalike_of(host), None, "{host}");
        }
    }

    #[test]
    fn a_legitimate_idn_subdomain_of_a_listed_domain_does_not_warn() {
        // The registered domain is apple.com itself, so it is not an imitation,
        // even with a confusable character in the label.
        assert_eq!(lookalike_of(&ascii("b\u{FC}cher.apple.com")), None);
        assert_eq!(lookalike_of(&ascii("\u{430}pple.apple.com")), None);
    }

    #[test]
    fn an_unmapped_character_in_a_subdomain_does_not_hide_a_lookalike() {
        // The subdomain label holds a character the table does not know; the
        // registered domain is still apple.com with a Cyrillic first letter.
        assert_eq!(
            lookalike_of(&ascii("\u{4e2d}.\u{430}pple.com")),
            Some("apple.com")
        );
        assert_eq!(
            lookalike_of(&ascii("b\u{FC}cher.p\u{430}ypal.com")),
            Some("paypal.com")
        );
    }

    #[test]
    fn an_ascii_typosquat_is_out_of_scope() {
        assert_eq!(lookalike_of("paypa1.com"), None);
        assert_eq!(lookalike_of("g00gle.com"), None);
    }

    #[test]
    fn the_confusable_table_maps_to_ascii_and_the_list_holds_registered_domains() {
        assert!(
            CONFUSABLE
                .iter()
                .all(|(from, to)| !from.is_ascii() && to.is_ascii())
        );
        assert!(
            WELL_KNOWN
                .iter()
                .all(|d| crate::util::registered_domain(d).as_deref() == Some(d))
        );
    }
}
