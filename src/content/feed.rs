// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! RSS 2.0 and Atom feeds as a readable list (MIK-11610).

use std::borrow::Cow;

use roxmltree::{Document, Node};
use url::Url;

const ATOM: &str = "http://www.w3.org/2005/Atom";
const CONTENT: &str = "http://purl.org/rss/1.0/modules/content/";
const DUBLIN_CORE: &str = "http://purl.org/dc/elements/1.1/";
const ITUNES: &str = "http://www.itunes.com/dtds/podcast-1.0.dtd";
const MEDIA: &str = "http://search.yahoo.com/mrss/";
const XML: &str = "http://www.w3.org/XML/1998/namespace";

/// The feed in `bytes` as Markdown, or `None` when the body is not a feed this
/// module reads; the caller then shows it as it came. A document type
/// declaration is refused by the parser, so entities cannot expand.
pub(super) fn to_markdown(bytes: &[u8], content_type: &str, url: Option<&str>) -> Option<String> {
    if !starts_like_feed(bytes, content_type) {
        return None;
    }
    let text = decoded(bytes, content_type);
    let doc = Document::parse(text.trim_start_matches('\u{feff}').trim_start()).ok()?;
    let root = doc.root_element();
    let atom = root.has_tag_name((ATOM, "feed"));
    let feed = match root.tag_name().name() {
        "feed" if atom => root,
        "rss" => child(root, "channel")?,
        _ => return None,
    };
    let url = url.and_then(|url| Url::parse(url).ok());

    let mut blocks = Vec::new();
    if let Some(title) = child(feed, "title").and_then(title) {
        blocks.push(format!("# {title}"));
    }
    let about = if atom { "subtitle" } else { "description" };
    blocks.extend(child(feed, about).and_then(body));
    for entry in children(feed, if atom { "entry" } else { "item" }) {
        push_entry(&mut blocks, entry, url.as_ref());
    }
    Some(blocks.join("\n\n"))
}

/// Whether the first element is called `rss` or `feed`. Only a prefix is read,
/// so any other body costs next to nothing.
fn starts_like_feed(bytes: &[u8], content_type: &str) -> bool {
    let head = decoded(&bytes[..bytes.len().min(4096)], content_type);
    let mut rest = head.trim_start_matches('\u{feff}').trim_start();
    loop {
        let end = if rest.starts_with("<!--") {
            "-->"
        } else if rest.starts_with("<?") {
            "?>"
        } else {
            break;
        };
        let Some(at) = rest.find(end) else {
            return false;
        };
        rest = rest[at + end.len()..].trim_start();
    }
    let Some(tag) = rest.strip_prefix('<') else {
        return false;
    };
    let name = tag
        .split(|c: char| c.is_whitespace() || c == '>')
        .next()
        .unwrap_or_default();
    // A prefix is allowed: `<atom:feed xmlns:atom="…">`.
    matches!(name.rsplit(':').next(), Some("rss" | "feed"))
}

/// The body's text. Without a charset in the header, the XML declaration's own
/// `encoding` is used; a byte-order mark still comes first.
fn decoded<'a>(bytes: &'a [u8], content_type: &str) -> Cow<'a, str> {
    let declared = || {
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
        let declaration = head.strip_prefix("<?xml")?.split("?>").next()?;
        let value = declaration.split_once("encoding")?.1.trim_start();
        let value = value.strip_prefix('=')?.trim_start();
        let label = value.get(1..)?.split(['"', '\'']).next()?;
        encoding_rs::Encoding::for_label(label.as_bytes())
    };
    if !content_type.to_ascii_lowercase().contains("charset")
        && let Some(encoding) = declared()
    {
        return encoding.decode(bytes).0;
    }
    super::charset::decode_body(bytes, content_type)
}

