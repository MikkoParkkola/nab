// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Print the bundled browser versions nab presents in its fingerprints.
//!
//! The list is bundled and refreshed with each release; nab does not fetch it
//! at run time any more (MIK-11367).

use nab::fingerprint::autoupdate::BrowserVersions;

fn main() {
    println!("Bundled browser versions (no runtime refresh)\n");

    let versions = BrowserVersions::default();

    println!("Chrome versions: {:?}", versions.chrome);
    println!("Firefox versions: {:?}", versions.firefox);
    println!("Safari versions: {:?}", versions.safari);
}
