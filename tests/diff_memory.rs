// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! MIK-11445: the page diff's memory must not grow with old x new paragraphs.
//!
//! Its own binary, because the allocator counts for the whole process:
//! tests running side by side would be counted together. The long
//! measurement is `#[ignore]`d and runs alone with `--ignored`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use nab::content::diff::{ContentSnapshot, compute_diff};

/// Bytes live now, and the most live at once since the last reset.
struct Counting {
    live: AtomicUsize,
    peak: AtomicUsize,
}

#[global_allocator]
static COUNTING: Counting = Counting {
    live: AtomicUsize::new(0),
    peak: AtomicUsize::new(0),
};

// SAFETY: every call is passed to the system allocator unchanged; the counters
// only observe the sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let live = self.live.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            self.peak.fetch_max(live, Ordering::SeqCst);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        self.live.fetch_sub(layout.size(), Ordering::SeqCst);
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            let live = self.live.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            self.peak.fetch_max(live, Ordering::SeqCst);
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(ptr, layout, new_size) };
        if !moved.is_null() {
            self.live.fetch_sub(layout.size(), Ordering::SeqCst);
            let live = self.live.fetch_add(new_size, Ordering::SeqCst) + new_size;
            self.peak.fetch_max(live, Ordering::SeqCst);
        }
        moved
    }
}

/// A page of `count` paragraphs that no other page shares.
fn page(label: &str, count: usize) -> String {
    (0..count)
        .map(|i| format!("{label} paragraph number {i}."))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// 10,000 paragraphs a side, none in common: a table of old x new cells is
/// about 400 MB; the aligner must stay under 64 MB above what the two pages
/// already hold.
#[test]
fn a_ten_thousand_paragraph_diff_stays_under_64_megabytes() {
    let old = ContentSnapshot::new(
        "https://example.com/",
        &page("old", 10_000),
        SystemTime::UNIX_EPOCH,
    );
    let new = ContentSnapshot::new(
        "https://example.com/",
        &page("new", 10_000),
        SystemTime::UNIX_EPOCH,
    );

    let baseline = COUNTING.live.load(Ordering::SeqCst);
    COUNTING.peak.store(baseline, Ordering::SeqCst);
    let diff = compute_diff(&old, &new);
    let extra = COUNTING.peak.load(Ordering::SeqCst) - baseline;

    assert_eq!(diff.removed_count + diff.modified_count, 10_000);
    assert!(
        extra < 64 * 1024 * 1024,
        "the diff held {} MB above the two pages",
        extra / (1024 * 1024)
    );
}

/// What a log line printed while `f` ran said, joined.
fn logged(f: impl FnOnce()) -> String {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
        type Writer = Sink;
        fn make_writer(&'a self) -> Sink {
            self.clone()
        }
    }

    let sink = Sink::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(sink.clone())
        .with_ansi(false)
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    let bytes = sink.0.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

/// The new page of a measurement shape: `identical` paragraphs (only the
/// text's whitespace differs, so the quick whole-page check does not answer),
/// `scattered` edits (every hundredth paragraph changed), or `distinct`.
fn new_page(shape: &str, count: usize) -> String {
    match shape {
        "identical" => format!("{} ", page("old", count)),
        "scattered" => (0..count)
            .map(|i| {
                if i % 100 == 0 {
                    format!("edited paragraph number {i}.")
                } else {
                    format!("old paragraph number {i}.")
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => page("new", count),
    }
}

/// Measurement for MIK-11445, not a check: one line per size and shape with
/// the seconds, the peak megabytes above the two pages, and whether the
/// changed middle was left unaligned. It sets the alignment bound and fills
/// the PR's table. Run it alone, in a release build:
/// `cargo test --release --test diff_memory -- --ignored --nocapture`
#[test]
#[ignore = "a measurement, not a check; run it by hand in a release build"]
fn measure_the_diff_at_three_sizes_and_three_shapes() {
    for count in [1_000, 10_000, 20_000, 100_000] {
        for shape in ["identical", "scattered", "distinct"] {
            let old = ContentSnapshot::new(
                "https://example.com/",
                &page("old", count),
                SystemTime::UNIX_EPOCH,
            );
            let new = ContentSnapshot::new(
                "https://example.com/",
                &new_page(shape, count),
                SystemTime::UNIX_EPOCH,
            );

            let baseline = COUNTING.live.load(Ordering::SeqCst);
            COUNTING.peak.store(baseline, Ordering::SeqCst);
            let started = std::time::Instant::now();
            let mut sections = 0;
            let log = logged(|| sections = compute_diff(&old, &new).sections.len());
            let seconds = started.elapsed().as_secs_f64();
            let megabytes = (COUNTING.peak.load(Ordering::SeqCst) - baseline) / (1024 * 1024);
            let coarse = log.contains("too large for an exact comparison");
            println!(
                "{count:>7} paragraphs  {shape:<9}  {seconds:>8.3} s  {megabytes:>5} MB  \
                 sections {sections:>6}  coarse {coarse}"
            );
        }
    }
}