fn push_entry(blocks: &mut Vec<String>, entry: Node<'_, '_>, url: Option<&Url>) {
    let title = child(entry, "title").and_then(title);
    blocks.push(match (title, entry_link(entry, url)) {
        (Some(title), Some(link)) => format!("## [{}]({link})", escaped(&title)),
        (Some(title), None) => format!("## {title}"),
        (None, Some(link)) => format!("## [{}]({link})", escaped(&link)),
        (None, None) => "## Untitled".to_owned(),
    });

    let date = ["pubDate", "published", "updated"]
        .iter()
        .find_map(|name| child(entry, name).and_then(line))
        .or_else(|| child_in(entry, DUBLIN_CORE, "date").and_then(line));
    let mut byline: Vec<String> = children(entry, "author")
        .filter_map(|author| line(child(author, "name").unwrap_or(author)))
        .collect();
    if byline.is_empty() {
        byline = entry
            .children()
            .filter(|node| node.has_tag_name((DUBLIN_CORE, "creator")))
            .filter_map(line)
            .collect();
    }
    if byline.is_empty() {
        byline.extend(child_in(entry, ITUNES, "author").and_then(line));
    }
    let authors = (!byline.is_empty()).then(|| byline.join(", "));
    let byline: Vec<String> = date.into_iter().chain(authors).collect();
    if !byline.is_empty() {
        blocks.push(byline.join(" · "));
    }

    // Atom may also keep an entry's text elsewhere and give only its address.
    let attached = children(entry, "enclosure")
        .chain(children(entry, "link").filter(|link| link.attribute("rel") == Some("enclosure")))
        .chain(children(entry, "content"));
    for file in attached {
        let address = ["url", "href", "src"]
            .iter()
            .find_map(|name| file.attribute(*name));
        if let Some(address) = address.and_then(|raw| resolved(file, raw, url)) {
            let kind = match media_type(file)
                .as_deref()
                .and_then(|t| t.split('/').next())
            {
                Some("audio") => "Audio",
                Some("video") => "Video",
                Some("image") => "Picture",
                _ => "File",
            };
            blocks.push(format!("[{kind}]({address})"));
        }
    }

    blocks.extend(
        child_in(entry, CONTENT, "encoded")
            .and_then(body)
            .or_else(|| child(entry, "content").and_then(body))
            .or_else(|| child(entry, "description").and_then(body))
            .or_else(|| child(entry, "summary").and_then(body))
            .or_else(|| {
                entry
                    .descendants()
                    .find(|node| node.has_tag_name((MEDIA, "description")))
                    .and_then(body)
            }),
    );
}

/// The entry's own page: Atom's `alternate` link, RSS's `link`, else a `guid`
/// that is an address.
fn entry_link(entry: Node<'_, '_>, url: Option<&Url>) -> Option<String> {
    children(entry, "link")
        .filter(|link| matches!(link.attribute("rel"), None | Some("alternate")))
        .find_map(|link| match link.attribute("href") {
            Some(href) => resolved(link, href, url),
            None => resolved(link, &text(link), url),
        })
        .or_else(|| {
            let guid = child(entry, "guid")?;
            let guid = (guid.attribute("isPermaLink") != Some("false")).then(|| text(guid))?;
            // Never relative: a bare id is no address.
            web_address(&Url::parse(guid.trim()).ok()?)
        })
}

/// `raw` as a web address, read against the nearest `xml:base`, else the
/// feed's own address.
fn resolved(node: Node<'_, '_>, raw: &str, url: Option<&Url>) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let join = |base: Option<&Url>, part: &str| match base {
        Some(base) => base.join(part).ok(),
        None => Url::parse(part).ok(),
    };
    let bases: Vec<&str> = node
        .ancestors()
        .filter_map(|node| node.attribute((XML, "base")))
        .collect();
    let base = bases.into_iter().rev().fold(url.cloned(), |base, part| {
        join(base.as_ref(), part).or(base)
    });
    web_address(&join(base.as_ref(), raw)?)
}

/// `url` as a Markdown link target; `None` when it is not http or https.
fn web_address(url: &Url) -> Option<String> {
    matches!(url.scheme(), "http" | "https")
        .then(|| url.as_str().replace('(', "%28").replace(')', "%29"))
}

/// The element's `type` without parameters, in lower case.
fn media_type(node: Node<'_, '_>) -> Option<String> {
    let value = node.attribute("type")?.split(';').next()?;
    Some(value.trim().to_ascii_lowercase())
}

