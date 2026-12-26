// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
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
    // An exact-host login is shown with its TOTP. A parent-domain login is
    // shown only after the user agrees, and without a generated TOTP.
    let cred = match auth.get_credential_for_url(url)? {
        Some(cred) => Some(cred),
        None => super::parent_login::choose(auth.get_all_logins_for_url(url)?)?
            .map(|login| login.credential().clone()),
    };
    match cred {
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
