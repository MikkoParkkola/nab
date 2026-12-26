// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! The pages of a list on disk, so that the same command goes on where a run
//! stopped instead of asking the site for every page again (MIK-11841).
//!
//! One folder per list holds its first pages as `1`, `2`, `3`, without a gap.
//! It is as old as its page 1 and goes after an hour, or when the list was
//! read to its end.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nab::content::list_pages::Page;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::cmd::fetch::FetchConfig;

const LONGEST: Duration = Duration::from_hours(1);
/// The most bytes that are kept of one list.
const ROOM: usize = 100 * 1024 * 1024;

/// The first line of a page's file; the body follows it.
#[derive(Serialize, Deserialize)]
struct Head {
    /// The address that was asked for.
    asked: String,
    /// The address that answered.
    url: String,
    content_type: String,
    link: Option<String>,
}

pub(super) struct Kept {
    /// `None` when nothing is kept.
    folder: Option<PathBuf>,
    /// The number of the page that is asked for next.
    number: usize,
    /// How old the pages on disk are, while they are read.
    age: Option<Duration>,
    /// How many bytes may still be kept.
    room: usize,
}

impl Kept {
    /// What an earlier run left of the list, if it has fewer than `limit` pages.
    pub(super) fn open(cfg: &FetchConfig, limit: usize) -> Self {
        let login = |address: &str| {
            Url::parse(address).map_or(address.contains('@'), |address| {
                !address.username().is_empty() || address.password().is_some()
            })
        };
        let private = !cfg.custom_headers.is_empty()
            || cfg.data.is_some()
            || login(&cfg.url)
            || cfg.proxy.as_deref().is_some_and(login);
        let lists = dirs::cache_dir().filter(|_| !cfg.no_save && !private);
        Self::open_in(
            lists.map(|cache| cache.join("nab/list-pages")),
            // Another method or way out can lead to another answer.
            &format!("{} {}\n{:?}\n{}", cfg.method, cfg.url, cfg.proxy, cfg.tor),
            limit,
        )
    }

    fn open_in(lists: Option<PathBuf>, list: &str, limit: usize) -> Self {
        if let Some(lists) = &lists {
            sweep(lists);
        }
        let name = hex::encode(Sha256::digest(list.as_bytes()));
        let folder = lists.map(|lists| lists.join(name));
        let mut kept = Self {
            age: folder.as_deref().and_then(age),
            folder,
            number: 1,
            room: ROOM,
        };
        // As many pages as asked for: the command is repeated, not continued.
        if kept.file(limit).is_some_and(|last| last.exists()) {
            kept.forget();
        }
        kept
    }

    fn file(&self, number: usize) -> Option<PathBuf> {
        Some(self.folder.as_ref()?.join(number.to_string()))
    }

    /// The next page, if an earlier run left it.
    pub(super) fn take(&mut self, asked: &str) -> Option<Page> {
        let age = self.age?;
        let page = self
            .file(self.number)
            .and_then(|file| load(&file, asked, age));
        match &page {
            Some(page) => self.count(page.body.len()),
            None => self.drop_rest(),
        }
        page
    }

    /// Leaves the page that was just fetched for a later run.
    pub(super) fn put(&mut self, asked: &str, page: &Page) {
        let Some(file) = self.file(self.number) else {
            return;
        };
        if page.body.len() > self.room || store(&file, asked, page).is_err() {
            self.room = 0;
            return;
        }
        self.count(page.body.len());
    }

    fn count(&mut self, size: usize) {
        self.room = self.room.saturating_sub(size);
        self.number += 1;
    }

    /// Reads and keeps nothing from this page on.
    pub(super) fn stop(&mut self) {
        self.drop_rest();
        self.room = 0;
    }

    fn drop_rest(&mut self) {
        let files = (self.number..).map_while(|number| self.file(number));
        for file in files {
            if fs::remove_file(file).is_err() {
                break;
            }
        }
        self.age = None;
    }

    /// Removes the pages of this list and starts anew.
    pub(super) fn forget(&mut self) {
        if let Some(folder) = &self.folder {
            let _ = fs::remove_dir_all(folder);
        }
        self.age = None;
        self.number = 1;
    }
}

/// How long ago page 1 was written; `None` without a page 1.
fn age(folder: &Path) -> Option<Duration> {
    let written = fs::metadata(folder.join("1")).ok()?.modified().ok()?;
    Some(written.elapsed().unwrap_or_default())
}

/// Removes every list that is too old, and folders without a first page.
fn sweep(lists: &Path) {
    for folder in fs::read_dir(lists).into_iter().flatten().flatten() {
        let folder = folder.path();
        let old =
            age(&folder).or_else(|| fs::metadata(&folder).ok()?.modified().ok()?.elapsed().ok());
        if old.is_some_and(|old| old > LONGEST) {
            let _ = fs::remove_dir_all(folder);
        }
    }
}

fn load(file: &Path, asked: &str, age: Duration) -> Option<Page> {
    let bytes = bytes::Bytes::from(fs::read(file).ok()?);
    let end = bytes.iter().position(|byte| *byte == b'\n')?;
    let head: Head = serde_json::from_slice(&bytes[..end]).ok()?;
    if head.asked != asked {
        return None;
    }
    Some(Page {
        url: Url::parse(&head.url).ok()?,
        content_type: head.content_type,
        link: head.link,
        body: bytes.slice(end + 1..),
        crawl_delay: None,
        age: Some(age),
    })
}

/// Writes the file in one step, so a run that is ended leaves no half page.
/// Only the user can read it.
fn store(file: &Path, asked: &str, page: &Page) -> std::io::Result<()> {
    let folder = file.parent().unwrap_or(file);
    let mut maker = fs::DirBuilder::new();
    maker.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut maker, 0o700);
    maker.create(folder)?;
    let head = serde_json::to_vec(&Head {
        asked: asked.to_owned(),
        url: page.url.to_string(),
        content_type: page.content_type.clone(),
        link: page.link.clone(),
    })?;
    let mut new = tempfile::NamedTempFile::new_in(folder)?;
    new.write_all(&head)?;
    new.write_all(b"\n")?;
    new.write_all(&page.body)?;
    new.persist(file)?;
    Ok(())
}
