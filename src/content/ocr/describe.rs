//! Says what a picture shows, with the language model built into macOS.
//!
//! The model has only a Swift interface, so a small helper program
//! (`helpers/describe-picture.swift`) talks to it. The release build carries the
//! helper inside nab; a build without it reads the text in pictures and nothing
//! more. One helper process per picture: the model runs in a system service, so
//! starting the process costs about 10 ms.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio::time::Instant;

/// The helper program, empty in a build without it (see `build.rs`).
static HELPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/describe-picture"));

/// The most a description may add to one picture, waiting for its turn included.
const PER_PICTURE: Duration = Duration::from_secs(4);

/// No description starts later than this after the first: the rest of a page's
/// time belongs to the text in its pictures.
const PER_PAGE: Duration = Duration::from_secs(15);

/// The most the helper may print.
const ANSWER_LIMIT: u64 = 4096;

/// The model answers one request after the other, whoever asks.
static TURN: Semaphore = Semaphore::const_new(1);

/// A working helper.
pub(super) struct Describer {
    program: PathBuf,
    turn: &'static Semaphore,
    /// See [`PER_PICTURE`].
    pub(super) limit: Duration,
    /// See [`PER_PAGE`].
    until: Instant,
    /// Changes with the helper and with macOS, whose updates change the model.
    pub(super) version: String,
}

/// What the helper said about one picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Description {
    /// The words to put before the picture's text; empty when the model
    /// refuses this picture.
    Words(String),
    /// Nothing this time (no time left, or the helper failed): ask again at the
    /// next fetch.
    Missing,
}

impl Describer {
    /// The helper this nab carries, or why pictures cannot be described here.
    pub(super) async fn start() -> std::result::Result<Self, String> {
        if HELPER.is_empty() {
            return Err(if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
                "this copy of nab was built without the macOS picture helper"
            } else {
                "that needs a Mac with Apple silicon and macOS 27"
            }
            .to_owned());
        }
        let program = dirs::data_local_dir()
            .context("no home directory")
            .and_then(|base| unpack(HELPER, &base.join("nab/helpers")))
            .map_err(|error| {
                tracing::debug!("picture helper not unpacked: {error:#}");
                "the macOS picture helper could not be written to disk".to_owned()
            })?;
        Self::with_program(program, &TURN).await
    }

    /// Ask `program` whether the model is there.
    async fn with_program(
        program: PathBuf,
        turn: &'static Semaphore,
    ) -> std::result::Result<Self, String> {
        let _ = (&program, turn);
        Err("not built yet".to_owned())
    }

    /// What the picture in `bytes` shows.
    pub(super) async fn describe(&self, bytes: &[u8]) -> Description {
        let _ = (bytes, &self.program, self.turn, self.until);
        Description::Missing
    }
}

/// Write `helper` below `dir` unless the same file is there already.
fn unpack(helper: &[u8], dir: &Path) -> Result<PathBuf> {
    let _ = helper;
    Ok(dir.to_path_buf())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    impl Describer {
        /// A describer that runs `tests/fixtures/describe/<script>`, with a turn
        /// of its own.
        pub(in crate::content::ocr) async fn stand_in(
            script: &str,
            limit: Duration,
        ) -> std::result::Result<Self, String> {
            let program = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/describe")
                .join(script);
            let turn = Box::leak(Box::new(Semaphore::new(1)));
            let mut describer = Self::with_program(program, turn).await?;
            describer.limit = limit;
            Ok(describer)
        }

        /// As if the page's time for descriptions were over.
        pub(in crate::content::ocr) fn out_of_time(&mut self) {
            self.until = Instant::now();
        }
    }

    #[tokio::test]
    async fn a_mac_without_the_model_says_why() {
        let found = Describer::stand_in("switched-off.sh", PER_PICTURE).await;
        assert_eq!(
            found.err().as_deref(),
            Some("Apple Intelligence is switched off")
        );
        let found = Describer::stand_in("no-such-file", PER_PICTURE).await;
        assert!(found.is_err());
    }

    #[tokio::test]
    async fn one_helper_runs_at_a_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        let describer = Describer::stand_in("helper.sh", Duration::from_secs(20))
            .await
            .expect("helper");
        let picture = format!("turns {}", dir.path().join("lock").display());
        let one = || describer.describe(picture.as_bytes());
        let (a, b, c) = tokio::join!(one(), one(), one());
        let alone = Description::Words("alone (described by macOS)".to_owned());
        assert_eq!([a, b, c], [alone.clone(), alone.clone(), alone]);
    }

    /// A helper someone changed on disk is replaced, never run.
    #[test]
    fn a_changed_helper_file_is_written_again() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = home.path().join("helpers");
        let path = unpack(b"helper", &dir).expect("unpack");
        assert_eq!(std::fs::read(&path).expect("read"), b"helper");
        let mode = |p: &Path| std::fs::metadata(p).expect("file").permissions().mode() & 0o777;
        assert_eq!((mode(&path), mode(&dir)), (0o700, 0o700));
        std::fs::write(&path, b"changed").expect("write");
        assert_eq!(unpack(b"helper", &dir).expect("again"), path);
        assert_eq!(std::fs::read(&path).expect("read"), b"helper");
        assert_ne!(unpack(b"newer", &dir).expect("newer"), path);
    }
}