/// A title as one line. RSS titles often encode entities twice, so they are
/// decoded once more; a tag stays as text (`Vec<String>`) unless Atom calls the
/// title HTML.
fn title(node: Node<'_, '_>) -> Option<String> {
    let mut html = text(node);
    if !matches!(media_type(node).as_deref(), Some("html" | "text/html")) {
        if node.tag_name().namespace() == Some(ATOM) || !html.contains('&') {
            return one_line(&html);
        }
        html = html.replace('<', "&lt;");
    }
    let plain: String = scraper::Html::parse_fragment(&html)
        .root_element()
        .text()
        .collect();
    one_line(&plain)
}

/// An entry's text as Markdown; `None` when there is none.
fn body(node: Node<'_, '_>) -> Option<String> {
    let raw = text(node);
    let html = match media_type(node).as_deref() {
        Some("xhtml" | "application/xhtml+xml") => html_inside(node),
        Some("html" | "text/html") => raw,
        // Atom and Media RSS mean plain text; RSS does not say, so markup decides.
        None if !matches!(node.tag_name().namespace(), Some(ATOM | MEDIA))
            && raw.contains(['<', '&']) =>
        {
            raw
        }
        // Atom may embed any media type, base64 pictures included.
        Some(other) if !matches!(other, "text" | "plain") && !other.starts_with("text/") => {
            return None;
        }
        _ => return trimmed(&raw),
    };
    match super::html::html_to_md_checked(&html) {
        Ok(markdown) => trimmed(&markdown),
        Err(refused) => Some(refused.to_string()),
    }
}

/// The XHTML inside `root` written as HTML: no prefixes, and `<p/>` closed,
/// since an HTML parser reads it as left open. A loop, not recursion: a feed
/// may nest as deep as it likes.
fn html_inside(root: Node<'_, '_>) -> String {
    const VOID: &[&str] = &[
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source",
        "track", "wbr",
    ];
    fn close(html: &mut String, node: Node<'_, '_>) {
        let name = node.tag_name().name();
        if node.is_element() && !VOID.contains(&name) {
            html.extend(["</", name, ">"]);
        }
    }

    let mut html = String::new();
    let mut next = root.first_child();
    while let Some(node) = next {
        if node.is_element() {
            html.extend(["<", node.tag_name().name()]);
            for attribute in node.attributes() {
                let value = attribute
                    .value()
                    .replace('&', "&amp;")
                    .replace('"', "&quot;");
                html.extend([" ", attribute.name(), "=\"", &value, "\""]);
            }
            html.push('>');
        } else if let Some(text) = node.text().filter(|_| node.is_text()) {
            html.push_str(&text.replace('&', "&amp;").replace('<', "&lt;"));
        }
        next = node.first_child();
        let mut done = node;
        while next.is_none() {
            close(&mut html, done);
            next = done.next_sibling();
            if next.is_none() {
                match done.parent().filter(|parent| *parent != root) {
                    Some(parent) => done = parent,
                    None => break,
                }
            }
        }
    }
    html
}

fn escaped(label: &str) -> String {
    label
        .replace('\\', r"\\")
        .replace('[', r"\[")
        .replace(']', r"\]")
}

