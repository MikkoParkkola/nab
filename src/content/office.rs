// SPDX-License-Identifier: AGPL-3.0-only
// nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.
//! Word, Excel and `PowerPoint` files as Markdown.
//!
//! `office_oxide` reads the files. This module decides whether a body is such a
//! file, sets the limits for a file nobody vouches for, and words the errors.

use std::io::Cursor;

use anyhow::{Result, anyhow, bail};
use office_oxide::cfb::CfbReader;
use office_oxide::ir_render::MarkdownOptions;
use office_oxide::limits::Limits;
use office_oxide::options::ParseOptions;
use office_oxide::{Document, DocumentFormat};

/// What an Office body is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OfficeFile {
    Readable(DocumentFormat),
    /// Encrypted with a password; which program made it is not visible.
    Protected,
}

impl OfficeFile {
    /// The media type of the file itself, whatever the server called it.
    pub(super) fn media_type(self) -> &'static str {
        match self {
            Self::Readable(format) => format.mime_type(),
            Self::Protected => "application/octet-stream",
        }
    }
}

/// Which Office file `bytes` are, or `None` for anything else.
///
/// The contents decide, because servers often send these files as
/// `application/octet-stream` or `application/zip`. `mime` is asked only for a
/// body that starts like an Office file but is too damaged to look into.
pub(super) fn sniff(bytes: &[u8], mime: &str) -> Option<OfficeFile> {
    let body = Cursor::new(bytes);
    let contents = if bytes.starts_with(b"PK\x03\x04") {
        zip::ZipArchive::new(body)
            .ok()
            .map(|archive| in_package(&archive))
    } else if bytes.starts_with(b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1") {
        CfbReader::new(body)
            .ok()
            .map(|container| in_container(&container))
    } else {
        return None;
    };
    contents.unwrap_or_else(|| format_of_type(mime).map(OfficeFile::Readable))
}

/// The Office file in a zip package, from the folder its parts are in.
fn in_package(archive: &zip::ZipArchive<Cursor<&[u8]>>) -> Option<OfficeFile> {
    archive.index_for_name("[Content_Types].xml")?;
    [
        ("word/", DocumentFormat::Docx),
        ("xl/", DocumentFormat::Xlsx),
        ("ppt/", DocumentFormat::Pptx),
    ]
    .into_iter()
    .find(|(folder, _)| {
        archive
            .file_names()
            .flatten()
            .any(|name| name.starts_with(folder))
    })
    .map(|(_, format)| OfficeFile::Readable(format))
}

/// The Office file in an OLE container. Only the container's own directory
/// counts: the text or an embedded file may name the same streams.
fn in_container(container: &CfbReader<Cursor<&[u8]>>) -> Option<OfficeFile> {
    if container.has_root_entry("EncryptedPackage") {
        return Some(OfficeFile::Protected);
    }
    // Of the older formats only Word's is read; Excel and PowerPoint files of
    // that age stay binary files.
    container
        .has_root_entry("WordDocument")
        .then_some(OfficeFile::Readable(DocumentFormat::Doc))
}

fn format_of_type(mime: &str) -> Option<DocumentFormat> {
    [
        DocumentFormat::Docx,
        DocumentFormat::Xlsx,
        DocumentFormat::Pptx,
        DocumentFormat::Doc,
    ]
    .into_iter()
    .find(|format| format.mime_type() == mime)
}

