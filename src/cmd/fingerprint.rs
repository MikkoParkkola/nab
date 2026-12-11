pub fn cmd_fingerprint(count: usize) {
    println!("lint probe");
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
