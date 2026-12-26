// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11457: the local diarization and vision programs get the media path and the
//! numbers as arguments after the program text, never inside it. A file name with a
//! quote, a backslash and a newline must arrive unchanged and must not alter the program.
//!
//! ONE test function only. It changes the process-wide environment (`PATH`,
//! `PYTHONPATH`, `NAB_REC`); a second test in this binary must not be added without
//! first isolating the environment (for example by running each phase in a child
//! process whose environment is set through `Command::env`).
//! Phase A (always): a stand-in `python3` records its argument vector.
//! Phase B (real python3 and small stub modules): the unchanged programs run end to end.
//! Phase B fails when `NAB_REQUIRE_PYTHON=1` and python3 is unusable; otherwise it skips.
#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use nab::analyze::{Diarizer, ExtractedFrame, VisionAnalyzer, VisionBackend};

const AWKWARD: &str = "a\"b\\c\nd.wav";
const DASHED: &str = "-x.wav";
const NOT_UTF8: &[u8] = b"a\xffb.wav";

fn frame(path: &str, timestamp: f64) -> ExtractedFrame {
    ExtractedFrame {
        path: PathBuf::from(path),
        timestamp,
        frame_number: 1,
        scene_score: 0.5,
    }
}

/// Phase A stand-in: one record file per call, the whole argument vector
/// NUL-delimited. The record directory comes from the `NAB_REC` variable.
fn install_recording_python(dir: &Path) {
    let script = dir.join("python3");
    let body = r#"#!/bin/sh
n=$(ls "$NAB_REC" | wc -l | tr -d ' ')
printf '%s\0' "$@" > "$NAB_REC/call.$n"
case "$2" in
*pyannote*) echo '[{"speaker":"A","start":0.0,"end":1.0}]' ;;
*deepface*) echo '{"timestamp":1.25,"action":"talking"}' ;;
*) exit 3 ;;
esac
"#;
    fs::write(&script, body).expect("write python3");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// The recorded argument vector of call `n`, as raw bytes.
fn read_call(rec: &Path, n: usize) -> Vec<Vec<u8>> {
    let bytes = fs::read(rec.join(format!("call.{n}"))).expect("call record");
    let mut parts: Vec<Vec<u8>> = bytes.split(|b| *b == 0).map(<[u8]>::to_vec).collect();
    parts.pop(); // the empty piece after the last NUL
    parts
}

async fn phase_a(failures: &mut Vec<String>) {
    let tools = tempfile::tempdir().expect("tools");
    let rec_root = tempfile::tempdir().expect("rec");
    let rec = rec_root.path().join("calls");
    fs::create_dir_all(&rec).expect("record dir");
    install_recording_python(tools.path());
    let old = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![tools.path().to_path_buf()];
    paths.extend(std::env::split_paths(&old));
    // SAFETY: the only test of this binary; no other thread reads the environment.
    unsafe {
        std::env::set_var("PATH", std::env::join_paths(paths).expect("join"));
        std::env::set_var("NAB_REC", &rec);
    }

    let diarizer = Diarizer::new().expect("diarizer");
    let analyzer = VisionAnalyzer::new(VisionBackend::Local).expect("analyzer");
    diarizer.diarize(Path::new(AWKWARD)).await.expect("diarize");
    diarizer
        .diarize_with_speakers(Path::new(DASHED), 2)
        .await
        .expect("diarize_with_speakers");
    analyzer
        .analyze_frame(&frame(AWKWARD, 1.25))
        .await
        .expect("analyze_frame");
    analyzer
        .analyze_frame(&frame(DASHED, 7.5))
        .await
        .expect("analyze_frame");
    diarizer.diarize(Path::new(DASHED)).await.expect("diarize");
    diarizer
        .diarize(Path::new(OsStr::from_bytes(NOT_UTF8)))
        .await
        .expect("diarize");

    let calls: Vec<Vec<Vec<u8>>> = (0..6).map(|n| read_call(&rec, n)).collect();
    let want: [(&str, Vec<&[u8]>); 6] = [
        ("diarize", vec![b"-c", b"PROGRAM", AWKWARD.as_bytes()]),
        (
            "diarize_with_speakers",
            vec![b"-c", b"PROGRAM", DASHED.as_bytes(), b"2"],
        ),
        (
            "vision",
            vec![b"-c", b"PROGRAM", AWKWARD.as_bytes(), b"1.25"],
        ),
        ("vision", vec![b"-c", b"PROGRAM", DASHED.as_bytes(), b"7.5"]),
        ("diarize", vec![b"-c", b"PROGRAM", DASHED.as_bytes()]),
        ("diarize, path not UTF-8", vec![b"-c", b"PROGRAM", NOT_UTF8]),
    ];
    for (n, (name, want)) in want.iter().enumerate() {
        let got: Vec<&[u8]> = calls[n]
            .iter()
            .enumerate()
            .map(|(i, s)| {
                if i == 1 {
                    &b"PROGRAM"[..]
                } else {
                    s.as_slice()
                }
            })
            .collect();
        if got != *want {
            failures.push(format!(
                "A: call {n} ({name}) argv {:?}, want {:?}",
                got.iter()
                    .map(|a| String::from_utf8_lossy(a))
                    .collect::<Vec<_>>(),
                want.iter()
                    .map(|a| String::from_utf8_lossy(a))
                    .collect::<Vec<_>>()
            ));
        }
        let program = calls[n]
            .get(1)
            .map(|p| String::from_utf8_lossy(p).into_owned());
        for value in [AWKWARD, DASHED, "1.25", "7.5"] {
            if program.as_deref().is_some_and(|p| p.contains(value)) {
                failures.push(format!("A: call {n} program text holds {value:?}"));
            }
        }
    }
    if calls[0].get(1) != calls[4].get(1) || calls[0].get(1) != calls[5].get(1) {
        failures.push("A: the diarize program text differs between calls".into());
    }
    if calls[2].get(1) != calls[3].get(1) {
        failures.push("A: the vision program text differs between two calls".into());
    }
}