/// The file's text as Markdown. Text the author hid or deleted is left out, as
/// it is on a web page.
///
/// # Errors
///
/// One line for the reader when the file is protected, damaged or unpacks to
/// more than the limits allow.
pub(super) fn to_markdown(bytes: &[u8], file: OfficeFile) -> Result<String> {
    let OfficeFile::Readable(format) = file else {
        bail!("This Office file is protected with a password and cannot be read");
    };
    let mut options = ParseOptions::default();
    options.limits = Limits::strict();
    // Pictures are not shown, so they need no unpacking.
    options.lazy_pictures = true;
    Document::from_reader_with(Cursor::new(bytes.to_vec()), format, &options)
        .map(|document| document.to_markdown_with(MarkdownOptions::default()))
        .map_err(|error| {
            let kind = match format {
                DocumentFormat::Docx | DocumentFormat::Doc => "Word",
                DocumentFormat::Xlsx | DocumentFormat::Xls => "Excel",
                DocumentFormat::Pptx | DocumentFormat::Ppt => "PowerPoint",
            };
            let reason = error.to_string().replace(['\r', '\n'], " ");
            anyhow!("This {kind} file cannot be read: {reason}")
        })
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write as _};

    use super::super::ContentRouter;

    const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    const CONTENT: &str = "application/vnd.openxmlformats-officedocument";

    /// An Office package: `main` is the part the package points at, `parts`
    /// are all parts with their content types.
    fn package(main: &str, parts: &[(&str, &str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let mut put = |name: &str, body: &str| {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        };
        let types = parts
            .iter()
            .filter(|(_, kind, _)| !kind.is_empty())
            .map(|(name, kind, _)| {
                format!(r#"<Override PartName="/{name}" ContentType="{CONTENT}.{kind}+xml"/>"#)
            })
            .collect::<Vec<_>>()
            .concat();
        put(
            "[Content_Types].xml",
            &format!(
                r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/>{types}</Types>"#
            ),
        );
        put(
            "_rels/.rels",
            &relations(&[("rId1", "officeDocument", main, "")]),
        );
        for (name, _, body) in parts {
            put(name, body);
        }
        zip.finish().unwrap().into_inner()
    }

    fn relations(links: &[(&str, &str, &str, &str)]) -> String {
        let links = links
            .iter()
            .map(|(id, kind, target, extra)| {
                format!(
                    r#"<Relationship Id="{id}" Type="{REL}/{kind}" Target="{target}" {extra}/>"#
                )
            })
            .collect::<Vec<_>>()
            .concat();
        format!(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{links}</Relationships>"#
        )
    }

    fn docx(body: &str) -> Vec<u8> {
        let document = format!(
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="{REL}"><w:body>{body}</w:body></w:document>"#
        );
        let styles = r#"<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:pPr><w:outlineLvl w:val="0"/></w:pPr></w:style></w:styles>"#;
        let numbering = r#"<w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/><w:lvlText w:val="-"/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num></w:numbering>"#;
        let links = relations(&[
            ("rId1", "styles", "styles.xml", ""),
            ("rId2", "numbering", "numbering.xml", ""),
            (
                "rId3",
                "hyperlink",
                "https://example.com/rules",
                r#"TargetMode="External""#,
            ),
        ]);
        package(
            "word/document.xml",
            &[
                (
                    "word/document.xml",
                    "wordprocessingml.document.main",
                    &document,
                ),
                ("word/styles.xml", "wordprocessingml.styles", styles),
                (
                    "word/numbering.xml",
                    "wordprocessingml.numbering",
                    numbering,
                ),
                ("word/_rels/document.xml.rels", "", &links),
            ],
        )
    }

    const LETTER: &str = r#"
        <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Travel rules</w:t></w:r></w:p>
        <w:p><w:r><w:t xml:space="preserve">Read the </w:t></w:r><w:hyperlink r:id="rId3"><w:r><w:t>full text</w:t></w:r></w:hyperlink></w:p>
        <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>Book early</w:t></w:r></w:p>
        <w:p><w:r><w:rPr><w:vanish/></w:rPr><w:t>Hidden order</w:t></w:r></w:p>
        <w:p><w:del w:id="1" w:author="a"><w:r><w:delText>Old rule</w:delText></w:r></w:del></w:p>
        <w:tbl><w:tr><w:tc><w:p><w:r><w:t>City</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Limit</w:t></w:r></w:p></w:tc></w:tr>
        <w:tr><w:tc><w:p><w:r><w:t>Oslo</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>120</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#;

    fn text_of(bytes: &[u8], content_type: &str) -> String {
        ContentRouter::new()
            .convert(bytes, content_type)
            .unwrap()
            .markdown
    }

    fn error_of(bytes: &[u8], content_type: &str) -> String {
        let error = ContentRouter::new()
            .convert(bytes, content_type)
            .expect_err("the file cannot be read");
        format!("{error:#}")
    }

    #[test]
    fn a_word_file_gives_headings_links_lists_and_tables() {
        let text = text_of(&docx(LETTER), DOCX);
        for line in [
            "# Travel rules",
            "[full text](https://example.com/rules)",
            "- Book early",
            "| City | Limit |",
            "| Oslo | 120 |",
        ] {
            assert!(text.contains(line), "{line:?} missing from:\n{text}");
        }
        assert!(!text.contains("Hidden order"), "{text}");
        assert!(!text.contains("Old rule"), "{text}");
    }

    #[test]
    fn an_office_file_is_recognised_whatever_the_server_calls_it() {
        let letter = docx(LETTER);
        for kind in [
            "application/octet-stream",
            "application/zip",
            "text/plain",
            "text/html",
            "",
        ] {
            let text = text_of(&letter, kind);
            assert!(text.contains("# Travel rules"), "{kind:?}: {text}");
        }
    }

    #[test]
    fn an_excel_file_gives_its_sheets_as_tables() {
        let book = format!(
            r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="{REL}"><sheets><sheet name="Prices" sheetId="1" r:id="rId1"/></sheets></workbook>"#
        );
        let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>City</t></is></c><c r="B1" t="inlineStr"><is><t>Day</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>Oslo</t></is></c><c r="B2" s="1"><v>45292</v></c></row></sheetData></worksheet>"#;
        let styles = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><numFmts count="1"><numFmt numFmtId="164" formatCode="yyyy\-mm\-dd"/></numFmts><cellXfs count="2"><xf numFmtId="0"/><xf numFmtId="164" applyNumberFormat="1"/></cellXfs></styleSheet>"#;
        let links = relations(&[
            ("rId1", "worksheet", "worksheets/sheet1.xml", ""),
            ("rId2", "styles", "styles.xml", ""),
        ]);
        let bytes = package(
            "xl/workbook.xml",
            &[
                ("xl/workbook.xml", "spreadsheetml.sheet.main", &book),
                ("xl/worksheets/sheet1.xml", "spreadsheetml.worksheet", sheet),
                ("xl/styles.xml", "spreadsheetml.styles", styles),
                ("xl/_rels/workbook.xml.rels", "", &links),
            ],
        );
        let text = text_of(&bytes, "application/octet-stream");
        assert!(text.contains("## Prices"), "{text}");
        assert!(text.contains("| Oslo | 2024-01-01 |"), "{text}");
    }

    #[test]
    fn a_powerpoint_file_gives_its_slides() {
        let ns = format!(
            r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="{REL}" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main""#
        );
        let show = format!(
            r#"<p:presentation {ns}><p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst></p:presentation>"#
        );
        let slide = format!(
            r#"<p:sld {ns}><p:cSld><p:spTree><p:sp><p:nvSpPr><p:cNvPr id="2" name="Title"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Plan for spring</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
        );
        let notes = format!(
            r#"<p:notes {ns}><p:cSld><p:spTree><p:sp><p:nvSpPr><p:cNvPr id="3" name="Notes"/><p:cNvSpPr/><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Thank the team first</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:notes>"#
        );
        let links = relations(&[("rId1", "slide", "slides/slide1.xml", "")]);
        let slide_links =
            relations(&[("rId1", "notesSlide", "../notesSlides/notesSlide1.xml", "")]);
        let bytes = package(
            "ppt/presentation.xml",
            &[
                (
                    "ppt/presentation.xml",
                    "presentationml.presentation.main",
                    &show,
                ),
                ("ppt/slides/slide1.xml", "presentationml.slide", &slide),
                ("ppt/_rels/presentation.xml.rels", "", &links),
                (
                    "ppt/notesSlides/notesSlide1.xml",
                    "presentationml.notesSlide",
                    &notes,
                ),
                ("ppt/slides/_rels/slide1.xml.rels", "", &slide_links),
            ],
        );
        let text = text_of(&bytes, "application/octet-stream");
        assert!(text.contains("# Plan for spring"), "{text}");
        assert!(text.contains("Thank the team first"), "{text}");
    }

    #[test]
    fn an_older_word_file_is_read_too() {
        let bytes = include_bytes!("../../tests/fixtures/office/letter.doc");
        let text = text_of(bytes, "application/octet-stream");
        assert!(text.contains("Travel rules for the spring trip"), "{text}");
        assert!(text.contains("| Oslo | 120 |"), "{text}");
    }

    #[test]
    fn a_damaged_word_file_is_one_clear_line() {
        let letter = docx(LETTER);
        let error = error_of(&letter[..letter.len() / 2], DOCX);
        assert!(
            error.starts_with("This Word file cannot be read"),
            "{error}"
        );
        assert_eq!(error.lines().count(), 1, "{error}");
    }

    /// The older Word file with its main stream renamed to `stream`.
    fn container_with(stream: &str) -> Vec<u8> {
        let mut bytes = include_bytes!("../../tests/fixtures/office/letter.doc").to_vec();
        let old = utf16("WordDocument");
        let entry = bytes
            .windows(old.len())
            .position(|window| window == old)
            .unwrap();
        let mut name = utf16(stream);
        name.resize(64, 0);
        bytes[entry..entry + 64].copy_from_slice(&name);
        // The directory entry stores the length of its name, end mark included.
        bytes[entry + 64] = u8::try_from(2 * (stream.len() + 1)).unwrap();
        bytes
    }

    fn utf16(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn a_password_protected_file_says_so() {
        // Office wraps an encrypted file in an OLE container.
        assert_eq!(
            error_of(
                &container_with("EncryptedPackage"),
                "application/octet-stream"
            ),
            "This Office file is protected with a password and cannot be read"
        );
    }

    #[test]
    fn a_word_file_that_mentions_encryption_is_still_read() {
        let mut bytes = include_bytes!("../../tests/fixtures/office/letter.doc").to_vec();
        bytes.extend(utf16("EncryptedPackage"));
        bytes.resize(bytes.len().next_multiple_of(512), 0);
        let text = text_of(&bytes, "application/msword");
        assert!(text.contains("Travel rules for the spring trip"), "{text}");
    }

    #[test]
    fn another_ole_file_stays_a_binary_file() {
        let mut bytes = container_with("Workbook");
        bytes.extend(utf16("WordDocument"));
        bytes.resize(bytes.len().next_multiple_of(512), 0);
        for kind in ["application/octet-stream", "application/msword"] {
            let text = text_of(&bytes, kind);
            assert!(text.starts_with("[Binary file: "), "{kind}: {text}");
        }
    }

    #[test]
    fn a_main_part_under_another_name_is_found() {
        let bytes = package(
            "word/document2.xml",
            &[(
                "word/document2.xml",
                "wordprocessingml.document.main",
                r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Second copy</w:t></w:r></w:p></w:body></w:document>"#,
            )],
        );
        let result = ContentRouter::new()
            .convert(&bytes, "application/octet-stream")
            .unwrap();
        assert!(
            result.markdown.contains("Second copy"),
            "{}",
            result.markdown
        );
        assert_eq!(result.content_type, DOCX);
    }

    #[test]
    fn a_file_that_unpacks_to_a_huge_size_is_refused() {
        let filler = " ".repeat(70 << 20);
        let error = error_of(&docx(&filler), DOCX);
        assert!(
            error.starts_with("This Word file cannot be read"),
            "{error}"
        );
        assert!(error.contains("limit"), "{error}");
    }

    #[test]
    fn a_zip_that_is_not_an_office_file_stays_a_binary_file() {
        let bytes = package("notes/a.xml", &[("notes/a.xml", "", "<a/>")]);
        for kind in ["application/zip", DOCX] {
            let text = text_of(&bytes, kind);
            assert!(text.starts_with("[Binary file: "), "{kind}: {text}");
        }
    }

    #[test]
    fn a_web_page_served_as_a_word_file_is_still_a_page() {
        let page = b"<!DOCTYPE html><html><body><h1>Sign in</h1></body></html>";
        assert!(text_of(page, DOCX).contains("Sign in"));
    }
}
