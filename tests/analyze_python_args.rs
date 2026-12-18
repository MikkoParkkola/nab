//! MIK-11457: the local diarization and vision programs get the media path and the
//! numbers as arguments after the program text, never inside it. A file name with a
//! quote, a backslash and a newline must arrive unchanged and must not alter the program.
//!
//! One test function only: it changes the process-wide environment (PATH, PYTHONPATH).
//! Phase A (always): a stand-in `python3` records its argument vector.
//! Phase B (real python3 and small stub modules): the unchanged programs run end to end.
//! Phase B fails when `NAB_REQUIRE_PYTHON=1` and python3 is unusable; otherwise it skips.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use nab::analyze::{Diarizer, ExtractedFrame, VisionAnalyzer, VisionBackend};

const AWKWARD: &str = "a\"b\\c\nd.wav";
const DASHED: &str = "-x.wav";

fn frame(path: &str, timestamp: f64) -> ExtractedFrame {
    ExtractedFrame {
        path: PathBuf::from(path),
        timestamp,
        frame_number: 1,
        scene_score: 0.5,
    }
}

/// Phase A stand-in: one record file per call, the whole argument vector NUL-delimited.
fn install_recording_python(dir: &Path, rec: &Path) {
    fs::create_dir_all(rec).expect("record dir");
    let script = dir.join("python3");
    let body = format!(
        "#!/bin/sh\n\
         n=$(ls '{rec}' | wc -l | tr -d ' ')\n\
         printf '%s\\0' \"$@\" > '{rec}'/call.$n\n\
         case \"$2\" in\n\
         *pyannote*) echo '[{{\"speaker\":\"A\",\"start\":0.0,\"end\":1.0}}]' ;;\n\
         *deepface*) echo '{{\"timestamp\":1.25,\"action\":\"talking\"}}' ;;\n\
         *) exit 3 ;;\n\
         esac\n",
        rec = rec.display()
    );
    fs::write(&script, body).expect("write python3");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn read_call(rec: &Path, n: usize) -> Vec<String> {
    let bytes = fs::read(rec.join(format!("call.{n}"))).expect("call record");
    let mut parts: Vec<String> = bytes
        .split(|b| *b == 0)
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    parts.pop(); // the empty piece after the last NUL
    parts
}

async fn phase_a(failures: &mut Vec<String>) {
    let tools = tempfile::tempdir().expect("tools");
    let rec = tempfile::tempdir().expect("rec");
    let rec = rec.path().join("calls");
    install_recording_python(tools.path(), &rec);
    let old = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![tools.path().to_path_buf()];
    paths.extend(std::env::split_paths(&old));
    // SAFETY: the only test of this binary; no other thread reads the environment.
    unsafe { std::env::set_var("PATH", std::env::join_paths(paths).expect("join")) };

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

    let calls: Vec<Vec<String>> = (0..5).map(|n| read_call(&rec, n)).collect();
    let want: [(&str, Vec<&str>); 5] = [
        ("diarize", vec!["-c", "PROGRAM", AWKWARD]),
        ("diarize_with_speakers", vec!["-c", "PROGRAM", DASHED, "2"]),
        ("vision", vec!["-c", "PROGRAM", AWKWARD, "1.25"]),
        ("vision", vec!["-c", "PROGRAM", DASHED, "7.5"]),
        ("diarize", vec!["-c", "PROGRAM", DASHED]),
    ];
    for (n, (name, want)) in want.iter().enumerate() {
        let got: Vec<&str> = calls[n]
            .iter()
            .enumerate()
            .map(|(i, s)| if i == 1 { "PROGRAM" } else { s.as_str() })
            .collect();
        if got != *want {
            failures.push(format!("A: call {n} ({name}) argv {got:?}, want {want:?}"));
        }
        for value in [AWKWARD, DASHED, "1.25", "7.5"] {
            if calls[n].get(1).is_some_and(|p| p.contains(value)) {
                failures.push(format!("A: call {n} program text holds {value:?}"));
            }
        }
    }
    if calls[0].get(1) != calls[4].get(1) {
        failures.push("A: the diarize program text differs between two calls".into());
    }
    if calls[2].get(1) != calls[3].get(1) {
        failures.push("A: the vision program text differs between two calls".into());
    }
}

const PYANNOTE_STUB: &str = "\
class _Turn:\n    def __init__(self, start, end):\n        self.start = start\n        self.end = end\n\n\
class _Result:\n    def __init__(self, path, n):\n        self.path = path\n        self.n = n\n\
    def itertracks(self, yield_label=False):\n\
        start = 0.0 if self.n is None else float(self.n)\n\
        yield (_Turn(start, 3.0), None, self.path)\n\n\
class Pipeline:\n    @staticmethod\n    def from_pretrained(name, use_auth_token=None):\n\
        def run(path, num_speakers=None):\n\
            if num_speakers is not None:\n                assert isinstance(num_speakers, int)\n\
            return _Result(path, num_speakers)\n        return run\n";

const CV2_STUB: &str = "\
class _Img:\n    shape = (100, 200, 3)\n\ndef imread(path):\n    return _Img()\n";

const DEEPFACE_STUB: &str = "\
class DeepFace:\n    @staticmethod\n    def analyze(path, actions=None, enforce_detection=True, silent=False):\n\
        if path.startswith('raise-'):\n            raise ValueError('no face')\n\
        return [{'region': {'x': 10, 'y': 20, 'w': 30, 'h': 40}, 'emotion': {path: 90.0, 'sad': 10.0}}]\n";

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
    // SAFETY: the only test of this binary; set before python3 runs.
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
