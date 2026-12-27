// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Cohere Transcribe 2.0 Nano: the languages Parakeet does not know.
//!
//! `fluidaudiocli cohere-transcribe` runs the model but does not download it, so nab
//! does, once. Model: <https://huggingface.co/FluidInference/cohere-transcribe-2.0-nano-coreml>,
//! made from Cohere's `cohere-transcribe-2.0-nano`, Apache-2.0.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

use super::{AnalysisError, FluidTranscribeOutput, FluidWordTiming, Result};

/// The languages this model writes and Parakeet does not.
pub(super) const LANGUAGES: &[&str] = &["zh", "ja", "ko", "vi", "ar"];
pub(super) const MODEL: &str = "cohere-transcribe-2.0-nano";

/// The program does not say how sure the model was.
const CONFIDENCE: f32 = 0.9;

const SOURCE: &str = "https://huggingface.co/FluidInference/cohere-transcribe-2.0-nano-coreml/resolve/e7abe35295a4d6e7cea3d8c81655f7223f10b31f/q8";

/// Every file of the model with its SHA-256.
const FILES: &[(&str, &str)] = &[
    (
        "alignment_tokenizer.json",
        "f8cc0473d6eddf38289a2084c3a12bbf211911ff95819fe5f3ee43c113bb1587",
    ),
    (
        "cohere_alignment_head.mlmodelc/analytics/coremldata.bin",
        "80194757ad5bf93ade57a102ee9c1dd9af4537eb0d7090d47fcd88b0c2100f4f",
    ),
    (
        "cohere_alignment_head.mlmodelc/coremldata.bin",
        "3477c0b78200a83872070a506e9dd0ab75118866750d23a3dccd5e35e4960abe",
    ),
    (
        "cohere_alignment_head.mlmodelc/metadata.json",
        "55194e468d8359eb432a81b07a4cabe459aeaac8b75d777457e10eb862c206b3",
    ),
    (
        "cohere_alignment_head.mlmodelc/model.mil",
        "7574ddbac4741b9bcd635998a5f2f1111e0d191db3e5e971de5c6fc900e54561",
    ),
    (
        "cohere_alignment_head.mlmodelc/weights/weight.bin",
        "f7d7d7f7b0554a406c1955d85b8a018df8e9460b08c18aae1d60f19a93540f2e",
    ),
    (
        "cohere_cross_kv.mlmodelc/analytics/coremldata.bin",
        "d0a57fa09e967b8dc6cf4c7eee3f18573851e5fad59f88ec8d9342c87e544393",
    ),
    (
        "cohere_cross_kv.mlmodelc/coremldata.bin",
        "31d91870cebca71a254aaac74d610a9bfb5255a69e35314b0c4acaf1979fdf56",
    ),
    (
        "cohere_cross_kv.mlmodelc/metadata.json",
        "1a6b24a3e0a9061e104950c7cb67f4aba648f8318973b8477b7ed9abc6392bff",
    ),
    (
        "cohere_cross_kv.mlmodelc/model.mil",
        "3da561cffc85ae35d080fd3183a937de2d68f98b15a1b5904d47cc5bb928ed9f",
    ),
    (
        "cohere_cross_kv.mlmodelc/weights/weight.bin",
        "9bb78b81803bcbf2e4d194dfebf2e84a96359fc56d94404bab3a80b661d328d7",
    ),
    (
        "cohere_decoder_cache_external_v5_int8.mlmodelc/analytics/coremldata.bin",
        "d2db31cba9f1bce69328b494634b0e600c0d3edd6839821d4a143357711fafd3",
    ),
    (
        "cohere_decoder_cache_external_v5_int8.mlmodelc/coremldata.bin",
        "a9135d4ea66cc3b0458b91426fd82e574e973ce25ffeb974c14db90043fe8725",
    ),
    (
        "cohere_decoder_cache_external_v5_int8.mlmodelc/metadata.json",
        "2b476dae224f26b5ce2b997e81d6426283435165667e347132ac453c19870395",
    ),
    (
        "cohere_decoder_cache_external_v5_int8.mlmodelc/model.mil",
        "96d840cbd1117078d602cf2b6015b641f9369322c4acd78f0f2d3f693aed0f86",
    ),
    (
        "cohere_decoder_cache_external_v5_int8.mlmodelc/weights/weight.bin",
        "1151b9245a6a68e1fd2479805e6032943ba20e9903d53ec54442602010cf728b",
    ),
    (
        "cohere_encoder_v3.mlmodelc/analytics/coremldata.bin",
        "c467108ec9242bedfdc18019cd433fd7af1aeaeee579b1ca7282f7cb78cc0287",
    ),
    (
        "cohere_encoder_v3.mlmodelc/coremldata.bin",
        "a8a91233101c67e7cf5b20651960075b78cb84ddfefe5ddcbf2ff364c1505192",
    ),
    (
        "cohere_encoder_v3.mlmodelc/metadata.json",
        "35483b73da322692e7900ed793e8aa8430a89da6bc436f021fee4d32a2e4a5ab",
    ),
    (
        "cohere_encoder_v3.mlmodelc/model.mil",
        "f3e39a468d1056b3aaab655dc1d4a56fc51052c50f5ca75c647e4e72e7b1461a",
    ),
    (
        "cohere_encoder_v3.mlmodelc/weights/weight.bin",
        "6c7432dab450c7ada136c3b7efaceaac68cbddfba32c0cf664b07e79c8229475",
    ),
    (
        "vocab.json",
        "43439bf10b6818ed8df748a119abd0c8bd8d4d783baf5fa470d3a16903311076",
    ),
];

