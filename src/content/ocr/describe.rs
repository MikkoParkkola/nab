// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Says what a picture shows, with the language model built into macOS.
//!
//! The model has only a Swift interface, so a small helper program
//! (`helpers/describe-picture.swift`) talks to it. The release build carries the
//! helper inside nab; a build without it reads the text in pictures and nothing
//! more. One helper process per picture: the model runs in a system service, so
//! starting the process costs about 10 ms.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio::time::Instant;

/// The helper program, empty in a build without it (see `build.rs`).
static HELPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/describe-picture"));

/// The most a description may add to one picture, waiting for its turn included:
/// about a second each for the pictures read at once, and more than 4 seconds
/// for the first one while macOS loads the model.
const PER_PICTURE: Duration = Duration::from_secs(10);

/// No description starts later than this after the first: the rest of a page's
/// time belongs to the text in its pictures.
const PER_PAGE: Duration = Duration::from_secs(15);

/// The most the helper may print.
const ANSWER_LIMIT: u64 = 4096;

/// Helpers running at once, whoever asks. Six pictures took 11.4 s one by one,
/// 6.6 s two at a time and no less with three.
static TURN: Semaphore = Semaphore::const_new(2);

/// A working helper.
pub(in crate::content) struct Describer {
    program: PathBuf,
    turn: &'static Semaphore,
    /// See [`PER_PICTURE`].
    pub(super) limit: Duration,
    /// See [`PER_PAGE`].
    until: Instant,
    /// Pictures that got no answer; the page says how many.
    missed: AtomicUsize,
    /// Changes with the helper and with macOS, whose updates change the model.
    pub(super) version: String,
}

/// What the helper said about one picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::content) enum Description {
    /// The words to put before the picture's text; empty when the model
    /// refuses this picture.
    Words(String),
    /// Nothing this time (no time left, or the helper failed): ask again at the
    /// next fetch.
    Missing,
}

impl Describer {
    /// The helper this nab carries, or why pictures cannot be described here.
    pub(in crate::content) async fn start() -> std::result::Result<Self, String> {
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
        let answer = tokio::time::timeout(PER_PICTURE, ask(&program, &[])).await;
        let version = match answer {
            Ok(Ok(Answer {
                available: Some(version),
                ..
            })) => version,
            Ok(Ok(Answer {
                unavailable: Some(reason),
                ..
            })) => return Err(reason),
            Ok(Err(error)) => {
                tracing::debug!("picture helper failed: {error:#}");
                return Err(NO_START.to_owned());
            }
            _ => return Err(NO_START.to_owned()),
        };
        // Part of a directory name.
        let version: String = version
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(40)
            .collect();
        let helper = hex::encode(Sha256::digest(HELPER));
        Ok(Self {
            program,
            turn,
            limit: PER_PICTURE,
            until: Instant::now() + PER_PAGE,
            missed: AtomicUsize::new(0),
            version: format!("{}-{version}", &helper[..12]),
        })
    }

    /// How many pictures got no answer so far.
    /// Without the time limit of a web page: the caller has its own.
    pub(in crate::content) fn without_page_limit(mut self) -> Self {
        self.until += Duration::from_secs(3600);
        self
    }

    pub(super) fn missed(&self) -> usize {
        self.missed.load(Ordering::Relaxed)
    }

    /// What the picture in `bytes` shows.
    pub(in crate::content) async fn describe(&self, bytes: &[u8]) -> Description {
        let found = self.try_to_describe(bytes).await;
        if found == Description::Missing {
            self.missed.fetch_add(1, Ordering::Relaxed);
        }
        found
    }

    async fn try_to_describe(&self, bytes: &[u8]) -> Description {
        // Not even waiting for a turn: the text must be out before the page's end.
        if Instant::now() >= self.until {
            return Description::Missing;
        }
        let answer = tokio::time::timeout(self.limit, async {
            let _turn = self.turn.acquire().await?;
            anyhow::ensure!(Instant::now() < self.until, "the page's time is over");
            ask(&self.program, bytes).await
        })
        .await;
        match answer {
            Ok(Ok(answer)) => answer.words(),
            Ok(Err(error)) => {
                tracing::debug!("picture not described: {error:#}");
                Description::Missing
            }
            Err(_) => {
                tracing::debug!("picture not described: time limit");
                Description::Missing
            }
        }
    }
}

