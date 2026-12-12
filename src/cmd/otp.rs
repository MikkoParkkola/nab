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
    } else {
        outln!("❌ No OTP code found from any source");
        // 1Password gives no code for a login saved for another host; say so
        // rather than look like nothing was saved.
        let op = nab::OnePasswordAuth::new(None);
        if nab::OnePasswordAuth::is_available()
            && let Ok(logins) = op.get_all_logins_for_url(&format!("https://{clean_domain}"))
            && let Some(login) = logins.first()
            && let Some(note) = super::parent_login::otp_elsewhere_note(login.host_check())
        {
            outln!("\n{note}");
        }
        outln!("\nSearched:");
        outln!("   1. 1Password TOTP");
        outln!("   2. SMS via Beeper");
        outln!("   3. Email via Gmail");
    }

    Ok(())
}
