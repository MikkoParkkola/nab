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
        outln!("\nSearched:");
        outln!("   1. 1Password TOTP");
        outln!("   2. SMS via Beeper");
        outln!("   3. Email via Gmail");
    }

    Ok(())
}