pub(super) async fn transcribe(
    binary: &Path,
    wav: &Path,
    language: &str,
) -> Result<FluidTranscribeOutput> {
    let folder = dirs::cache_dir()
        .ok_or_else(|| AnalysisError::MissingDependency("no cache folder".into()))?
        .join("nab/models")
        .join(MODEL);
    run(binary, wav, language, SOURCE, FILES, &folder).await
}

async fn run(
    binary: &Path,
    wav: &Path,
    language: &str,
    source: &str,
    files: &[(&str, &str)],
    folder: &Path,
) -> Result<FluidTranscribeOutput> {
    // Ask the program first: an old one must not cost a download. It does not know
    // `--model` and goes on without it; a newer one names the models it knows.
    let answer = Command::new(binary)
        .args(["cohere-transcribe", "-", "--model", "?"])
        .output()
        .await?;
    let said = [answer.stdout, answer.stderr].concat();
    if !String::from_utf8_lossy(&said).contains("2.0-nano") {
        return Err(AnalysisError::MissingDependency(format!(
            "The installed FluidAudio is too old to transcribe the language `{language}`: \
             update it with `nab models update fluidaudio`."
        )));
    }
    // macOS may clear files out of a cache folder.
    if !files.iter().all(|(name, _)| folder.join(name).is_file()) {
        if folder.is_dir() {
            std::fs::remove_dir_all(folder)?;
        }
        download(source, files, folder).await?;
    }

    // Quiet speech came back empty without this; `dynaudnorm` leaves short files as they are.
    let sound = super::convert_to_wav(wav, &["-af", "loudnorm"]).await?;
    let started = Instant::now();
    let output = Command::new(binary)
        .arg("cohere-transcribe")
        .arg(sound.path())
        .args(["--model", "2.0-nano", "--model-dir"])
        .arg(folder)
        .args(["--language", language, "--timestamps"])
        .output()
        .await?;
    if !output.status.success() {
        return Err(AnalysisError::Whisper(format!(
            "fluidaudiocli cohere-transcribe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let (text, word_timings) = parse(&String::from_utf8_lossy(&output.stdout))?;
    if text.is_empty() {
        return Err(AnalysisError::Whisper("no speech found".into()));
    }
    Ok(FluidTranscribeOutput {
        text,
        confidence: CONFIDENCE,
        processing_time_seconds: started.elapsed().as_secs_f64(),
        model_version: MODEL.into(),
        word_timings,
    })
}

/// The text, then one line per word: `[    2.16 -     2.56] word`.
fn parse(output: &str) -> Result<(String, Vec<FluidWordTiming>)> {
    let output = output.trim();
    let (text, words) = match output.find("\n[") {
        Some(at) => output.split_at(at),
        None => (output, ""),
    };
    let words = words
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            word(line).ok_or_else(|| {
                AnalysisError::Whisper(format!(
                    "fluidaudiocli wrote a word nab cannot read: {line}"
                ))
            })
        })
        .collect::<Result<_>>()?;
    Ok((text.trim().to_owned(), words))
}

fn word(line: &str) -> Option<FluidWordTiming> {
    let (times, word) = line.strip_prefix('[')?.split_once("] ")?;
    let (start, end) = times.split_once(" - ")?;
    Some(FluidWordTiming {
        word: word.to_owned(),
        start_time: start.trim().parse().ok()?,
        end_time: end.trim().parse().ok()?,
        confidence: CONFIDENCE,
    })
}

/// Download `files` into `folder`: all of them, each as its SHA-256 says, or nothing.
async fn download(source: &str, files: &[(&str, &str)], folder: &Path) -> Result<()> {
    let failed = |why: String| {
        AnalysisError::MissingDependency(format!("The model {MODEL} was not downloaded: {why}"))
    };
    let parent = folder.parent().unwrap_or(folder);
    std::fs::create_dir_all(parent)?;
    // Beside the final folder, so that the rename stays on one disk.
    let unfinished = tempfile::tempdir_in(parent)?;
    let client = crate::tls::reqwest_builder(crate::tls::Alpn::Http1And2)
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|error| failed(error.to_string()))?;

    tracing::info!("downloading the speech model {MODEL} (510 MB, only once)");
    for (name, sha256) in files {
        let path = unfinished.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap_or(parent))?;
        let mut file = tokio::fs::File::create(&path).await?;
        let mut response = client
            .get(format!("{source}/{name}"))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| failed(error.to_string()))?;
        let mut hash = Sha256::new();
        while let Some(bytes) = response
            .chunk()
            .await
            .map_err(|error| failed(error.to_string()))?
        {
            hash.update(&bytes);
            file.write_all(&bytes).await?;
        }
        file.flush().await?;
        if hex::encode(hash.finalize()) != *sha256 {
            return Err(failed(format!("{name} arrived damaged; try again")));
        }
    }

    let finished: PathBuf = unfinished.keep();
    if let Err(error) = std::fs::rename(&finished, folder) {
        std::fs::remove_dir_all(&finished).ok();
        // Another nab may have been first.
        if !folder.is_dir() {
            return Err(error.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Serves `one` as `a.bin` and `two` as `part/b.bin`; counts the requests.
    fn serve() -> (String, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let count = Arc::new(AtomicUsize::new(0));
        let served = Arc::clone(&count);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("connection");
                let mut request = [0; 2048];
                let read = stream.read(&mut request).expect("request");
                served.fetch_add(1, Ordering::SeqCst);
                let body = if request[..read].starts_with(b"GET /part/b.bin ") {
                    "two"
                } else {
                    "one"
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n{body}"
                )
                .expect("answer");
            }
        });
        (format!("http://{address}"), count)
    }

    const ONE: &str = "7692c3ad3540bb803c020b3aee66cd8887123234ea0c6e7143c0add73ff431ed";
    const TWO: &str = "3fc4ccfe745870e2c0d99f71f30ff0656c8dedd41cc1d7d3d376b0dbe685e2f3";

    #[tokio::test]
    async fn a_download_is_whole_or_not_there() {
        let (source, _) = serve();
        let cache = tempfile::tempdir().expect("folder");
        let folder = cache.path().join("models").join(MODEL);

        let damaged = [("a.bin", ONE), ("part/b.bin", ONE)];
        let error = download(&source, &damaged, &folder)
            .await
            .expect_err("wrong checksum");
        assert!(error.to_string().contains("part/b.bin arrived damaged"));
        let left = std::fs::read_dir(cache.path().join("models"))
            .expect("models")
            .count();
        assert_eq!(left, 0, "nothing stays behind");

        let files = [("a.bin", ONE), ("part/b.bin", TWO)];
        download(&source, &files, &folder).await.expect("download");
        assert_eq!(
            std::fs::read(folder.join("part/b.bin")).expect("file"),
            b"two"
        );
    }

    /// A stand-in for `fluidaudiocli` that knows the model, or does not.
    #[cfg(unix)]
    fn program(home: &Path, models: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let program = home.join("fluidaudiocli");
        let script = format!("#!/bin/sh\necho \"{models}\" >&2\nexit 1\n");
        std::fs::write(&program, script).expect("program");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("mode");
        program
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_old_program_is_named_before_any_download() {
        let (source, requests) = serve();
        let home = tempfile::tempdir().expect("folder");
        let old = program(home.path(), "Ignoring unknown option: --model");
        let folder = home.path().join(MODEL);
        let files = [("a.bin", ONE)];
        let error = run(&old, Path::new("talk.wav"), "ja", &source, &files, &folder)
            .await
            .expect_err("too old");
        assert!(
            error.to_string().contains("`nab models update fluidaudio`"),
            "{error}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_model_is_downloaded_once() {
        let (source, requests) = serve();
        let home = tempfile::tempdir().expect("folder");
        let new = program(home.path(), "expected 03-2026, 2.0-nano, 2.0");
        let folder = home.path().join(MODEL);
        let files = [("a.bin", ONE)];
        for _ in 0..2 {
            // There is no sound file, so each run ends after the model is there.
            let missing = home.path().join("missing.wav");
            run(&new, &missing, "ja", &source, &files, &folder)
                .await
                .expect_err("no sound");
        }
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // A folder that lost a file is downloaded again.
        std::fs::remove_file(folder.join("a.bin")).expect("remove");
        run(
            &new,
            &home.path().join("missing.wav"),
            "ja",
            &source,
            &files,
            &folder,
        )
        .await
        .expect_err("no sound");
        assert!(folder.join("a.bin").is_file());
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn text_and_words_are_read() {
        let (text, words) = parse(
            "季度报告。 收入增长\n[    0.08 -     0.40] 季度\n[    0.40 -     1.20] 报告。\n",
        )
        .expect("parse");
        assert_eq!(text, "季度报告。 收入增长");
        assert_eq!(words.len(), 2);
        assert_eq!(words[1].word, "报告。");
        assert!((words[1].end_time - 1.2).abs() < 1e-9);

        let (text, words) = parse("\n").expect("silence");
        assert_eq!((text.as_str(), words.len()), ("", 0));

        assert!(parse("안녕\n[ 0.08 - ] 안녕").is_err());
    }
}
