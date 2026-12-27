// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11452: the annotate pipeline's work files. Unix only: stand-in `ffmpeg` and
//! `whisper` scripts let every stage run without the real tools.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nab::annotate::{AnnotationPipeline, PipelineConfig};

mod common;

/// A small executable script in `dir`, written by a short-lived `sh` so this
/// process holds no write descriptor to it (MIK-11465).
fn script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    common::write_executable(&path, &format!("#!/bin/sh\n{body}\n"));
    path.to_string_lossy().into_owned()
}

/// ffmpeg stand-in: the audio step (-vn) writes a partial wav; the final step
/// writes the output file (last argument, or stdout for `pipe:1`) when
/// `composite_ok`, else fails. Each stage leaves a marker file in `tools`, so a
/// test can prove the stage it means to exercise was reached.
fn fake_ffmpeg(tools: &Path, composite_ok: bool) -> String {
    let composite = if composite_ok {
        "case \"$last\" in pipe:*|-) printf video;; *) printf video > \"$last\";; esac; exit 0"
    } else {
        "exit 1"
    };
    let marks = tools.display();
    script(
        tools,
        "ffmpeg",
        &format!(
            "for a; do last=\"$a\"; done\ncase \"$*\" in *-vn*) touch '{marks}/audio.ran'; printf partial > \"$last\"; exit 0;; esac\ntouch '{marks}/composite.ran'\n{composite}"
        ),
    )
}

/// Shell prologue of the whisper stand-ins: the input audio is the first argument;
/// the output directory is the last `--output_dir PATH`, `--output_dir=PATH` or
/// `-o PATH`, as whisper itself takes it.
const WHISPER_PARSE: &str = r#"audio="$1"; out=""; prev=""
for a; do
  case "$prev" in --output_dir|-o) out="$a";; esac
  case "$a" in --output_dir=*) out="${a#--output_dir=}";; esac
  prev="$a"
done
stem=$(basename "$audio" .wav)
"#;

/// whisper stand-in: writes `<stem>.json` into the directory it was given.
/// `fail` leaves a partial json behind and exits 1; `log` (a file) gets the
/// directory and its mode string; `nap` sleeps first.
fn fake_whisper(tools: &Path, fail: bool, log: Option<&Path>, nap: u32) -> String {
    let record = log.map_or(String::new(), |l| {
        format!(
            "ls -ld \"$out\" | cut -c1-10 >> '{}'\necho \"$out\" >> '{}'\n",
            l.display(),
            l.display()
        )
    });
    let write = if fail {
        "printf '{\"text\":' > \"$out/$stem.json\"; exit 1"
    } else {
        "printf '{\"text\":\"hi\",\"segments\":[{\"id\":0,\"start\":0.0,\"end\":1.0,\"text\":\"hi\"}],\"language\":\"en\"}' > \"$out/$stem.json\"; exit 0"
    };
    let marks = tools.display();
    script(
        tools,
        "whisper",
        &format!("{WHISPER_PARSE}touch '{marks}/whisper.ran'\n{record}sleep {nap}\n{write}"),
    )
}

/// whisper stand-in that sleeps and THEN creates its output directory (as real
/// whisper does at startup) before writing: it would recreate a removed directory.
fn fake_whisper_mkdir(tools: &Path, nap: u32) -> String {
    script(
        tools,
        "whisper",
        &format!(
            "{WHISPER_PARSE}sleep {nap}\nmkdir -p \"$out\"\nprintf '{{\"text\":\"hi\",\"segments\":[],\"language\":\"en\"}}' > \"$out/$stem.json\""
        ),
    )
}

fn config(parent: &Path, ffmpeg: String, whisper: String) -> PipelineConfig {
    let mut cfg = PipelineConfig {
        temp_dir: parent.to_path_buf(),
        ..PipelineConfig::default()
    };
    cfg.compositor.ffmpeg_path = ffmpeg;
    cfg.transcription.whisper_path = whisper;
    cfg
}

