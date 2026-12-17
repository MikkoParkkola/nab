//! MIK-11445: the page diff's memory must not grow with old x new paragraphs.
//!
//! Its own test binary, with a counting global allocator, and one test only:
//! the count is the whole process's, so a second test running beside it
//! would be measured too.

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
