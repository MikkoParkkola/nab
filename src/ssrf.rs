// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! SSRF (Server-Side Request Forgery) protection.
//!
//! Validates resolved IP addresses against a comprehensive deny list of RFC
//! special-use address ranges. Also detects IPv4-mapped/embedded IPv6 addresses
//! that could bypass naive checks.
//!
//! # Covered RFC Special-Use Ranges
//!
//! ## IPv4
//! | CIDR | RFC | Description |
//! |------|-----|-------------|
//! | `0.0.0.0/32` | 1122 | Unspecified |
//! | `10.0.0.0/8` | 1918 | Private |
//! | `100.64.0.0/10` | 6598 | Carrier-Grade NAT (CGN) |
//! | `127.0.0.0/8` | 1122 | Loopback |
//! | `169.254.0.0/16` | 3927 | Link-local (includes AWS metadata) |
//! | `172.16.0.0/12` | 1918 | Private |
//! | `192.0.0.0/24` | 6890 | IETF Protocol Assignments |
//! | `192.0.2.0/24` | 5737 | Documentation (TEST-NET-1) |
//! | `192.88.99.0/24` | 7526 | 6to4 Relay Anycast (deprecated) |
//! | `192.168.0.0/16` | 1918 | Private |
//! | `198.18.0.0/15` | 2544 | Benchmarking |
//! | `198.51.100.0/24` | 5737 | Documentation (TEST-NET-2) |
//! | `203.0.113.0/24` | 5737 | Documentation (TEST-NET-3) |
//! | `224.0.0.0/4` | 5771 | Multicast |
//! | `240.0.0.0/4` | 1112 | Reserved (Class E) |
//! | `255.255.255.255/32` | 919 | Broadcast |
//!
//! ## IPv6
//! | CIDR | RFC | Description |
//! |------|-----|-------------|
//! | `::/128` | 4291 | Unspecified |
//! | `::1/128` | 4291 | Loopback |
//! | `::ffff:0:0/96` | 4291 | IPv4-mapped (delegated to IPv4 check) |
//! | `64:ff9b::/96` | 6052 | NAT64 well-known (embedded IPv4 checked) |
//! | `64:ff9b:1::/48` | 8215 | NAT64 local-use |
//! | `100::/64` | 6666 | Discard-Only |
//! | `2001::/32` | 4380 | Teredo tunneling |
//! | `2001:20::/28` | 7343 | ORCHID v2 |
//! | `2001:db8::/32` | 3849 | Documentation |
//! | `2002::/16` | 3056 | 6to4 (deprecated, embedded IPv4 checked) |
//! | `fc00::/7` | 4193 | Unique Local Address (ULA) |
//! | `fe80::/10` | 4291 | Link-local |
//! | `fec0::/10` | 3879 | Site-local (deprecated) |
//! | `ff00::/8` | 4291 | Multicast |
//!
//! # DNS Pinning
//!
//! [`resolve_and_validate`] resolves a hostname once, validates the resolved IP
//! against the SSRF deny list, and returns the pinned address for connection.
//! This prevents DNS rebinding attacks where the first resolution returns a
//! public IP (passing validation) and a subsequent resolution returns a private
//! IP (exploiting trust).
//!
//! # Redirect Validation
//!
//! [`validate_redirect_target`] checks redirect URLs against the SSRF deny list
//! before following them.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};

use tracing::warn;
use url::Url;

use crate::error::NabError;

/// Default maximum number of redirect hops allowed.
pub const DEFAULT_MAX_REDIRECTS: u32 = 5;

/// Default maximum response body size in bytes (10 MB).
pub const DEFAULT_MAX_BODY_SIZE: usize = 10 * 1024 * 1024;

/// Environment variable that, when set to `1`/`true`, relaxes the SSRF guard
/// for **private/internal** ranges only (RFC 1918, IPv6 ULA, and CGN).
///
/// **OFF by default.** This is an explicit, audited opt-out for the documented
/// use case of reaching internal corporate dashboards. It never unblocks
/// loopback, link-local (cloud metadata `169.254.169.254`), unspecified,
/// multicast, broadcast, documentation, benchmarking, reserved ranges —
/// those stay denied regardless of this flag. See [`SsrfPolicy`].
pub const ALLOW_PRIVATE_ENV: &str = "NAB_SSRF_ALLOW_PRIVATE";

/// Environment variable holding a comma-separated allowlist of private
/// addresses / CIDR blocks (e.g. `10.252.0.0/16,192.168.1.5,fd00::/8`).
///
/// **OFF by default (empty).** This is the *preferred*, narrowly-scoped opt-out:
/// only addresses inside one of the listed ranges are exempted from the
/// private/ULA/CGN block, and only those ranges. Like [`ALLOW_PRIVATE_ENV`],
/// an allowlist entry can never unblock loopback, link-local/metadata, any
/// other always-denied range — those are filtered out before the allowlist is
/// consulted. See [`SsrfPolicy`].
pub const ALLOWLIST_ENV: &str = "NAB_SSRF_ALLOWLIST";

// ─── SSRF policy ───────────────────────────────────────────────────────────────

/// A single CIDR entry in an SSRF allowlist (IPv4 / IPv6).
///
/// Matching is exact bit-prefix comparison; host bits in the supplied network
/// address are ignored (canonicalised away at parse time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpCidr {
    /// IPv4 network: base address masked to `prefix_len` bits.
    V4 {
        /// Network address with host bits cleared.
        network: u32,
        /// Prefix length, `0..=32`.
        prefix_len: u8,
    },
    /// IPv6 network: base address masked to `prefix_len` bits.
    V6 {
        /// Network address with host bits cleared.
        network: u128,
        /// Prefix length, `0..=128`.
        prefix_len: u8,
    },
}

