//! RSS 2.0 and Atom feeds as a readable list (MIK-11610).

/// The feed in `bytes` as Markdown, or `None` when the body is not a feed this
/// module reads; the caller then shows it as it came.
pub(super) fn to_markdown(_bytes: &[u8], _content_type: &str, _url: Option<&str>) -> Option<String> {
    None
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
    fn a_feed_list_is_shorter_than_its_xml() {
        assert!(shown(RSS.as_bytes(), "text/xml").len() * 2 < RSS.len());
    }
}
