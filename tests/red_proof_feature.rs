//! RED PROOF for MIK-11443 CI.4, never to be merged: a test file gated on a
//! feature (pdf) that is enabled by a test row, but that no row selects. The
//! feature test row check must turn red for this file alone.
#![cfg(feature = "pdf")]

#[test]
fn red_proof_this_file_is_not_run_by_any_row() {}