impl IpCidr {
    /// Parses a CIDR string (`10.0.0.0/8`) / a bare IP (`192.168.1.5`, treated
    /// as a host route — `/32` for IPv4, `/128` for IPv6).
    ///
    /// Host bits are masked off so `10.1.2.3/8` is stored as `10.0.0.0/8`.
    ///
    /// # Errors
    ///
    /// Returns `Err` with a human-readable message if the address / prefix
    /// length cannot be parsed / the prefix exceeds the address width.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let spec = spec.trim();
        let (addr_part, prefix_part) = match spec.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (spec, None),
        };

        match addr_part.parse::<IpAddr>() {
            Ok(IpAddr::V4(v4)) => {
                let prefix_len = Self::parse_prefix(prefix_part, 32)?;
                let bits = u32::from(v4);
                Ok(Self::V4 {
                    network: mask_u32(bits, prefix_len),
                    prefix_len,
                })
            }
            Ok(IpAddr::V6(v6)) => {
                let prefix_len = Self::parse_prefix(prefix_part, 128)?;
                let bits = u128::from(v6);
                Ok(Self::V6 {
                    network: mask_u128(bits, prefix_len),
                    prefix_len,
                })
            }
            Err(e) => Err(format!("invalid IP address '{addr_part}': {e}")),
        }
    }

    fn parse_prefix(prefix_part: Option<&str>, max: u8) -> Result<u8, String> {
        match prefix_part {
            None => Ok(max),
            Some(p) => {
                let value: u8 = p
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid prefix length '{p}'"))?;
                if value > max {
                    return Err(format!("prefix /{value} exceeds maximum /{max}"));
                }
                Ok(value)
            }
        }
    }

    /// Returns `true` if `ip` falls within this CIDR block. IPv4 / IPv6 never
    /// match across families.
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self, ip) {
            (
                Self::V4 {
                    network,
                    prefix_len,
                },
                IpAddr::V4(v4),
            ) => mask_u32(u32::from(v4), *prefix_len) == *network,
            (
                Self::V6 {
                    network,
                    prefix_len,
                },
                IpAddr::V6(v6),
            ) => mask_u128(u128::from(v6), *prefix_len) == *network,
            _ => false,
        }
    }
}

/// Masks `bits` to the high `prefix_len` bits (IPv4). `prefix_len == 0` yields 0.
fn mask_u32(bits: u32, prefix_len: u8) -> u32 {
    if prefix_len == 0 {
        0
    } else if prefix_len >= 32 {
        bits
    } else {
        bits & (u32::MAX << (32 - prefix_len))
    }
}

/// Masks `bits` to the high `prefix_len` bits (IPv6). `prefix_len == 0` yields 0.
fn mask_u128(bits: u128, prefix_len: u8) -> u128 {
    if prefix_len == 0 {
        0
    } else if prefix_len >= 128 {
        bits
    } else {
        bits & (u128::MAX << (128 - prefix_len))
    }
}

/// Controls how far the SSRF guard relaxes the private/internal deny rules.
///
/// **The default ([`SsrfPolicy::deny_all`]) blocks every special-use range** —
/// identical to nab's behaviour before the opt-out existed. Relaxation is
/// strictly additive and only ever affects the *relaxable* subset:
///
/// | Range | Relaxable? |
/// |-------|-----------|
/// | RFC 1918 private (`10/8`, `172.16/12`, `192.168/16`) | yes |
/// | IPv6 ULA (`fc00::/7`) | yes |
/// | CGN (`100.64/10`) | yes |
/// | loopback (`127/8`, `::1`) | **never** |
/// | link-local incl. cloud metadata (`169.254/16`, `fe80::/10`) | **never** |
/// | unspecified, multicast, broadcast, documentation, benchmarking, reserved | **never** |
///
/// A policy can relax the relaxable set in two ways, OR-combined:
/// - `allow_private == true` — relax for *all* private/ULA/CGN addresses.
/// - `allowlist` — relax only for addresses inside an explicit CIDR/host entry.
///
/// Even with relaxation enabled, an address is only allowed through if it is in
/// the relaxable set. Loopback and metadata are filtered *before* the allowlist
/// is consulted, so an allowlist entry can never reach them.
#[derive(Debug, Clone, Default)]
pub struct SsrfPolicy {
    /// When `true`, every private/ULA/CGN address is allowed.
    allow_private: bool,
    /// Addresses inside any of these blocks are allowed even when
    /// `allow_private` is `false`. Only relaxable ranges are ever exempted.
    allowlist: Vec<IpCidr>,
}

impl SsrfPolicy {
    /// The default, fully-locked-down policy: every special-use range is denied.
    #[must_use]
    pub fn deny_all() -> Self {
        Self {
            allow_private: false,
            allowlist: Vec::new(),
        }
    }

    /// Builds a policy from the process environment
    /// ([`ALLOW_PRIVATE_ENV`] + [`ALLOWLIST_ENV`]).
    ///
    /// Unset / unparseable entries fall back to the locked-down default;
    /// malformed allowlist entries are skipped with a `tracing::warn`.
    #[must_use]
    pub fn from_env() -> Self {
        let allow_private = std::env::var(ALLOW_PRIVATE_ENV)
            .ok()
            .as_deref()
            .map(str::trim)
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

        let allowlist = std::env::var(ALLOWLIST_ENV)
            .ok()
            .map(|raw| parse_allowlist(&raw))
            .unwrap_or_default();

        Self {
            allow_private,
            allowlist,
        }
    }

    /// Overrides the `allow_private` flag (used to layer a CLI flag / MCP param
    /// over the env-derived default). Only ever turns the flag *on*.
    #[must_use]
    pub fn with_allow_private(mut self, allow: bool) -> Self {
        if allow {
            self.allow_private = true;
        }
        self
    }

    /// Appends parsed CIDR/host entries to the allowlist, skipping malformed
    /// ones with a warning. Used to layer CLI/MCP allowlist entries over env.
    #[must_use]
    pub fn with_allowlist_entries<I, S>(mut self, entries: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for entry in entries {
            let entry = entry.as_ref();
            if entry.trim().is_empty() {
                continue;
            }
            match IpCidr::parse(entry) {
                Ok(cidr) => self.allowlist.push(cidr),
                Err(e) => warn!("SSRF: ignoring malformed allowlist entry '{entry}': {e}"),
            }
        }
        self
    }

