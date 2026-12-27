// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
pub mod ffmpeg;
pub mod native_hls;
pub mod streamlink;

pub use ffmpeg::FfmpegBackend;
pub use native_hls::NativeHlsBackend;
pub use streamlink::StreamlinkBackend;
