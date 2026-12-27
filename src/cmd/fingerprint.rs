// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
pub fn cmd_fingerprint(count: usize) {
    outln!("🎭 Generating {count} browser fingerprints:\n");

    for i in 0..count {
        let profile = nab::random_profile();
        outln!("Profile {}:", i + 1);
        outln!("   UA: {}", profile.user_agent);
        outln!("   Accept-Language: {}", profile.accept_language);
        if !profile.sec_ch_ua.is_empty() {
            outln!("   Sec-CH-UA: {}", profile.sec_ch_ua);
        }
        outln!();
    }
}