    /// Returns `true` if this policy relaxes anything at all (used to decide
    /// whether to emit an audit log on the fetch path).
    #[must_use]
    pub fn is_relaxed(&self) -> bool {
        self.allow_private || !self.allowlist.is_empty()
    }

    /// Returns `true` if `ip` is in the *relaxable* set (private/ULA/CGN) **and**
    /// this policy permits it (via `allow_private` / an allowlist match).
    ///
    /// This is the single gate through which any relaxation flows. It returns
    /// `false` for every always-denied range, so callers can safely OR it
    /// against the unconditional deny checks.
    fn permits_relaxable(&self, ip: IpAddr) -> bool {
        if !is_relaxable(ip) {
            return false;
        }
        if self.allow_private {
            return true;
        }
        self.allowlist.iter().any(|cidr| cidr.contains(ip))
    }
}

/// Parses a comma-separated allowlist string into CIDR entries, skipping blanks
/// and warning on malformed entries.
fn parse_allowlist(raw: &str) -> Vec<IpCidr> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|spec| match IpCidr::parse(spec) {
            Ok(cidr) => Some(cidr),
            Err(e) => {
                warn!("SSRF: ignoring malformed allowlist entry '{spec}': {e}");
                None
            }
        })
        .collect()
}

/// Returns `true` if `ip` is in the **relaxable** subset: RFC 1918 private,
/// IPv6 ULA, CGN. These — and only these — can be unblocked by a policy.
///
/// Loopback, link-local (cloud metadata), every other special-use range
/// return `false` here and therefore can never be relaxed.
fn is_relaxable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || is_ipv4_cgn(v4),
        // ULA fc00::/7 — segment[0] high 7 bits == fc00.
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

// ─── IPv4 deny list ──────────────────────────────────────────────────────────

/// Returns `true` if the given IPv4 address is in a denied range.
///
/// Uses the fully-locked-down default policy ([`SsrfPolicy::deny_all`]); every
/// special-use range is denied. See module-level docs for the full CIDR table.
/// For policy-aware validation (the opt-out path), use
/// [`is_denied_ipv4_with_policy`].
#[must_use]
pub fn is_denied_ipv4(ip: Ipv4Addr) -> bool {
    is_denied_ipv4_with_policy(ip, &SsrfPolicy::deny_all())
}

/// Returns `true` if the given IPv4 address is in a denied range, honouring an
/// explicit [`SsrfPolicy`].
///
/// The policy can only relax the *relaxable* subset (RFC 1918 private, CGN);
/// loopback, link-local (cloud metadata), and all other ranges stay denied.
#[must_use]
pub fn is_denied_ipv4_with_policy(ip: Ipv4Addr, policy: &SsrfPolicy) -> bool {
    // Unconditional denies — never relaxable.
    let always_denied = ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_ipv4_documentation(ip)
        || is_ipv4_benchmarking(ip)
        || is_ipv4_protocol_assignments(ip)
        || is_ipv4_6to4_relay(ip)
        || is_ipv4_reserved(ip);
    if always_denied {
        return true;
    }

    // Relaxable subset (private + CGN): denied unless the policy permits it.
    if ip.is_private() || is_ipv4_cgn(ip) {
        return !policy.permits_relaxable(IpAddr::V4(ip));
    }

    false
}

/// `192.0.2.0/24`, `198.51.100.0/24`, `203.0.113.0/24` (RFC 5737).
fn is_ipv4_documentation(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    matches!(
        (octets[0], octets[1], octets[2]),
        (192, 0, 2) | (198, 51, 100) | (203, 0, 113)
    )
}

/// `198.18.0.0/15` (RFC 2544).
fn is_ipv4_benchmarking(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)
}

/// `100.64.0.0/10` -- Carrier-Grade NAT (RFC 6598).
///
/// Shared address space used by ISPs for large-scale NAT. Not routable on
/// the public Internet; often used in cloud VPC internal networking.
fn is_ipv4_cgn(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    // 100.64.0.0/10 = first octet 100, second octet 64..127 (bits: 01xxxxxx)
    octets[0] == 100 && (octets[1] & 0xC0) == 64
}

/// `192.0.0.0/24` -- IETF Protocol Assignments (RFC 6890).
///
/// Includes DS-Lite (`192.0.0.0/29`), NAT64 discovery, and other IETF uses.
fn is_ipv4_protocol_assignments(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 192 && octets[1] == 0 && octets[2] == 0
}

/// `192.88.99.0/24` -- 6to4 Relay Anycast (RFC 7526, deprecated).
fn is_ipv4_6to4_relay(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 192 && octets[1] == 88 && octets[2] == 99
}

/// `240.0.0.0/4` -- Reserved for future use (RFC 1112, Class E).
///
/// Also catches `255.0.0.0/8` through `255.255.255.254` (broadcast
/// `255.255.255.255` is already caught by `is_broadcast()`).
fn is_ipv4_reserved(ip: Ipv4Addr) -> bool {
    ip.octets()[0] >= 240
}

// ─── IPv6 deny list ──────────────────────────────────────────────────────────

/// Returns `true` if the given IPv6 address is in a denied range.
///
/// Uses the fully-locked-down default policy ([`SsrfPolicy::deny_all`]). For the
/// policy-aware opt-out path, use [`is_denied_ipv6_with_policy`].
///
/// Also detects IPv4-mapped IPv6 addresses (`::ffff:x.x.x.x`) and validates
/// the embedded IPv4 address against the IPv4 deny list.
#[must_use]
pub fn is_denied_ipv6(ip: Ipv6Addr) -> bool {
    is_denied_ipv6_with_policy(ip, &SsrfPolicy::deny_all())
}