fn entries(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

struct Setup {
    _root: tempfile::TempDir,
    tools: PathBuf,
    parent: PathBuf,
    out: PathBuf,
}

fn setup() -> Setup {
    let root = tempfile::tempdir().unwrap();
    let tools = root.path().join("tools");
    let parent = root.path().join("parent");
    let out = root.path().join("out");
    for d in [&tools, &parent, &out] {
        fs::create_dir(d).unwrap();
    }
    Setup {
        _root: root,
        tools,
        parent,
        out,
    }
}

// PTP.2: a failure after audio extraction leaves nothing in the parent.
#[tokio::test]
async fn transcription_failure_leaves_nothing_behind() {
    let s = setup();
    let cfg = config(
        &s.parent,
        fake_ffmpeg(&s.tools, true),
        fake_whisper(&s.tools, true, None, 0),
    );
    let pipeline = AnnotationPipeline::new(cfg).unwrap();
    let res = pipeline
        .process_file("in.mp4", s.out.join("o.mp4").to_str().unwrap())
        .await;
    assert!(res.is_err());
    assert!(
        s.tools.join("audio.ran").exists() && s.tools.join("whisper.ran").exists(),
        "the stages this test means to exercise were not reached"
    );
    assert_eq!(
        entries(&s.parent),
        Vec::<String>::new(),
        "work files left after a failed transcription"
    );
}

// PTP.2: a failure after the pipeline's own ASS file exists leaves nothing either.
#[tokio::test]
async fn compositing_failure_leaves_nothing_behind() {
    let s = setup();
    let cfg = config(
        &s.parent,
        fake_ffmpeg(&s.tools, false),
        fake_whisper(&s.tools, false, None, 0),
    );
    let pipeline = AnnotationPipeline::new(cfg).unwrap();
    let res = pipeline
        .process_file("in.mp4", s.out.join("o.mp4").to_str().unwrap())
        .await;
    assert!(res.is_err());
    assert!(
        s.tools.join("composite.ran").exists(),
        "the compositing stage was not reached"
    );
    assert_eq!(
        entries(&s.parent),
        Vec::<String>::new(),
        "work files left after a failed composite"
    );
}

// A successful run leaves the parent empty and the deliverable in place.
#[tokio::test]
async fn success_removes_scratch_and_keeps_the_output() {
    let s = setup();
    let cfg = config(
        &s.parent,
        fake_ffmpeg(&s.tools, true),
        fake_whisper(&s.tools, false, None, 0),
    );
    let pipeline = AnnotationPipeline::new(cfg).unwrap();
    let out = s.out.join("o.mp4");
    pipeline
        .process_file("in.mp4", out.to_str().unwrap())
        .await
        .unwrap();
    assert!(out.exists());
    assert_eq!(entries(&s.parent), Vec::<String>::new());
}

// The subtitles file the caller asked for is a deliverable, not scratch.
#[tokio::test]
async fn subtitles_only_keeps_the_requested_file() {
    let s = setup();
    let cfg = config(
        &s.parent,
        fake_ffmpeg(&s.tools, true),
        fake_whisper(&s.tools, false, None, 0),
    );
    let pipeline = AnnotationPipeline::new(cfg).unwrap();
    let ass = s.out.join("subs.ass");
    pipeline
        .generate_subtitles_only("in.mp4", &ass)
        .await
        .unwrap();
    assert!(ass.exists(), "the requested subtitles file was removed");
    assert_eq!(entries(&s.parent), Vec::<String>::new());
}

// PTP.1: each operation works in its own private directory under the parent.
#[tokio::test]
async fn each_operation_gets_its_own_private_directory() {
    let s = setup();
    let log = s.tools.join("whisper.log");
    let cfg = config(
        &s.parent,
        fake_ffmpeg(&s.tools, true),
        fake_whisper(&s.tools, false, Some(&log), 0),
    );
    let pipeline = AnnotationPipeline::new(cfg).unwrap();
    for i in 0..2 {
        pipeline
            .process_file("in.mp4", s.out.join(format!("o{i}.mp4")).to_str().unwrap())
            .await
            .unwrap();
    }
    let lines: Vec<String> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines.len(), 4, "log: {lines:?}");
    let (mode1, dir1, mode2, dir2) = (&lines[0], &lines[1], &lines[2], &lines[3]);
    assert_ne!(dir1, dir2, "two operations shared a work directory");
    for (mode, dir) in [(mode1, dir1), (mode2, dir2)] {
        assert_eq!(mode, "drwx------", "work directory {dir} is not private");
        assert!(
            Path::new(dir).starts_with(&s.parent) && Path::new(dir) != s.parent,
            "{dir} is not under the parent"
        );
    }
}

// The default parent is the system temp directory, with no fixed nab name.
#[test]
fn default_parent_is_the_system_temp_directory() {
    assert_eq!(PipelineConfig::default().temp_dir, std::env::temp_dir());
}