fn trimmed(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn one_line(text: &str) -> Option<String> {
    trimmed(&text.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn line(node: Node<'_, '_>) -> Option<String> {
    one_line(&text(node))
}

fn text(node: Node<'_, '_>) -> String {
    node.descendants()
        .filter(Node::is_text)
        .filter_map(|node| node.text())
        .collect()
}

/// The children called `name` in the feed's own namespace, so that an
/// extension's `media:title` is never taken for the title.
fn children<'a, 'i: 'a>(parent: Node<'a, 'i>, name: &str) -> impl Iterator<Item = Node<'a, 'i>> {
    parent.children().filter(move |node| {
        node.tag_name().name() == name
            && node.tag_name().namespace() == parent.tag_name().namespace()
    })
}

fn child<'a, 'i>(parent: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    children(parent, name).next()
}

fn child_in<'a, 'i>(parent: Node<'a, 'i>, namespace: &str, name: &str) -> Option<Node<'a, 'i>> {
    parent
        .children()
        .find(|node| node.has_tag_name((namespace, name)))
}

#[cfg(test)]
mod tests {
    use crate::content::ContentRouter;

    const FEED_URL: &str = "https://example.org/blog/feed.xml";

    fn shown(bytes: &[u8], content_type: &str) -> String {
        ContentRouter::new()
            .convert_with_url(bytes, content_type, Some(FEED_URL))
            .expect("a feed converts")
            .markdown
    }

    const RSS: &str = r#"<?xml version="1.0"?>
<?xml-stylesheet href="/style.xsl" type="text/xsl"?>
<!-- built by hand -->
<rss version="2.0">
  <channel>
    <title>Tea &amp;amp; Cake</title>
    <link>https://example.org/</link>
    <description><![CDATA[Weekly <b>notes</b>]]></description>
    <item>
      <m:title xmlns:m="http://search.yahoo.com/mrss/">Not this one</m:title>
      <title><![CDATA[Vec<String> [part 1]]]></title>
      <link>https://example.org/one</link>
      <pubDate>Tue, 10 Jun 2025 04:00:00 GMT</pubDate>
      <d:creator xmlns:d="http://purl.org/dc/elements/1.1/">Ada</d:creator>
      <description>Short</description>
      <c:encoded xmlns:c="http://purl.org/rss/1.0/modules/content/"><![CDATA[<p>The <a href="https://example.org/x">whole</a> text.</p><p>Our cookie recipe.</p>]]></c:encoded>
      <enclosure url="https://cdn.example.org/one.mp3?a=1&amp;b=2" length="10" type="audio/mpeg"/>
    </item>
    <item>
      <guid>https://example.org/two</guid>
      <description>First line
Second line</description>
    </item>
    <item>
      <title>No link</title>
      <guid isPermaLink="false">id-3</guid>
      <link>javascript:alert(1)</link>
    </item>
  </channel>
</rss>
"#;

    const RSS_LIST: &str = r"# Tea & Cake

Weekly **notes**

## [Vec<String> \[part 1\]](https://example.org/one)

Tue, 10 Jun 2025 04:00:00 GMT · Ada

[Audio](https://cdn.example.org/one.mp3?a=1&b=2)

The [whole](https://example.org/x) text.

Our cookie recipe.

## [https://example.org/two](https://example.org/two)

First line
Second line

## No link";

    #[test]
    fn an_rss_feed_is_a_list_of_its_entries() {
        assert_eq!(shown(RSS.as_bytes(), "application/rss+xml"), RSS_LIST);
    }

    #[test]
    fn a_feed_is_recognised_by_its_content_whatever_its_served_type() {
        for served in [
            "text/xml",
            "application/xml; charset=utf-8",
            "text/html",
            "text/plain",
            "",
        ] {
            assert_eq!(shown(RSS.as_bytes(), served), RSS_LIST, "{served}");
        }
    }

    #[test]
    fn an_atom_feed_is_a_list_of_its_entries() {
        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom" xml:base="/news/">
  <title type="html">Rust &amp;lt;3 &lt;b&gt;news&lt;/b&gt;</title>
  <subtitle>All of it</subtitle>
  <entry>
    <title>One</title>
    <link rel="self" href="https://example.org/api/1"/>
    <link href="1.html"/>
    <link rel="enclosure" type="video/mp4" href="/v/1.mp4"/>
    <published>2025-06-10T04:00:00Z</published>
    <updated>2025-06-11T04:00:00Z</updated>
    <author><name>Ada</name><uri>https://example.org/ada</uri></author>
    <author><name>Grace</name></author>
    <summary>Short</summary>
    <content type="html">&lt;p&gt;Whole &lt;em&gt;text&lt;/em&gt;&lt;/p&gt;</content>
  </entry>
  <entry>
    <title>Two</title>
    <updated>2025-06-12T04:00:00Z</updated>
    <content type="xhtml"><div xmlns="http://www.w3.org/1999/xhtml"><p>In <strong>XHTML</strong></p></div></content>
  </entry>
  <entry>
    <title>Elsewhere</title>
    <summary>In short</summary>
    <content type="text/html" src="full.html"/>
  </entry>
  <entry>
    <title>Three</title>
    <content type="text">a &lt;b&gt; c</content>
  </entry>
  <entry>
    <title>Four</title>
    <m:group xmlns:m="http://search.yahoo.com/mrss/"><m:title>x</m:title><m:description>About the video</m:description></m:group>
  </entry>
</feed>"#;
        let expected = "# Rust <3 news

All of it

## [One](https://example.org/news/1.html)

2025-06-10T04:00:00Z · Ada, Grace

[Video](https://example.org/v/1.mp4)

Whole *text*

## Two

2025-06-12T04:00:00Z

In **XHTML**

## Elsewhere

[File](https://example.org/news/full.html)

In short

## Three

a <b> c

## Four

About the video";
        assert_eq!(shown(atom.as_bytes(), "application/atom+xml"), expected);
    }

    #[test]
    fn other_xml_and_feeds_that_do_not_parse_are_shown_as_they_came() {
        for (what, body) in [
            (
                "a sitemap",
                r#"<?xml version="1.0"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"><url><loc>https://example.org/</loc></url></urlset>"#,
            ),
            (
                "a feed element of another format",
                "<feed><entry><title>x</title></entry></feed>",
            ),
            ("no channel", r#"<rss version="2.0"/>"#),
            ("not a feed name", "<rssx><channel/></rssx>"),
            (
                "broken",
                "<rss><channel><title>x</title><item></channel></rss>",
            ),
            (
                "a document type",
                r#"<!DOCTYPE rss [<!ENTITY a "b">]><rss><channel><title>&a;</title></channel></rss>"#,
            ),
            ("text that names one", "The <rss> element holds a channel."),
        ] {
            assert_eq!(shown(body.as_bytes(), "application/xml"), body, "{what}");
        }
    }

    #[test]
    fn a_feed_in_another_character_set_is_read() {
        let list = "# Žluťoučký kůň";
        let xml = |encoding: &str| {
            format!(
                r#"<?xml version="1.0" encoding="{encoding}"?><rss><channel><title>Žluťoučký kůň</title></channel></rss>"#
            )
        };
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend(xml("utf-16").encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(shown(&utf16, "application/xml"), list);

        let declared = xml("windows-1250");
        let (bytes, ..) = encoding_rs::WINDOWS_1250.encode(&declared);
        assert_eq!(shown(&bytes, "application/rss+xml"), list);
        assert_eq!(
            shown(&bytes, "application/rss+xml; charset=windows-1250"),
            list
        );
    }

    #[test]
    fn xhtml_text_is_kept_whole() {
        let feed = r#"<a:feed xmlns:a="http://www.w3.org/2005/Atom" xmlns:h="http://www.w3.org/1999/xhtml"><a:entry><a:title>X</a:title><a:content type="xhtml"><h:div><h:iframe src="x"/><h:p>Fish &amp; &lt;chips&gt;</h:p><h:p><h:a id="here"/>After<h:br/>line</h:p></h:div></a:content></a:entry></a:feed>"#;
        let list = shown(feed.as_bytes(), "text/xml");
        for kept in ["## X", "Fish", "chips", "After", "line"] {
            assert!(list.contains(kept), "{kept} is missing: {list}");
        }
    }

    #[test]
    fn plain_text_keeps_its_signs_and_lines() {
        let feed = r#"<feed xmlns="http://www.w3.org/2005/Atom"><entry><title>The &amp;amp; sign</title><m:description xmlns:m="http://search.yahoo.com/mrss/">Salt &amp; &lt;3
next line</m:description></entry></feed>"#;
        assert_eq!(
            shown(feed.as_bytes(), "text/xml"),
            "## The &amp; sign\n\nSalt & <3\nnext line"
        );
    }

    #[test]
    fn a_media_type_is_read_in_any_spelling() {
        let feed = r#"<feed xmlns="http://www.w3.org/2005/Atom"><entry><title>T</title><content type="Text/HTML; charset=utf-8">&lt;p&gt;One &lt;b&gt;two&lt;/b&gt;&lt;/p&gt;</content></entry></feed>"#;
        assert_eq!(shown(feed.as_bytes(), "text/xml"), "## T\n\nOne **two**");
    }

    #[test]
    fn empty_dates_and_authors_give_way_to_the_next() {
        let feed = r#"<rss xmlns:d="http://purl.org/dc/elements/1.1/"><channel><item><title>T</title><pubDate/><d:date>2025-06-10</d:date><author/><d:creator>Ada</d:creator><d:creator>Grace</d:creator></item></channel></rss>"#;
        assert_eq!(
            shown(feed.as_bytes(), "text/xml"),
            "## T\n\n2025-06-10 · Ada, Grace"
        );
    }
}