/// Returns `true` if the given IPv6 address is in a denied range, honouring an
/// explicit [`SsrfPolicy`].
///
/// Only the IPv6 ULA range (`fc00::/7`) and the embedded-IPv4 relaxable subset
/// can be relaxed; every other IPv6 special range stays denied.
#[must_use]
pub fn is_denied_ipv6_with_policy(ip: Ipv6Addr, policy: &SsrfPolicy) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }

    // Check IPv4-mapped IPv6 addresses (::ffff:x.x.x.x)
    // This catches bypass attempts like ::ffff:127.0.0.1
    if let Some(ipv4) = extract_mapped_ipv4(&ip) {
        return is_denied_ipv4_with_policy(ipv4, policy);
    }

    let segments = ip.segments();

    // Link-local (fe80::/10)
    if segments[0] & 0xffc0 == 0xfe80 {
        return true;
    }

    // Site-local (fec0::/10, deprecated but still must be blocked) -- RFC 3879
    if segments[0] & 0xffc0 == 0xfec0 {
        return true;
    }

    // Unique local / ULA (fc00::/7) -- relaxable.
    if segments[0] & 0xfe00 == 0xfc00 {
        return !policy.permits_relaxable(IpAddr::V6(ip));
    }

    // Documentation (2001:db8::/32)
    if segments[0] == 0x2001 && segments[1] == 0x0db8 {
        return true;
    }

    // Discard-Only (100::/64) -- RFC 6666
    if segments[0] == 0x0100 && segments[1..4] == [0, 0, 0] {
        return true;
    }

    // Teredo (2001::/32) -- RFC 4380
    // Teredo tunnels IPv4 inside IPv6; the embedded server/client IPs could be
    // private. Block the entire prefix since it is a tunneling mechanism.
    if segments[0] == 0x2001 && segments[1] == 0x0000 {
        return true;
    }

    // ORCHID v2 (2001:20::/28) -- RFC 7343
    // Overlay Routable Cryptographic Hash Identifiers (non-routable experiment).
    if segments[0] == 0x2001 && (segments[1] & 0xfff0) == 0x0020 {
        return true;
    }

    // 6to4 (2002::/16) -- RFC 3056
    // Embeds an IPv4 address in bits 16..48. The entire prefix is deprecated
    // (RFC 7526) and should not be used for fetching content.
    if segments[0] == 0x2002 {
        return true;
    }

    // NAT64 well-known prefix (64:ff9b::/96) -- RFC 6052
    if segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2..6] == [0, 0, 0, 0] {
        // Embedded IPv4 in last 32 bits
        let embedded = Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            (segments[6] & 0xff) as u8,
            (segments[7] >> 8) as u8,
            (segments[7] & 0xff) as u8,
        );
        return is_denied_ipv4_with_policy(embedded, policy);
    }

    // NAT64 local-use prefix (64:ff9b:1::/48) -- RFC 8215
    // Entire prefix is for local NAT64 deployment; not globally routable.
    segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 0x0001
}

/// Extracts the embedded IPv4 address from an IPv4-mapped IPv6 address.
///
/// Handles both `::ffff:a.b.c.d` and the full-form representation.
pub fn extract_mapped_ipv4(ip: &Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = ip.segments();

    // Standard IPv4-mapped: ::ffff:a.b.c.d
    // Segments: [0, 0, 0, 0, 0, 0xffff, high, low]
    if segments[0..5] == [0, 0, 0, 0, 0] && segments[5] == 0xffff {
        let high = segments[6];
        let low = segments[7];
        return Some(Ipv4Addr::new(
            (high >> 8) as u8,
            (high & 0xff) as u8,
            (low >> 8) as u8,
            (low & 0xff) as u8,
        ));
    }

    // IPv4-compatible (deprecated but still needs blocking): ::a.b.c.d
    // Segments: [0, 0, 0, 0, 0, 0, high, low]
    if segments[0..6] == [0, 0, 0, 0, 0, 0] && (segments[6] != 0 || segments[7] > 1) {
        let high = segments[6];
        let low = segments[7];
        return Some(Ipv4Addr::new(
            (high >> 8) as u8,
            (high & 0xff) as u8,
            (low >> 8) as u8,
            (low & 0xff) as u8,
        ));
    }

    None
}

// ─── Public API ──────────────────────────────────────────────────────────────

/// Validates an IP address against the SSRF deny list (fully-locked-down
/// default policy).
///
/// Returns `Ok(())` if the address is allowed. For the policy-aware opt-out
/// path, use [`validate_ip_with_policy`].
pub fn validate_ip(ip: IpAddr) -> Result<(), NabError> {
    validate_ip_with_policy(ip, &SsrfPolicy::deny_all())
}

/// Validates an IP address against the SSRF deny list, honouring an explicit
/// [`SsrfPolicy`].
///
/// When a relaxed policy permits an otherwise-private address, an audit log is
/// emitted (`tracing::warn`) so the bypass is always visible in logs.
///
/// # Errors
///
/// Returns [`NabError::SsrfBlocked`] if the address is in a denied range that
/// the policy does not relax.
pub fn validate_ip_with_policy(ip: IpAddr, policy: &SsrfPolicy) -> Result<(), NabError> {
    let denied = match ip {
        IpAddr::V4(v4) => is_denied_ipv4_with_policy(v4, policy),
        IpAddr::V6(v6) => is_denied_ipv6_with_policy(v6, policy),
    };
    if denied {
        return Err(NabError::SsrfBlocked(format!(
            "IP address {ip} is in a denied range"
        )));
    }
    // Audit: a relaxed policy let a private/internal address through.
    if policy.is_relaxed() && is_relaxable(ip) {
        warn!(
            allowed_ip = %ip,
            "SSRF: allowing private/internal address via NAB_SSRF opt-out (loopback/metadata stay blocked)"
        );
    }
    Ok(())
}

/// The system lookup of `host`: a blocking `getaddrinfo`. Every name this
/// module vets goes through here, so a test can stand in for the resolver
/// (see [`test_lookup`]).
pub(crate) fn blocking_lookup(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    #[cfg(test)]
    {
        if let Some(answers) = test_lookup::answer(host, port) {
            return Ok(answers);
        }
    }
    Ok(format!("{host}:{port}").to_socket_addrs()?.collect())
}

