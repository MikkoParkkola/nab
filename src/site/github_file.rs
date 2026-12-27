// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! A GitHub link to one file (`/{owner}/{repo}/blob/{branch}/{path}`) read
//! from the repository, not from the page around it.
//!
//! `github.com/{owner}/{repo}/raw/...` takes the same rest of the address and
//! redirects to the file, so GitHub itself decides where the branch name ends
//! and the path begins.

use anyhow::{Result, bail};

use super::github::repo_path_segments;
use super::{SiteContent, SiteMetadata};
use crate::content::ContentRouter;
use crate::http_client::{
    AcceleratedClient, SafeFetchConfig, SafeFetchResponse, prefix_truncation_note, truncation_note,
};

/// The address of the file itself behind a link to its page on GitHub.
#[must_use]
pub fn raw_file_url(url: &str) -> Option<String> {
    let segments = repo_path_segments(url)?;
    let [owner, repo, kind, rest @ ..] = segments.as_slice() else {
        return None;
    };
    (kind == "blob" && rest.len() >= 2)
        .then(|| format!("https://github.com/{owner}/{repo}/raw/{}", rest.join("/")))
}

/// The first and last line that `#L10`, `#L10-L20` or `#L10C1-L20C5` asks for.
fn asked_lines(url: &str) -> Option<(usize, usize)> {
    let line = |part: &str| -> Option<usize> {
        let digits = part.strip_prefix('L')?.split('C').next()?;
        digits.parse().ok().filter(|n| *n > 0)
    };
    let (_, fragment) = url.split_once('#')?;
    let (from, to) = fragment.split_once('-').unwrap_or((fragment, fragment));
    let (from, to) = (line(from)?, line(to)?);
    Some((from.min(to), from.max(to)))
}

/// Read the file behind `url`. An error sends the caller to the page itself,
/// which says that a file is missing or private.
pub(super) async fn extract(url: &str, client: &AcceleratedClient) -> Result<SiteContent> {
    let Some(raw_url) = raw_file_url(url) else {
        bail!("not a link to a file on GitHub");
    };
    let config = SafeFetchConfig {
        prefer_markdown: false,
        ..SafeFetchConfig::default()
    };
    let response = client.fetch_safe(&raw_url, &config).await?;
    if !response.status.is_success() {
        bail!("GitHub answered HTTP {} for the file", response.status);
    }
    // Files come as `text/plain`, HTML files too: this is a page of the site,
    // such as a login or the list of a folder.
    if response
        .content_type
        .to_ascii_lowercase()
        .starts_with("text/html")
    {
        bail!("GitHub answered with a page instead of the file");
    }
    let last = raw_url.rsplit('/').next().unwrap_or_default();
    let name =
        urlencoding::decode(last).map_or_else(|_| last.to_owned(), std::borrow::Cow::into_owned);
    Ok(SiteContent {
        markdown: file_markdown(&name, asked_lines(url), &raw_url, &response)?,
        metadata: SiteMetadata {
            author: None,
            title: Some(name),
            published: None,
            platform: "GitHub".to_string(),
            canonical_url: url.split('#').next().unwrap_or(url).to_owned(),
            media_urls: vec![],
            engagement: None,
        },
    })
}

/// The file under its name: text in a code block, a picture as a picture, and
/// any other file by the reader for its kind.
fn file_markdown(
    name: &str,
    lines: Option<(usize, usize)>,
    raw_url: &str,
    response: &SafeFetchResponse,
) -> Result<String> {
    let kind = response.content_type.to_ascii_lowercase();
    if kind.starts_with("image/") {
        let address = raw_url.replace('(', "%28").replace(')', "%29");
        let alt = name.replace(['[', ']'], " ");
        return Ok(format!("# {name}\n\n![{alt}]({address})"));
    }
    let body = if kind.starts_with("text/") && !response.body.contains(&0) {
        let text = response.text_lossy();
        if response.truncated && lines.is_some_and(|(from, _)| from > text.lines().count()) {
            bail!("the asked lines are beyond the part of the file that nab downloads");
        }
        code_block(&text, lines)
    } else {
        ContentRouter::new()
            .convert_with_url(&response.body, &response.content_type, Some(raw_url))?
            .markdown
    };
    let note = response
        .truncated
        .then(|| truncation_note(response.body.len()));
    Ok(format!(
        "# {name}\n\n{}",
        prefix_truncation_note(body, note.as_deref())
    ))
}

