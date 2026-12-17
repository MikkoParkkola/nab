//! MIK-11454: the local diarization and vision paths run `python3` and decode what it
//! prints. A stand-in `python3` first on PATH lets them run without pyannote or
//! deepface. These tests describe the behaviour that must stay the same when the
//! remote route is removed. Unix only.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::OnceLock;

use nab::analyze::{Diarizer, ExtractedFrame, VisionAnalyzer, VisionBackend};

/// Put a stand-in `python3` first on PATH, once for this test binary. It answers by
/// the program text it is given (`-c <text>`): the pyannote script gets two speaker
/// segments, the deepface script gets one frame analysis.
fn install_fake_python() {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = tempfile::tempdir().expect("temp dir");
        let script = dir.path().join("python3");
        fs::write(
            &script,
            "#!/bin/sh\n\
             case \"$2\" in\n\
             *pyannote*) echo '[{\"speaker\":\"A\",\"start\":0.0,\"end\":1.5},{\"speaker\":\"B\",\"start\":1.5,\"end\":3.0}]' ;;\n\
             *deepface*) echo '{\"timestamp\":2.5,\"action\":\"talking\"}' ;;\n\
             *) echo 'unexpected program' >&2; exit 3 ;;\n\
             esac\n",
        )
        .expect("write python3");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
        let old = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![dir.path().to_path_buf()];
        paths.extend(std::env::split_paths(&old));
        // SAFETY: set once, before any test in this binary spawns python3; every
        // test calls install_fake_python first and the value never changes after.
        unsafe { std::env::set_var("PATH", std::env::join_paths(paths).expect("join")) };
        dir
    });
}

#[tokio::test]
async fn local_diarization_runs_python_and_decodes_the_segments() {
    install_fake_python();
    let diarizer = Diarizer::new(None).expect("diarizer");
    let segments = diarizer
        .diarize(&PathBuf::from("audio.wav"))
        .await
        .expect("diarize");
    assert_eq!(segments.len(), 2);
    assert_eq!(segments[0].speaker, "A");
    assert_eq!(segments[1].speaker, "B");
    assert!((segments[1].end - 3.0).abs() < f64::EPSILON);
}

#[tokio::test]
async fn local_vision_runs_python_and_decodes_the_analysis() {
    install_fake_python();
    let analyzer = VisionAnalyzer::new(VisionBackend::Local, None).expect("analyzer");
    let frame = ExtractedFrame {
        path: PathBuf::from("frame.jpg"),
        timestamp: 2.5,
        frame_number: 75,
        scene_score: 0.4,
    };
    let analysis = analyzer.analyze_frame(&frame).await.expect("analyze");
    assert_eq!(analysis.action, "talking");
    assert!((analysis.timestamp - 2.5).abs() < f64::EPSILON);
}

#[tokio::test]
async fn local_diarization_with_a_speaker_count_decodes_the_segments() {
    install_fake_python();
    let diarizer = Diarizer::new(None).expect("diarizer");
    let segments = diarizer
        .diarize_with_speakers(&PathBuf::from("audio.wav"), 2)
        .await
        .expect("diarize_with_speakers");
    assert_eq!(segments.len(), 2);
}