/// How many name lookups may be in flight at once, process-wide. A lookup
/// cannot be cancelled once started, so a dead resolver ties up at most this
/// many threads; a request that cannot get a permit in time is refused.
const LOOKUP_PERMITS: usize = 8;

/// How long one name lookup may take, permit wait included: past it the name
/// is refused.
pub(crate) const LOOKUP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// The permits of the process-wide lookup pool.
pub(crate) fn lookup_pool() -> &'static std::sync::Arc<tokio::sync::Semaphore> {
    static POOL: std::sync::LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
        std::sync::LazyLock::new(|| {
            std::sync::Arc::new(tokio::sync::Semaphore::new(LOOKUP_PERMITS))
        });
    &POOL
}

/// [`blocking_lookup`] off the async runtime, within `deadline`.
///
/// The lookup runs on its own detached thread, which owns one permit of
/// `pool` until the lookup ends, not until the caller gives up: a timed-out
/// lookup keeps its slot, and no thread starts without a permit. The thread is
/// not a runtime task, so it never holds up runtime shutdown. A timeout, a
/// missing permit in time or a lookup that ends without an answer is an
/// error: the name is refused.
pub(crate) async fn lookup_within(
    pool: &std::sync::Arc<tokio::sync::Semaphore>,
    host: String,
    port: u16,
    deadline: std::time::Duration,
) -> std::io::Result<Vec<SocketAddr>> {
    // A single absolute deadline spans the wait for a permit and the lookup.
    // An answer that lands after it is refused even when the timer has not
    // fired yet.
    let until = tokio::time::Instant::now() + deadline;
    let late = || {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("lookup timed out after {deadline:?}"),
        )
    };
    let attempt = async {
        let slot = take_permit(pool).await?;
        if tokio::time::Instant::now() >= until {
            return Err(late());
        }
        let found = start_lookup(slot, host, port)?
            .await
            .map_err(|_| std::io::Error::other("the lookup thread sent no answer"))?;
        if tokio::time::Instant::now() >= until {
            return Err(late());
        }
        found
    };
    tokio::time::timeout_at(until, attempt)
        .await
        .unwrap_or_else(|_| Err(late()))
}

/// One permit of `pool`, or an error when the pool has been closed.
async fn take_permit(
    pool: &std::sync::Arc<tokio::sync::Semaphore>,
) -> std::io::Result<tokio::sync::OwnedSemaphorePermit> {
    let owned = pool.clone();
    owned
        .acquire_owned()
        .await
        .map_err(|_| std::io::Error::other("no lookup permit can be had: the pool is closed"))
}

/// Runs the lookup on a detached thread that keeps `slot` until it ends, and
/// returns where the answer will arrive. Dropping the receiver drops the
/// answer; the thread still finishes and frees its slot.
fn start_lookup(
    slot: tokio::sync::OwnedSemaphorePermit,
    host: String,
    port: u16,
) -> std::io::Result<tokio::sync::oneshot::Receiver<std::io::Result<Vec<SocketAddr>>>> {
    let (send, receive) = tokio::sync::oneshot::channel();
    let worker = std::thread::Builder::new().name("nab-dns".to_owned());
    worker.spawn(move || {
        let _ = send.send(blocking_lookup(&host, port));
        drop(slot);
    })?;
    Ok(receive)
}

/// [`resolve_and_validate_with_policy`] for async code: the name is looked up
/// by [`lookup_within`] and the answer checked is the answer returned.
///
/// # Errors
///
/// As [`resolve_and_validate_with_policy`], and when the lookup misses its
/// deadline.
#[cfg(any(test, feature = "http3"))]
pub(crate) async fn resolve_and_validate_within(
    pool: &std::sync::Arc<tokio::sync::Semaphore>,
    host: &str,
    port: u16,
    policy: &SsrfPolicy,
    deadline: std::time::Duration,
) -> Result<SocketAddr, NabError> {
    // An address needs no lookup, so it takes no permit and no thread.
    if let Some(checked) = literal_address(host, port, policy) {
        return checked;
    }
    let answer = lookup_within(pool, host.to_owned(), port, deadline).await;
    resolve_and_validate_with(host, port, policy, |_, _| answer)
}

/// Test seam for [`blocking_lookup`]: a name registered here is answered
/// after a delay (a slow resolver) and its lookups are counted. Names are
/// unique per test, so parallel tests do not see each other's.
#[cfg(test)]
pub(crate) mod test_lookup {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct Entry {
        delay: Duration,
        answers: Vec<std::net::IpAddr>,
        lookups: Arc<std::sync::atomic::AtomicUsize>,
        gate: Option<Gate>,
    }

    /// A lookup held until the test lets it go: it says when it has started
    /// and when it has ended. A lookup nobody releases ends after 3 s, so a
    /// failing test cannot hang.
    #[derive(Clone, Default)]
    pub(crate) struct Gate {
        started: Arc<std::sync::atomic::AtomicBool>,
        finished: Arc<std::sync::atomic::AtomicBool>,
        released: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }

    impl Gate {
        pub(crate) fn started(&self) -> bool {
            self.started.load(std::sync::atomic::Ordering::SeqCst)
        }

        pub(crate) fn finished(&self) -> bool {
            self.finished.load(std::sync::atomic::Ordering::SeqCst)
        }

        pub(crate) fn release(&self) {
            *self.released.0.lock().unwrap() = true;
            self.released.1.notify_all();
        }