/// `text`, or the asked lines of it, unchanged between two fences that are
/// longer than any run of backticks inside.
fn code_block(text: &str, asked: Option<(usize, usize)>) -> String {
    let total = text.lines().count();
    let (note, shown) = match asked {
        None => (String::new(), text.to_owned()),
        Some((from, _)) if from > total => (
            format!("The link asks for line {from}, but the file has {total} lines:\n\n"),
            text.to_owned(),
        ),
        Some((from, to)) => {
            let to = to.min(total);
            (
                format!("Lines {from} to {to} of {total}:\n\n"),
                text.split_inclusive('\n')
                    .skip(from - 1)
                    .take(to - from + 1)
                    .collect(),
            )
        }
    };
    let longest = shown
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(longest.max(2) + 1);
    let end = if shown.is_empty() || shown.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    format!("{note}{fence}\n{shown}{end}{fence}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PYTHON: &str =
        "def rot(c):\n    if c < 'a' and c > 'z':  # a_b * c\n\n        return c\n";

    fn answer(content_type: &str, body: &[u8]) -> SafeFetchResponse {
        SafeFetchResponse {
            status: reqwest::StatusCode::OK,
            version: reqwest::Version::HTTP_11,
            url: url::Url::parse("https://raw.githubusercontent.com/o/r/main/f").unwrap(),
            content_type: content_type.to_owned(),
            headers: vec![],
            body: body.to_vec().into(),
            truncated: false,
            redirect_count: 1,
        }
    }

    fn shown(name: &str, lines: Option<(usize, usize)>, content_type: &str, body: &[u8]) -> String {
        file_markdown(
            name,
            lines,
            "https://github.com/o/r/raw/main/f",
            &answer(content_type, body),
        )
        .unwrap()
    }

    #[test]
    fn a_file_link_becomes_the_address_of_the_file() {
        for (page, raw) in [
            ("o/r/blob/main/src/a.rs", "o/r/raw/main/src/a.rs"),
            ("o/r/blob/fix/a-b/src/a.rs#L3", "o/r/raw/fix/a-b/src/a.rs"),
            ("o/r/blob/v1.2/a%20b.md?plain=1", "o/r/raw/v1.2/a%20b.md"),
        ] {
            assert_eq!(
                raw_file_url(&format!("https://github.com/{page}")),
                Some(format!("https://github.com/{raw}"))
            );
        }
        for other in [
            "https://github.com/o/r",
            "https://github.com/o/r/blob/main",
            "https://github.com/o/r/issues/1",
            "https://github.com/o/r/raw/main/a.rs",
            "https://gist.github.com/o/r/blob/main/a.rs",
        ] {
            assert_eq!(raw_file_url(other), None, "{other}");
        }
    }

    #[test]
    fn the_line_part_of_a_link_is_read() {
        let asked = |part: &str| asked_lines(&format!("https://github.com/o/r/blob/m/a{part}"));
        assert_eq!(asked("#L10"), Some((10, 10)));
        assert_eq!(asked("#L10-L20"), Some((10, 20)));
        assert_eq!(asked("#L20C5-L10C1"), Some((10, 20)));
        for none in ["", "#readme", "#L", "#L0", "#L1-x"] {
            assert_eq!(asked(none), None, "{none}");
        }
    }

    #[test]
    fn a_text_file_is_unchanged_in_a_code_block() {
        assert_eq!(
            shown(
                "this.py",
                None,
                "text/plain; charset=utf-8",
                PYTHON.as_bytes()
            ),
            format!("# this.py\n\n```\n{PYTHON}```\n")
        );
        // A file with fences of its own gets a longer one, and an HTML file
        // is code too.
        let markdown = "# Use\n\n````md\n```sh\nnab\n```\n````\n";
        assert_eq!(
            shown("README.md", None, "text/plain", markdown.as_bytes()),
            format!("# README.md\n\n`````\n{markdown}`````\n")
        );
        let page = "<!DOCTYPE html>\n<html><body><p>Hi</p></body></html>";
        assert_eq!(
            shown("a.html", None, "text/plain", page.as_bytes()),
            format!("# a.html\n\n```\n{page}\n```\n")
        );
    }

    #[test]
    fn only_the_asked_lines_are_given() {
        assert_eq!(
            code_block(PYTHON, Some((2, 3))),
            "Lines 2 to 3 of 4:\n\n```\n    if c < 'a' and c > 'z':  # a_b * c\n\n```\n"
        );
        assert_eq!(
            code_block("a\nb", Some((2, 9))),
            "Lines 2 to 2 of 2:\n\n```\nb\n```\n"
        );
        assert_eq!(
            code_block("a\nb\n", Some((7, 9))),
            "The link asks for line 7, but the file has 2 lines:\n\n```\na\nb\n```\n"
        );
    }

    #[test]
    fn a_file_that_is_not_text_goes_to_its_own_reader() {
        assert_eq!(
            shown("logo.png", None, "image/png", b"\x89PNG\0"),
            "# logo.png\n\n![logo.png](https://github.com/o/r/raw/main/f)"
        );
        let odd = file_markdown(
            "fig[1] (2).png",
            None,
            "https://github.com/o/r/raw/main/fig[1]%20(2).png",
            &answer("image/png", b"\x89PNG\0"),
        );
        assert_eq!(
            odd.unwrap(),
            "# fig[1] (2).png\n\n![fig 1  (2).png](https://github.com/o/r/raw/main/fig[1]%20%282%29.png)"
        );
        let data = shown("a.bin", None, "application/octet-stream", b"\0\x01\x02");
        assert_eq!(data, "# a.bin\n\n[Binary file: 3 bytes]");
    }
}
