// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
use anyhow::Result;

use nab::OtpRetriever;

pub fn cmd_otp(domain: &str) -> Result<()> {
    outln!("🔐 Searching for OTP codes for: {domain}\n");

    // Extract domain from URL if needed (falls back to raw input)
    let extracted = super::extract_domain(domain);
    let clean_domain = if extracted.is_empty() {
        domain.to_string()
    } else {
        extracted
    };

    if let Some(otp) = OtpRetriever::get_otp_for_domain(&clean_domain)? {
        outln!("✅ Found OTP code!");
        outln!("   Code: {}", otp.code);
        outln!("   Source: {}", otp.source);
        if let Some(expires) = otp.expires_in_seconds {
            outln!("   Expires in: {expires}s");
        }
        // A code from SMS or email says nothing about the saved login: say so.
        if let Some(note) = parent_login_note(&clean_domain) {
            outln!("\n{note}");
        }
    } else {
        outln!("❌ No OTP code found from any source");
        if let Some(note) = parent_login_note(&clean_domain) {
            outln!("\n{note}");
        }
        outln!("\nSearched:");
        outln!("   1. 1Password TOTP");
        outln!("   2. SMS via Beeper");
        outln!("   3. Email via Gmail");
    }

    Ok(())
}

/// The note for a 1Password login saved for another host than `domain`:
/// 1Password gives no code for it, and without the note it would look as if
/// nothing was saved.
fn parent_login_note(domain: &str) -> Option<String> {
    if !nab::OnePasswordAuth::is_available() {
        return None;
    }
    let logins = nab::OnePasswordAuth::new(None)
        .get_all_logins_for_url(&format!("https://{domain}"))
        .ok()?;
    super::parent_login::otp_elsewhere_note(logins.first()?.host_check())
}