        fn hold(&self) {
            self.started
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let guard = self.released.0.lock().unwrap();
            let _ = self
                .released
                .1
                .wait_timeout_while(guard, Duration::from_secs(3), |released| !*released);
            self.finished
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    static TABLE: std::sync::LazyLock<Mutex<HashMap<String, Entry>>> =
        std::sync::LazyLock::new(Default::default);

    /// Registers `host`: its lookup sleeps `delay`, then answers `answers`.
    /// Returns the counter of lookups made.
    pub(crate) fn register(
        host: &str,
        delay: Duration,
        answers: Vec<std::net::IpAddr>,
    ) -> Arc<std::sync::atomic::AtomicUsize> {
        let lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        TABLE.lock().unwrap().insert(
            host.to_owned(),
            Entry {
                delay,
                answers,
                lookups: Arc::clone(&lookups),
                gate: None,
            },
        );
        lookups
    }

    /// Registers `host` with a lookup that waits at its [`Gate`] until the
    /// test releases it, then answers `answers`.
    pub(crate) fn register_gated(host: &str, answers: Vec<std::net::IpAddr>) -> Gate {
        let gate = Gate::default();
        TABLE.lock().unwrap().insert(
            host.to_owned(),
            Entry {
                delay: Duration::ZERO,
                answers,
                lookups: Arc::default(),
                gate: Some(gate.clone()),
            },
        );
        gate
    }

    pub(super) fn answer(host: &str, port: u16) -> Option<Vec<SocketAddr>> {
        let (delay, answers, lookups, gate) = {
            let table = TABLE.lock().unwrap();
            let entry = table.get(host)?;
            (
                entry.delay,
                entry.answers.clone(),
                Arc::clone(&entry.lookups),
                entry.gate.clone(),
            )
        };
        lookups.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::thread::sleep(delay);
        if let Some(gate) = gate {
            gate.hold();
        }
        Some(
            answers
                .into_iter()
                .map(|ip| SocketAddr::new(ip, port))
                .collect(),
        )
    }
}

/// Resolves a hostname to IP addresses and validates each against the SSRF
/// deny list (fully-locked-down default policy).
///
/// Returns the first allowed [`SocketAddr`]. For the policy-aware opt-out path,
/// use [`resolve_and_validate_with_policy`].
pub fn resolve_and_validate(host: &str, port: u16) -> Result<SocketAddr, NabError> {
    resolve_and_validate_with_policy(host, port, &SsrfPolicy::deny_all())
}

/// Policy-aware variant of [`resolve_and_validate`].
///
/// # Errors
///
/// Returns [`NabError::SsrfBlocked`] if DNS resolution fails / every resolved
/// address is denied under `policy`.
pub fn resolve_and_validate_with_policy(
    host: &str,
    port: u16,
    policy: &SsrfPolicy,
) -> Result<SocketAddr, NabError> {
    resolve_and_validate_with(host, port, policy, blocking_lookup)
}

/// [`resolve_and_validate_with_policy`] with the lookup passed in: the
/// answers a caller already has (an async lookup it ran under a deadline)
/// are the ones checked, so the checked addresses are the ones dialled.
pub(crate) fn resolve_and_validate_with(
    host: &str,
    port: u16,
    policy: &SsrfPolicy,
    lookup: impl FnOnce(&str, u16) -> std::io::Result<Vec<SocketAddr>>,
) -> Result<SocketAddr, NabError> {
    let addrs = lookup(host, port)
        .map_err(|e| NabError::SsrfBlocked(format!("DNS resolution failed for {host}: {e}")))?;

    if addrs.is_empty() {
        return Err(NabError::SsrfBlocked(format!(
            "DNS resolution returned no addresses for {host}"
        )));
    }

    for addr in &addrs {
        match validate_ip_with_policy(addr.ip(), policy) {
            Ok(()) => return Ok(*addr),
            Err(e) => {
                warn!("SSRF: skipping {addr} for {host}: {e}");
            }
        }
    }

    Err(NabError::SsrfBlocked(format!(
        "all resolved addresses for {host} are in denied ranges: {addrs:?}"
    )))
}

/// Validates a URL's host against the SSRF deny list by resolving DNS
/// (fully-locked-down default policy).
///
/// This is the main entry point for SSRF validation. It:
/// 1. Parses the URL to extract host and port
/// 2. Resolves the hostname via DNS
/// 3. Validates all resolved IPs against the deny list
/// 4. Returns the first allowed `SocketAddr` for DNS pinning
///
/// For the policy-aware opt-out path, use [`validate_url_with_policy`].
pub fn validate_url(url: &Url) -> Result<SocketAddr, NabError> {
    validate_url_with_policy(url, &SsrfPolicy::deny_all())
}

/// Policy-aware variant of [`validate_url`].
///
/// # Errors
///
/// Returns [`NabError::InvalidUrl`] when the URL has no host, [`NabError::SsrfBlocked`]
/// when every candidate address is denied under `policy`.
pub fn validate_url_with_policy(url: &Url, policy: &SsrfPolicy) -> Result<SocketAddr, NabError> {
    validate_url_with_lookup(url, policy, blocking_lookup)
}

/// [`validate_url_with_policy`] with the name lookup passed in.
pub(crate) fn validate_url_with_lookup(
    url: &Url,
    policy: &SsrfPolicy,
    lookup: impl FnOnce(&str, u16) -> std::io::Result<Vec<SocketAddr>>,
) -> Result<SocketAddr, NabError> {
    let host = url
        .host_str()
        .ok_or_else(|| NabError::InvalidUrl(format!("URL has no host: {url}")))?;

    let port = url.port_or_known_default().unwrap_or(443);

    // A raw IP address, bare or in brackets (`[::ffff:127.0.0.1]`), needs no DNS.
    if let Some(checked) = literal_address(host, port, policy) {
        return checked;
    }

    resolve_and_validate_with(host, port, policy, lookup)
}

/// The checked address of an IP-literal `host`, bare or in brackets; `None`
/// for a name. The one place a literal is parsed and vetted, for the sync
/// check and the async one.
fn literal_address(
    host: &str,
    port: u16,
    policy: &SsrfPolicy,
) -> Option<Result<SocketAddr, NabError>> {
    let ip: IpAddr = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .ok()?;
    Some(validate_ip_with_policy(ip, policy).map(|()| SocketAddr::new(ip, port)))
}

/// Validates a redirect target URL against the SSRF deny list (fully-locked-down
/// default policy).
///
/// Called before following each redirect hop to prevent redirect-based SSRF.
pub fn validate_redirect_target(url: &Url) -> Result<(), NabError> {
    validate_redirect_target_with_policy(url, &SsrfPolicy::deny_all())
}

/// Policy-aware variant of [`validate_redirect_target`].
///
/// The redirect target is validated under the *same* policy as the initial
/// request, so an opt-out does not silently widen across a redirect boundary
/// beyond what the user already permitted.
///
/// # Errors
///
/// Returns [`NabError::SsrfBlocked`] for a disallowed scheme / a denied target.
pub fn validate_redirect_target_with_policy(
    url: &Url,
    policy: &SsrfPolicy,
) -> Result<(), NabError> {
    // Only validate http/https schemes
    match url.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(NabError::SsrfBlocked(format!(
                "disallowed redirect scheme '{scheme}'"
            )));
        }
    }