/// Ends a sentence that says what a picture shows; a drawn picture gets only its kind.
pub(in crate::content) const BY_MACOS: &str = " (described by macOS)";

const NO_START: &str = "the picture helper did not start; it needs macOS 27 or later";

/// The one line the helper prints; see `helpers/describe-picture.swift`.
#[derive(serde::Deserialize)]
struct Answer {
    available: Option<String>,
    unavailable: Option<String>,
    refused: Option<String>,
    kind: Option<String>,
    description: Option<String>,
}

impl Answer {
    fn words(self) -> Description {
        if self.refused.is_some() {
            return Description::Words(String::new());
        }
        let (Some(kind), Some(description)) = (self.kind, self.description) else {
            return Description::Missing;
        };
        // The model misreads drawn pictures (4 of 11 right, against 8 of 11 for
        // their kind and their printed text), so its sentence is left out there.
        let kind = match kind.as_str() {
            "chart" => "Chart.",
            "diagram" => "Diagram.",
            "map" => "Map.",
            "screenshot" => "Screenshot.",
            "document" => "Document.",
            _ => {
                // On one line, and unable to close the `[Image: …]` it goes into.
                let line = description.replace(['[', ']'], "");
                let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
                return if line.is_empty() {
                    Description::Missing
                } else {
                    Description::Words(format!("{line}{BY_MACOS}"))
                };
            }
        };
        Description::Words(kind.to_owned())
    }
}

/// Run `program` with `picture` on its stdin. It gets no arguments and an empty
/// environment, and dies with this future.
async fn ask(program: &Path, picture: &[u8]) -> Result<Answer> {
    let mut child = tokio::process::Command::new(program)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("start the picture helper")?;
    let mut stdin = child.stdin.take().context("helper stdin")?;
    let stdout = child.stdout.take().context("helper stdout")?;
    let mut answer = Vec::new();
    let mut printed = stdout.take(ANSWER_LIMIT);
    let ((), read) = tokio::join!(
        async move {
            // A helper that answers without reading everything closes the pipe:
            // its answer counts, not this.
            let _ = stdin.write_all(picture).await;
        },
        printed.read_to_end(&mut answer),
    );
    // It has said all that counts; end it if it has more to say, and reap it.
    let _ = child.kill().await;
    read.context("read the picture helper's answer")?;
    serde_json::from_slice(&answer).context("the picture helper's answer")
}

/// Write `helper` below `dir` unless the same file is there already.
fn unpack(helper: &[u8], dir: &Path) -> Result<PathBuf> {
    let path = dir.join(format!(
        "describe-picture-{}",
        hex::encode(Sha256::digest(helper))
    ));
    if std::fs::read(&path).is_ok_and(|found| found == helper) {
        return Ok(path);
    }
    std::fs::create_dir_all(dir)?;
    let mut new = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut new, helper)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let only_owner = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(dir, only_owner.clone())?;
        std::fs::set_permissions(new.path(), only_owner)?;
    }
    // Closed before it is renamed: a program open for writing cannot start.
    new.into_temp_path().persist(&path)?;
    Ok(path)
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
    async fn a_helper_waits_for_its_turn() {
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

    /// A picture that waited for its turn past the page's limit starts no helper.
    #[tokio::test]
    async fn waiting_for_a_turn_does_not_outlast_the_page_limit() {
        let mut describer = Describer::stand_in("helper.sh", Duration::from_secs(20))
            .await
            .expect("helper");
        describer.until = Instant::now() + Duration::from_millis(200);
        let turn = describer.turn.acquire().await.expect("turn");
        let (found, ()) = tokio::join!(describer.describe(b"photo"), async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            drop(turn);
        });
        assert_eq!(found, Description::Missing);

        // After the limit nobody waits at all.
        let _turn = describer.turn.acquire().await.expect("turn");
        let late = tokio::time::timeout(Duration::from_secs(5), describer.describe(b"photo"));
        assert_eq!(late.await.expect("at once"), Description::Missing);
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