// PTP.3: a caller's existing parent is used as given: contents, mode and existence survive.
#[tokio::test]
async fn a_callers_existing_parent_is_left_as_it_was() {
    let s = setup();
    fs::write(s.parent.join("keep.txt"), "mine").unwrap();
    fs::set_permissions(&s.parent, fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = config(
        &s.parent,
        fake_ffmpeg(&s.tools, true),
        fake_whisper(&s.tools, false, None, 0),
    );
    let pipeline = AnnotationPipeline::new(cfg).unwrap();
    pipeline
        .process_file("in.mp4", s.out.join("o.mp4").to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(entries(&s.parent), vec!["keep.txt".to_string()]);
    assert_eq!(
        fs::metadata(&s.parent).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

// A missing parent is still created, and kept.
#[tokio::test]
async fn a_missing_parent_is_created_and_kept() {
    let s = setup();
    let parent = s.parent.join("deeper").join("scratch");
    let cfg = config(
        &parent,
        fake_ffmpeg(&s.tools, true),
        fake_whisper(&s.tools, false, None, 0),
    );
    let pipeline = AnnotationPipeline::new(cfg).unwrap();
    pipeline
        .process_file("in.mp4", s.out.join("o.mp4").to_str().unwrap())
        .await
        .unwrap();
    assert!(parent.is_dir());
    assert_eq!(entries(&parent), Vec::<String>::new());
}

// A caller who points whisper's output at the parent through extra_args still works,
// in each spelling whisper takes; the JSON is read there and removed after reading.
#[tokio::test]
async fn whisper_output_dir_from_extra_args_is_honoured() {
    let spellings: [fn(&str) -> Vec<String>; 3] = [
        |p| vec!["--output_dir".into(), p.into()],
        |p| vec![format!("--output_dir={p}")],
        |p| vec!["-o".into(), p.into()],
    ];
    for (i, spelling) in spellings.iter().enumerate() {
        let s = setup();
        let mut cfg = config(
            &s.parent,
            fake_ffmpeg(&s.tools, true),
            fake_whisper(&s.tools, false, None, 0),
        );
        cfg.transcription.extra_args = spelling(&s.parent.to_string_lossy());
        let pipeline = AnnotationPipeline::new(cfg).unwrap();
        pipeline
            .process_file("in.mp4", s.out.join("o.mp4").to_str().unwrap())
            .await
            .unwrap_or_else(|e| panic!("spelling {i}: {e}"));
        assert_eq!(
            entries(&s.parent),
            Vec::<String>::new(),
            "spelling {i} left files behind"
        );
    }
}

// The streaming entry point cleans up too.
#[tokio::test]
async fn streaming_leaves_nothing_behind() {
    let s = setup();
    let cfg = config(
        &s.parent,
        fake_ffmpeg(&s.tools, true),
        fake_whisper(&s.tools, false, None, 0),
    );
    let pipeline = AnnotationPipeline::new(cfg).unwrap();
    let mut sink: Vec<u8> = Vec::new();
    pipeline
        .process_to_stream("in.mp4", &mut sink)
        .await
        .unwrap();
    assert!(!sink.is_empty(), "nothing reached the stream");
    assert_eq!(entries(&s.parent), Vec::<String>::new());
}

// A cancelled run must not let a still-running whisper recreate its output directory
// (real whisper creates it at startup) in the shared parent with default permissions.
#[tokio::test]
async fn a_cancelled_whisper_cannot_recreate_the_scratch_directory() {
    let s = setup();
    let cfg = config(
        &s.parent,
        fake_ffmpeg(&s.tools, true),
        fake_whisper_mkdir(&s.tools, 1),
    );
    let pipeline = AnnotationPipeline::new(cfg).unwrap();
    let out = s.out.join("o.mp4");
    let res = tokio::time::timeout(
        Duration::from_millis(300),
        pipeline.process_file("in.mp4", out.to_str().unwrap()),
    )
    .await;
    assert!(res.is_err(), "the run should have been cancelled");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        entries(&s.parent),
        Vec::<String>::new(),
        "a cancelled whisper recreated its output directory"
    );
}

// Overlapping operations from cloned configs do not disturb each other, and a
// cancelled one leaves nothing behind.
#[tokio::test]
async fn cloned_configs_overlap_safely_and_cancellation_cleans_up() {
    let s = setup();
    let cfg = config(
        &s.parent,
        fake_ffmpeg(&s.tools, true),
        fake_whisper(&s.tools, false, None, 1),
    );
    let a = AnnotationPipeline::new(cfg.clone()).unwrap();
    let b = AnnotationPipeline::new(cfg).unwrap();
    let (oa, ob) = (s.out.join("a.mp4"), s.out.join("b.mp4"));
    let cancelled = tokio::time::timeout(
        Duration::from_millis(300),
        a.process_file("in.mp4", oa.to_str().unwrap()),
    );
    let (ra, rb) = tokio::join!(cancelled, b.process_file("in.mp4", ob.to_str().unwrap()));
    assert!(ra.is_err(), "the first run should have been cancelled");
    rb.unwrap();
    assert!(ob.exists());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        entries(&s.parent),
        Vec::<String>::new(),
        "a cancelled run left files behind"
    );
}
