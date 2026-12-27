// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Streaming service providers

mod common;
pub mod dr;
pub mod generic;
pub mod nrk;
pub mod svt;
pub mod yle;

pub use dr::DrProvider;
pub use generic::GenericHlsProvider;
pub use nrk::NrkProvider;
pub use svt::SvtProvider;
pub use yle::YleProvider;