    validate_url_with_policy(url, policy).map(|_| ())
}

// ─── Browser requests ────────────────────────────────────────────────────────

/// Script installed on every new render document, before any page script.
/// Both browser paths use it. It removes what would let a page act outside
/// the render's guards: `window.open` (a popup is a target nab does not
/// see), the WebRTC constructors and WebTransport (UDP that bypasses the render
/// proxy; nab
/// cannot set Chrome's launch flag that would keep it proxied), and the
/// worker constructors and service worker registration (worker traffic is
/// not seen by the render's document hook). Frames are refused separately,
/// by failing every subframe document at that hook.
#[doc(hidden)]
pub const RENDER_PAGE_LOCKDOWN: &str = "window.open = () => null; \
     for (const name of ['RTCPeerConnection', 'webkitRTCPeerConnection', 'RTCDataChannel', \
     'WebTransport', 'Worker', 'SharedWorker']) { \
     try { Object.defineProperty(window, name, { value: undefined, configurable: false }); } catch (e) {} } \
     try { Object.defineProperty(Navigator.prototype, 'serviceWorker', \
     { get: () => undefined, configurable: false }); } catch (e) {}";

/// Validates one request the login page's browser is about to make
/// (navigation, redirect hop or sub-resource), and the first URL of a render.
///
/// Unlike [`validate_url_with_policy`], which returns the first allowed answer
/// for a connection nab pins itself, this refuses a name if *any* DNS answer
/// is denied: Chrome resolves the name on its own and may connect to any of
/// them.
///
/// Local page schemes (`about:`, `data:`, `blob:`, Chrome internals) are not
/// network targets and pass.
///
/// # Errors
///
/// Returns [`NabError::SsrfBlocked`] for a disallowed scheme, a denied address,
/// or a name with at least one denied answer.
pub(crate) fn validate_browser_request(url: &Url, policy: &SsrfPolicy) -> Result<(), NabError> {
    browser_request_with_resolver(url, policy, blocking_lookup)
}

/// [`validate_browser_request`] with the DNS lookup passed in, so tests can
/// supply answers.
fn browser_request_with_resolver(
    url: &Url,
    policy: &SsrfPolicy,
    resolve: impl FnOnce(&str, u16) -> std::io::Result<Vec<SocketAddr>>,
) -> Result<(), NabError> {
    if matches!(
        url.scheme(),
        "about" | "data" | "blob" | "chrome" | "chrome-extension" | "devtools"
    ) {
        return Ok(());
    }
    let Some(url::Host::Domain(name)) = url.host() else {
        // IP literal (or no host): checked without DNS.
        return validate_redirect_target_with_policy(url, policy);
    };
    if !matches!(url.scheme(), "http" | "https") {
        return Err(NabError::SsrfBlocked(format!(
            "disallowed redirect scheme '{}'",
            url.scheme()
        )));
    }
    // One lookup, every answer checked: Chrome may connect to any of them.
    let port = url.port_or_known_default().unwrap_or(443);
    let answers = resolve(name, port)
        .map_err(|e| NabError::SsrfBlocked(format!("cannot resolve {name}: {e}")))?;
    check_every_answer(name, &answers, policy)
}

/// Validates the first URL a browser render opens. Only `http`/`https` start a
/// render: the local page schemes [`validate_browser_request`] lets through
/// for sub-requests are refused here. Both browser paths call this before
/// navigating.
///
/// # Errors
///
/// Returns [`NabError::SsrfBlocked`] for a non-http(s) scheme or any refusal
/// from [`validate_browser_request`].
#[doc(hidden)]
pub fn validate_render_target(url: &Url, policy: &SsrfPolicy) -> Result<(), NabError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(NabError::SsrfBlocked(format!(
            "render target scheme '{}' is not http(s)",
            url.scheme()
        )));
    }
    validate_browser_request(url, policy)
}

/// Fails unless every answer passes `policy`; an empty answer set fails too.
pub(crate) fn check_every_answer(
    name: &str,
    answers: &[SocketAddr],
    policy: &SsrfPolicy,
) -> Result<(), NabError> {
    if answers.is_empty() {
        return Err(NabError::SsrfBlocked(format!("{name} has no addresses")));
    }
    for answer in answers {
        validate_ip_with_policy(answer.ip(), policy)
            .map_err(|e| NabError::SsrfBlocked(format!("{name} has a denied DNS answer: {e}")))?;
    }
    Ok(())
}

/// Where a 3xx response sends the browser, or the next hop of a login's
/// checked transport: `location` resolved against `request_url`, for
/// 301/302/303/307/308 only (a 300 or 304 body is rendered, not followed).
/// `None` for any other status, a missing `Location` or an unparseable
/// request URL. A `Location` that does not resolve is returned as-is, so the
/// caller's own check refuses it.
#[must_use]
pub(crate) fn redirect_location(
    request_url: &str,
    status: u16,
    location: Option<&str>,
) -> Option<String> {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let location = location?;
    let base = Url::parse(request_url).ok()?;
    Some(
        base.join(location)
            .map_or_else(|_| location.to_string(), String::from),
    )
}

