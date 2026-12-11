use anyhow::Result;

use nab::OnePasswordAuth;

pub fn cmd_auth(url: &str) -> Result<()> {
    if !OnePasswordAuth::is_available() {
        outln!("❌ 1Password CLI not available or not authenticated");
        outln!("   Run: op signin");
        return Ok(());
    }

    outln!("🔐 Searching 1Password for: {url}");

    let auth = OnePasswordAuth::new(None);
    match auth.get_credential_for_url(url)? {
        Some(cred) => {
            outln!("\n✅ Found credential:");
            outln!("   Title: {}", cred.title);
            if let Some(ref username) = cred.username {
                outln!("   Username: {username}");
            }
            if cred.password.is_some() {
                outln!("   Password: [present]");
            }
            if let Some(ref totp) = cred.totp {
                outln!("   TOTP: {totp}");
            }
            if let Some(ref passkey) = cred.passkey_credential_id {
                outln!("   Passkey: {passkey}");
            }
        }
        None => {
            outln!("\n❌ No credential found for this URL");
        }
    }

    Ok(())
}