const PYANNOTE_STUB: &str = r"
class _Turn:
    def __init__(self, start, end):
        self.start = start
        self.end = end


class _Result:
    def __init__(self, path, n):
        self.path = path
        self.n = n

    def itertracks(self, yield_label=False):
        start = 0.0 if self.n is None else float(self.n)
        yield (_Turn(start, 3.0), None, self.path)


class Pipeline:
    @staticmethod
    def from_pretrained(name, use_auth_token=None):
        def run(path, num_speakers=None):
            if num_speakers is not None:
                assert isinstance(num_speakers, int)
            return _Result(path, num_speakers)

        return run
";

const CV2_STUB: &str = r"
class _Img:
    shape = (100, 200, 3)


def imread(path):
    return _Img()
";

const DEEPFACE_STUB: &str = r"
class DeepFace:
    @staticmethod
    def analyze(path, actions=None, enforce_detection=True, silent=False):
        if path.startswith('raise-'):
            raise ValueError('no face')
        return [{
            'region': {'x': 10, 'y': 20, 'w': 30, 'h': 40},
            'emotion': {path: 90.0, 'sad': 10.0},
        }]
";

fn write_stub(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, text).expect("write stub");
}

async fn phase_b(failures: &mut Vec<String>) {
    let usable = std::process::Command::new("python3")
        .args(["-c", "pass"])
        .status()
        .is_ok_and(|s| s.success());
    if !usable {
        assert!(
            std::env::var_os("NAB_REQUIRE_PYTHON").is_none(),
            "NAB_REQUIRE_PYTHON is set but python3 is not usable"
        );
        println!("phase B skipped: no usable python3 (set NAB_REQUIRE_PYTHON=1 to require it)");
        return;
    }
    let stubs = tempfile::tempdir().expect("stubs");
    write_stub(stubs.path(), "pyannote/__init__.py", "");
    write_stub(stubs.path(), "pyannote/audio/__init__.py", PYANNOTE_STUB);
    write_stub(stubs.path(), "cv2.py", CV2_STUB);
    write_stub(stubs.path(), "deepface/__init__.py", DEEPFACE_STUB);
    // The stubs must at least parse and import, or a failure below would say nothing.
    let imports = std::process::Command::new("python3")
        .args([
            "-c",
            "import pyannote.audio, cv2, deepface; print('stubs ok')",
        ])
        .env("PYTHONPATH", stubs.path())
        .output()
        .expect("run python3");
    assert!(
        imports.status.success(),
        "the Phase B stub modules do not import: {}",
        String::from_utf8_lossy(&imports.stderr)
    );
    // SAFETY: the only test of this binary; set before the programs run.
    unsafe { std::env::set_var("PYTHONPATH", stubs.path()) };

    let diarizer = Diarizer::new().expect("diarizer");
    let analyzer = VisionAnalyzer::new(VisionBackend::Local).expect("analyzer");
    for name in [AWKWARD, DASHED] {
        match diarizer.diarize(Path::new(name)).await {
            Ok(s) if s.len() == 1 && s[0].speaker == name => {}
            other => failures.push(format!("B: diarize {name:?} gave {other:?}")),
        }
        match diarizer.diarize_with_speakers(Path::new(name), 2).await {
            Ok(s) if s.len() == 1 && s[0].speaker == name && (s[0].start - 2.0).abs() < 1e-9 => {}
            other => failures.push(format!("B: diarize_with_speakers {name:?} gave {other:?}")),
        }
        match analyzer.analyze_frame(&frame(name, 1.25)).await {
            Ok(a)
                if a.emotion.as_ref().is_some_and(|e| e.primary == name)
                    && (a.timestamp - 1.25).abs() < 1e-9 => {}
            other => failures.push(format!("B: vision {name:?} gave {other:?}")),
        }
    }
    match analyzer.analyze_frame(&frame("raise-me.jpg", 1.25)).await {
        Ok(a) if a.action == "unknown" && (a.timestamp - 1.25).abs() < 1e-9 => {}
        other => failures.push(format!("B: vision exception path gave {other:?}")),
    }
}

#[tokio::test]
async fn paths_and_numbers_travel_as_arguments_not_program_text() {
    let mut failures = Vec::new();
    phase_b(&mut failures).await;
    // SAFETY: as above; phase A must not see the stub modules.
    unsafe { std::env::remove_var("PYTHONPATH") };
    phase_a(&mut failures).await;
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