/// How the login page's Fetch guard settles one `Fetch.requestPaused` event,
/// from [`paused_step`].
#[cfg(any(feature = "browser", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PausedStep {
    /// Request stage: check this URL, then `Fetch.continueRequest` or fail.
    CheckRequest(String),
    /// Response stage of a 3xx: check the redirect target, then
    /// `Fetch.continueResponse` or fail.
    CheckRedirect(String),
    /// A response with nothing to check: resume it unchanged.
    Resume,
}

/// Where in its life a request was paused.
#[cfg(any(feature = "browser", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PausedStage<'a> {
    /// Before the request is sent.
    Request,
    /// A response arrived; `location` is its `Location` header, if any.
    Response {
        /// HTTP status code.
        status: u16,
        /// `Location` header value.
        location: Option<&'a str>,
    },
    /// The request failed (`responseErrorReason`), so there is no response.
    ResponseError,
}

/// Decides how the login guard settles a paused request.
#[cfg(any(feature = "browser", test))]
#[must_use]
pub(crate) fn paused_step(request_url: &str, stage: PausedStage<'_>) -> PausedStep {
    let (status, location) = match stage {
        PausedStage::Request => return PausedStep::CheckRequest(request_url.to_string()),
        // Nothing reached the browser; let Chrome report the failure.
        PausedStage::ResponseError => return PausedStep::Resume,
        PausedStage::Response { status, location } => (status, location),
    };
    redirect_location(request_url, status, location)
        .map_or(PausedStep::Resume, PausedStep::CheckRedirect)
}

#[cfg(test)]
mod browser_request_tests {
    use super::*;

    fn answer(ip: &str) -> SocketAddr {
        SocketAddr::new(ip.parse().unwrap(), 443)
    }

    fn browser_check(raw: &str) -> Result<(), NabError> {
        validate_browser_request(&Url::parse(raw).unwrap(), &SsrfPolicy::deny_all())
    }

    // No injectable resolver exists, so the mixed-answer rule is proven on the
    // pure helper that `validate_browser_request` feeds its DNS answers to.
    #[test]
    fn mixed_public_and_loopback_answers_are_refused() {
        let answers = [answer("1.1.1.1"), answer("127.0.0.1")];
        let result = check_every_answer("mixed.test", &answers, &SsrfPolicy::deny_all());
        assert!(matches!(result, Err(NabError::SsrfBlocked(_))));
    }

    #[test]
    fn all_public_answers_pass_and_no_answers_fail() {
        let policy = SsrfPolicy::deny_all();
        let public = [answer("1.1.1.1"), answer("2606:4700:4700::1111")];
        assert!(check_every_answer("public.test", &public, &policy).is_ok());
        assert!(check_every_answer("empty.test", &[], &policy).is_err());
    }

    #[test]
    fn browser_request_schemes_and_literals() {
        assert!(browser_check("about:blank").is_ok());
        assert!(browser_check("data:text/plain,hi").is_ok());
        assert!(browser_check("http://1.1.1.1/").is_ok());
        assert!(browser_check("http://127.0.0.1/").is_err());
        assert!(browser_check("http://[::ffff:127.0.0.1]/").is_err());
        assert!(browser_check("http://10.0.0.5/").is_err());
        assert!(browser_check("file:///etc/passwd").is_err());
        assert!(browser_check("http://localhost/").is_err());
    }

    #[test]
    fn render_target_accepts_only_public_http_urls() {
        let check =
            |raw: &str| validate_render_target(&Url::parse(raw).unwrap(), &SsrfPolicy::deny_all());
        assert!(check("https://1.1.1.1/").is_ok());
        assert!(check("http://1.1.1.1/").is_ok());
        assert!(check("about:blank").is_err());
        assert!(check("data:text/html,hi").is_err());
        assert!(check("file:///etc/passwd").is_err());
        assert!(check("blob:https://1.1.1.1/0b1c").is_err());
        assert!(check("javascript:alert(1)").is_err());
        assert!(check("http://127.0.0.1/").is_err());
    }

    #[test]
    fn browser_request_refuses_a_name_with_one_loopback_answer() {
        let url = Url::parse("https://mixed.test/").unwrap();
        let mixed = |_: &str, _: u16| Ok(vec![answer("1.1.1.1"), answer("127.0.0.1")]);
        let public = |_: &str, _: u16| Ok(vec![answer("1.1.1.1")]);
        let policy = SsrfPolicy::deny_all();
        assert!(matches!(
            browser_request_with_resolver(&url, &policy, mixed),
            Err(NabError::SsrfBlocked(_))
        ));
        assert!(browser_request_with_resolver(&url, &policy, public).is_ok());
    }

    #[test]
    fn paused_step_covers_each_stage() {
        let page = "https://1.1.1.1/a";
        let ok = PausedStage::Response {
            status: 200,
            location: None,
        };
        let moved = PausedStage::Response {
            status: 302,
            location: Some("/b"),
        };
        let check = PausedStep::CheckRequest(page.to_string());
        assert_eq!(paused_step(page, PausedStage::Request), check);
        let redirect = PausedStep::CheckRedirect("https://1.1.1.1/b".to_string());
        assert_eq!(paused_step(page, moved), redirect);
        assert_eq!(paused_step(page, ok), PausedStep::Resume);
        assert_eq!(
            paused_step(page, PausedStage::ResponseError),
            PausedStep::Resume
        );
    }

    #[test]
    fn redirect_location_resolves_only_redirect_statuses() {
        let base = "https://1.1.1.1/a/b";
        assert_eq!(
            redirect_location(base, 302, Some("/next")).as_deref(),
            Some("https://1.1.1.1/next")
        );
        assert_eq!(
            redirect_location(base, 308, Some("http://127.0.0.1/")).as_deref(),
            Some("http://127.0.0.1/")
        );
        assert_eq!(redirect_location(base, 200, Some("/next")), None);
        assert_eq!(redirect_location(base, 304, Some("/next")), None);
        assert_eq!(redirect_location(base, 302, None), None);
    }
}
