use super::{
    snapshots::{URL, cursor, page},
    *,
};
use crate::web::fetch::Fetch;
use lopdf::{
    Document, EncryptionState, EncryptionVersion, Object, Permissions, Stream, dictionary,
};
use std::io::{Cursor, Write};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

const BINARY: &str = "application/octet-stream";
const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

async fn download(
    tool: &Fetch,
    args: Value,
    mime: &str,
    bytes: Vec<u8>,
) -> Result<ToolOutput, ToolError> {
    tool.run(
        serde_json::from_value(args).unwrap(),
        &ctx(48000),
        async |_, _| {
            Ok(http::Response::builder()
                .header("content-type", mime)
                .body(bytes.clone())
                .unwrap()
                .into())
        },
    )
    .await
}

async fn error(mime: &str, bytes: Vec<u8>) -> String {
    let err = download(&Fetch::default(), json!({"url":URL}), mime, bytes)
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::Failed(_)), "{err}");
    err.to_string()
}

fn pdf(pages: &[&str], password: Option<&str>) -> Vec<u8> {
    let streams = pages
        .iter()
        .map(|text| format!("BT /F1 12 Tf 20 200 Td ({text}) Tj ET"))
        .collect::<Vec<_>>();
    pdf_streams(&streams, password)
}

fn pdf_streams(pages: &[String], password: Option<&str>) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let tree = doc.new_object_id();
    let cmap = doc.add_object(Stream::new(dictionary! {}, format!("/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
        /CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n\
        3 beginbfchar\n<7E> <001B>\n<5E> <202E>\n<40> <{}>\nendbfchar\nendcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n", "0078".repeat(128)).into_bytes()));
    let font = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding", "ToUnicode" => cmap,
    });
    let mut kids = Vec::new();
    let plain = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    for body in pages {
        let stream = doc.add_object(Stream::new(dictionary! {}, body.as_bytes().to_vec()));
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => tree, "Contents" => stream,
            "MediaBox" => vec![0.into(), 0.into(), 300.into(), 300.into()],
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font, "F2" => plain } },
        });
        kids.push(Object::Reference(page));
    }
    doc.objects.insert(
        tree,
        dictionary! { "Type" => "Pages", "Count" => kids.len() as i64, "Kids" => kids }.into(),
    );
    let root = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => tree });
    let info = doc.add_object(
        dictionary! { "Title" => lopdf::text_string("\x1b[31mRésumé\x1b[0m \u{202e}2026") },
    );
    doc.trailer.set("Root", root);
    doc.trailer.set("Info", info);
    if let Some(password) = password {
        doc.trailer.set(
            "ID",
            vec![
                Object::string_literal([1; 16]),
                Object::string_literal([2; 16]),
            ],
        );
        let state = EncryptionState::try_from(EncryptionVersion::V2 {
            document: &doc,
            owner_password: "owner",
            user_password: password,
            key_length: 128,
            permissions: Permissions::all(),
        })
        .unwrap();
        doc.encrypt(&state).unwrap();
    }
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
}

#[tokio::test]
async fn pdf_pages_and_find_share_one_sanitized_source() {
    let tool = Fetch::default();
    let bytes = pdf(&["~[31mFirst^~[0m", "Second passage"], None);
    let first = download(&tool, json!({"url":URL,"limit":12}), BINARY, bytes.clone())
        .await
        .unwrap();
    assert!(
        first
            .model_view
            .contains("Format: Markdown · Extraction: pdf")
    );
    assert!(first.model_view.contains("Title: Résumé 2026"));
    assert!(
        first.model_view.ends_with("## Page 1\nFi"),
        "{}",
        first.model_view
    );
    let mut next = cursor(&first);
    assert_eq!(next["offset"], 12);
    next["limit"] = json!(200);
    let last = page(&tool, next.clone()).await.unwrap();
    assert!(
        last.model_view
            .ends_with("rst\n\n## Page 2\nSecond passage")
    );
    next["offset"] = json!(0);
    next["find"] = json!("SECOND");
    let hits = page(&tool, next).await.unwrap();
    assert!(hits.model_view.contains("[@0 ## Page 2]"));
    assert!(!hits.model_view.contains(['\x1b', '\u{202e}', '^', '~']));
    let plain = download(
        &tool,
        json!({"url":URL,"format":"text"}),
        "application/x-pdf",
        bytes.clone(),
    )
    .await
    .unwrap();
    assert!(plain.model_view.contains("Format: Text · Extraction: pdf"));
    assert!(
        plain
            .model_view
            .ends_with("Page 1\nFirst\n\nPage 2\nSecond passage")
    );
    assert!(matches!(
        download(
            &tool,
            json!({"url":URL,"format":"html"}),
            "application/pdf",
            bytes
        )
        .await,
        Err(ToolError::InvalidArgs(_))
    ));
}

#[tokio::test]
async fn pdf_errors_do_not_publish_empty_or_encrypted_pages() {
    let bytes = pdf(&[""], None);
    for broken in [b"not a PDF".to_vec(), bytes[..bytes.len() / 2].to_vec()] {
        assert!(
            error("application/pdf; version=1.4", broken)
                .await
                .contains("Malformed PDF")
        );
    }
    assert!(error(BINARY, bytes).await.contains("No extractable text"));
    for password in ["", "private"] {
        assert!(
            error(BINARY, pdf(&["private"], Some(password)))
                .await
                .contains("Encrypted PDF document cannot be extracted")
        );
    }
}

#[tokio::test]
async fn pdf_graphics_state_restores_font_and_horizontal_moves_keep_words_together() {
    let bytes = pdf_streams(
        &["BT /F2 12 Tf 20 200 Td (Hel) Tj 16 0 Td (lo) Tj ET \
         q BT /F1 12 Tf (other) Tj ET Q BT (a@b) Tj ET"
            .into()],
        None,
    );
    let out = download(&Fetch::default(), json!({"url":URL}), BINARY, bytes)
        .await
        .unwrap();
    assert!(
        out.model_view.ends_with("Hello\nother\na@b"),
        "{}",
        out.model_view
    );
}

#[tokio::test]
async fn mixed_pdf_warns_on_every_view_without_renumbering_or_stopping() {
    let tool = Fetch::default();
    let bytes = pdf(&["First", "", "Last"], None);
    let first = download(&tool, json!({"url":URL, "limit":2}), BINARY, bytes)
        .await
        .unwrap();
    let mut next = cursor(&first);
    next["limit"] = json!(100);
    let rest = page(&tool, next.clone()).await.unwrap();
    assert!(
        rest.model_view
            .ends_with(" Page 1\nFirst\n\n## Page 3\nLast")
    );
    next["find"] = json!("Last");
    let hits = page(&tool, next).await.unwrap();
    for view in [first, rest, hits] {
        assert!(
            view.model_view.contains("Warning: Some PDF pages"),
            "{}",
            view.model_view
        );
    }
}

#[tokio::test]
async fn pdf_page_limit_warns_and_stops() {
    let mut pages = vec!["body"; 50];
    pages.push("omitted");
    let out = download(
        &Fetch::default(),
        json!({"url":URL}),
        BINARY,
        pdf(&pages, None),
    )
    .await
    .unwrap();
    assert!(out.model_view.contains("Warning: PDF truncated"));
    assert!(out.truncated);
    assert!(!out.model_view.contains("Continue with web_fetch:"));
    assert!(!out.evidence.preview().unwrap().contains("more available"));
    assert!(out.model_view.ends_with("## Page 50\nbody"));
}

#[tokio::test]
async fn exact_pdf_text_limit_does_not_charge_a_trailing_line_break() {
    // The test font maps each @ to 128 x's. The final ET isn't content.
    let size = 2 << 20;
    let body = size - "## Page 1\n".len();
    let text = "@".repeat(body / 128) + &"x".repeat(body % 128);
    let tool = Fetch::default();
    let first = download(&tool, json!({"url":URL}), BINARY, pdf(&[&text], None))
        .await
        .unwrap();
    assert!(
        first
            .model_view
            .contains(&format!("Total extracted bytes: {size}"))
    );
    assert!(!first.model_view.contains("Warning:"));
    let mut args = cursor(&first);
    args["offset"] = json!(size - 1);
    let last = page(&tool, args).await.unwrap();
    assert!(last.model_view.ends_with("\n\nx"));
    assert!(!last.truncated);
}

#[tokio::test]
async fn pdf_font_expansion_is_bounded_even_within_one_operator() {
    let bytes = pdf(&[&"@".repeat(20000), "omitted"], None);
    let out = download(&Fetch::default(), json!({"url":URL}), BINARY, bytes)
        .await
        .unwrap();
    assert!(out.model_view.contains("Warning: Document truncated"));
    assert!(out.model_view.contains("Total extracted bytes: 2097152"));
    assert!(!out.model_view.contains("Page 2"));
}

fn zip(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (path, content) in entries {
        writer
            .start_file(
                *path,
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
            )
            .unwrap();
        writer.write_all(content.as_bytes()).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn office(parts: &[(&str, &str)]) -> Vec<u8> {
    let mut files = parts.to_vec();
    files.push(("[Content_Types].xml", "<Types/>"));
    files.push(("docProps/core.xml", "<core xmlns:dc='http://purl.org/dc/elements/1.1/'><dc:title>Q1 &#x202e; &amp; Q2</dc:title></core>"));
    zip(&files)
}

async fn check_office(mime: &str, bytes: Vec<u8>, expected: &str, needle: &str) {
    let tool = Fetch::default();
    let first = download(&tool, json!({"url":URL,"limit":1}), mime, bytes)
        .await
        .unwrap();
    let mut next = cursor(&first);
    next["limit"] = json!(500);
    next["offset"] = json!(0);
    let full = page(&tool, next.clone()).await.unwrap();
    assert!(
        full.model_view
            .contains("Format: Markdown · Extraction: office")
    );
    assert!(full.model_view.contains("Title: Q1 & Q2"));
    assert!(full.model_view.contains(expected), "{}", full.model_view);
    next["find"] = json!(needle);
    let hits = page(&tool, next).await.unwrap();
    assert!(hits.model_view.contains("Matching passages") && hits.model_view.contains(needle));
}

#[tokio::test]
async fn office_rejects_html_and_keeps_sanitized_byte_offsets_in_text_mode() {
    let bytes = office(&[(
        "word/document.xml",
        "<p><pPr><pStyle val='Heading1'/></pPr><r><t>A&#x202e;🦀&#13;&#10;B</t></r></p>",
    )]);
    let tool = Fetch::default();
    assert!(matches!(
        download(
            &tool,
            json!({"url":URL,"format":"html","readable":false}),
            DOCX,
            bytes.clone()
        )
        .await,
        Err(ToolError::InvalidArgs(_))
    ));
    let size = bytes.len();
    let out = download(
        &tool,
        json!({"url":URL,"format":"text","limit":3}),
        DOCX,
        bytes,
    )
    .await
    .unwrap();
    assert!(
        out.model_view
            .contains(&format!("Bytes read: {size} · Total extracted bytes: 8"))
    );
    assert!(out.model_view.ends_with("A🦀\n"));
    let mut args = cursor(&out);
    assert_eq!(args["offset"], 6);
    assert!(
        page(&tool, args.clone())
            .await
            .unwrap()
            .model_view
            .ends_with("B\n")
    );
    args["format"] = json!("markdown");
    assert!(matches!(
        page(&tool, args).await,
        Err(ToolError::InvalidArgs(_))
    ));
}

#[tokio::test]
async fn word_paragraphs_headings_breaks_tabs_and_tables() {
    let doc = "<w:document xmlns:w='urn:word'><w:body>
        <w:p><w:pPr><w:pStyle w:val='Heading2'/><w:tabs><w:tab w:val='left' w:pos='720'/></w:tabs></w:pPr><w:r><w:t>Summary</w:t></w:r></w:p>
        <w:p><w:r><w:t>A&#x2066;</w:t><w:tab/><w:t>B</w:t><w:br/><w:t>C</w:t></w:r></w:p>
        <w:tbl><w:tr><w:tc><w:p><w:r><w:t>Alpha</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Beta</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
        </w:body></w:document>";
    check_office(
        DOCX,
        office(&[("word/document.xml", doc)]),
        "## Summary\nA\tB\nC\nAlpha\tBeta",
        "Alpha",
    )
    .await;
}

#[tokio::test]
async fn presentations_use_numeric_slide_order_even_with_generic_mime() {
    let bytes = office(&[
        (
            "ppt/slides/slide10.xml",
            "<a:p xmlns:a='urn:slide'><a:r><a:t>Last</a:t></a:r></a:p>",
        ),
        (
            "ppt/slides/slide2.xml",
            "<a:p xmlns:a='urn:slide'><a:r><a:t>Earlier</a:t></a:r></a:p>",
        ),
    ]);
    check_office(
        BINARY,
        bytes,
        "## Slide 2\nEarlier\n\n## Slide 10\nLast",
        "Earlier",
    )
    .await;
}

#[tokio::test]
async fn presentation_uses_list_order_and_omits_unreferenced_parts() {
    let bytes = office(&[
        (
            "ppt/presentation.xml",
            "<p:presentation xmlns:p='urn:p' xmlns:r='urn:r'><p:sldIdLst><p:sldId id='257' r:id='b'/><p:sldId id='256' r:id='a'/></p:sldIdLst></p:presentation>",
        ),
        (
            "ppt/_rels/presentation.xml.rels",
            "<Relationships><Relationship Id='a' Target='slides/slide1.xml'/><Relationship Id='b' Target='/ppt/slides/slide3.xml'/></Relationships>",
        ),
        ("ppt/slides/slide1.xml", "<p><t>Second</t></p>"),
        ("ppt/slides/slide2.xml", "<p><t>Unused</t></p>"),
        ("ppt/slides/slide3.xml", "<p><t>First</t></p>"),
    ]);
    let out = download(&Fetch::default(), json!({"url":URL}), BINARY, bytes)
        .await
        .unwrap();
    assert!(
        out.model_view
            .ends_with("## Slide 1\nFirst\n\n## Slide 2\nSecond\n"),
        "{}",
        out.model_view
    );
    assert!(!out.model_view.contains("Unused"));
}

#[tokio::test]
async fn generated_office_headings_are_not_reported_as_readable_text() {
    for part in [
        ("ppt/slides/slide1.xml", "<p><t>&#x202e;</t></p>"),
        (
            "word/document.xml",
            "<p><pPr><pStyle val='Heading1'/></pPr><r><t> </t></r></p>",
        ),
    ] {
        assert!(
            error(BINARY, office(&[part]))
                .await
                .contains("No extractable text")
        );
    }
    let bytes = office(&[
        (
            "xl/workbook.xml",
            "<workbook><sheets><sheet name='A'/></sheets></workbook>",
        ),
        (
            "xl/worksheets/sheet1.xml",
            "<worksheet><sheetData/></worksheet>",
        ),
    ]);
    let out = download(&Fetch::default(), json!({"url":URL}), XLSX, bytes)
        .await
        .unwrap();
    assert!(
        out.model_view
            .contains("Warning: Some sheets yielded no cell values")
    );
    assert!(!out.truncated);
}

#[tokio::test]
async fn workbook_does_not_guess_missing_relationships() {
    let bytes = office(&[
        (
            "xl/workbook.xml",
            "<workbook xmlns:r='urn:r'><sheets><sheet name='Other' r:id='missing'/></sheets></workbook>",
        ),
        ("xl/_rels/workbook.xml.rels", "<Relationships/>"),
        (
            "xl/worksheets/sheet1.xml",
            "<worksheet><sheetData><row><c><v>42</v></c></row></sheetData></worksheet>",
        ),
    ]);
    assert!(error(XLSX, bytes).await.contains("Malformed"));
}

#[tokio::test]
async fn workbook_warns_about_uncached_formulas_and_keeps_later_cells() {
    let bytes = office(&[
        (
            "xl/workbook.xml",
            "<workbook><sheets><sheet name='表'/></sheets></workbook>",
        ),
        (
            "xl/worksheets/sheet1.xml",
            "<worksheet><sheetData><row><c><f>1+1</f><v/></c><c><f>2+2</f><v>4</v></c></row></sheetData></worksheet>",
        ),
    ]);
    let tool = Fetch::default();
    let out = download(
        &tool,
        json!({"url":URL,"format":"text","limit":8}),
        XLSX,
        bytes,
    )
    .await
    .unwrap();
    let next = cursor(&out);
    assert_eq!(next["offset"], "Sheet: 表".len());
    let rest = page(&tool, next).await.unwrap();
    assert!(
        rest.model_view
            .contains("Format: Text · Extraction: office")
    );
    assert!(rest.model_view.ends_with("\n\t4\n"));
    assert!(rest.model_view.contains("Warning:") && rest.model_view.contains("cached"));
    assert!(!rest.truncated);
}

#[tokio::test]
async fn workbook_relationships_shared_and_inline_strings() {
    let bytes = office(&[
        (
            "xl/workbook.xml",
            "<workbook xmlns:r='urn:rels'><sheets><sheet name='First' sheetId='4' r:id='a'/><sheet name='Other' sheetId='2' r:id='b'/></sheets></workbook>",
        ),
        (
            "xl/_rels/workbook.xml.rels",
            "<Relationships><Relationship Id='a' Target='worksheets/sheet2.xml'/><Relationship Id='b' Target='/xl/worksheets/sheet1.xml'/></Relationships>",
        ),
        (
            "xl/sharedStrings.xml",
            "<sst><si><r><t>Tea</t></r><r><t>pot</t></r><rPh sb='0' eb='3'><t>tee</t></rPh></si></sst>",
        ),
        (
            "xl/worksheets/sheet2.xml",
            "<worksheet><sheetData><row><c r='A1' t='s'><v>0</v></c><c r='C1'><v>42</v></c></row></sheetData></worksheet>",
        ),
        (
            "xl/worksheets/sheet1.xml",
            "<worksheet><sheetData><row><c t='inlineStr'><is><t>Notes</t></is></c></row></sheetData></worksheet>",
        ),
    ]);
    check_office(
        XLSX,
        bytes,
        "## Sheet: First\nTeapot\t\t42\n\n## Sheet: Other\nNotes",
        "Teapot",
    )
    .await;
}

#[tokio::test]
async fn zip_limits_bound_entry_count_and_individual_and_total_inflation() {
    let bomb = zip(&[("word/document.xml", &"a".repeat((2 << 20) + 1))]);
    assert!(bomb.len() < 10000);
    assert!(
        error(DOCX, bomb.clone())
            .await
            .contains("decompression limit")
    );
    // A falsely small declared size must not bypass the actual read bound.
    let mut forged = bomb;
    let header = forged.windows(4).rposition(|s| s == b"PK\x01\x02").unwrap();
    forged[header + 24..header + 28].copy_from_slice(&1u32.to_le_bytes());
    // zip rejects the size mismatch before the outer Take reaches its limit.
    assert!(error(DOCX, forged).await.contains("Malformed"));
    let slide = format!("<p><t>Slide</t><!--{}--></p>", "a".repeat(1500000));
    let total = office(&[
        ("ppt/slides/slide1.xml", &slide),
        ("ppt/slides/slide2.xml", &slide),
        ("ppt/slides/slide3.xml", &slide),
    ]);
    assert!(error(BINARY, total).await.contains("decompression limit"));
    let names: Vec<_> = (0..257).map(|n| n.to_string()).collect();
    let many = zip(&names.iter().map(|n| (n.as_str(), "")).collect::<Vec<_>>());
    assert!(error(BINARY, many).await.contains("entry limit"));
}

#[tokio::test]
async fn workbook_reports_row_and_cell_truncation() {
    for (rows, bound) in [
        ("<row><c><v>1</v></c></row>".repeat(2001), "2,000 row"),
        (
            format!("<row>{}</row>", "<c/>".repeat(20001)),
            "20,000 cell",
        ),
    ] {
        let sheet = format!("<worksheet><sheetData>{rows}</sheetData></worksheet>");
        let bytes = office(&[
            (
                "xl/workbook.xml",
                "<workbook><sheets><sheet name='A'/></sheets></workbook>",
            ),
            ("xl/worksheets/sheet1.xml", &sheet),
        ]);
        let out = download(
            &Fetch::default(),
            json!({"url":URL,"format":"text"}),
            XLSX,
            bytes,
        )
        .await
        .unwrap();
        assert!(out.model_view.contains("Format: Text · Extraction: office"));
        assert!(
            out.model_view
                .contains(&format!("Warning: Workbook truncated at the {bound}"))
        );
    }
}

#[tokio::test]
async fn shared_string_expansion_stops_at_a_utf8_boundary() {
    let strings = format!("<sst><si><t>{}</t></si></sst>", "🦀".repeat(1024));
    let sheet = format!(
        "<worksheet><sheetData><row>{}</row></sheetData></worksheet>",
        "<c t='s'><v>0</v></c>".repeat(1000)
    );
    let bytes = office(&[
        (
            "xl/workbook.xml",
            "<workbook><sheets><sheet name='A'/></sheets></workbook>",
        ),
        ("xl/sharedStrings.xml", &strings),
        ("xl/worksheets/sheet1.xml", &sheet),
    ]);
    let out = download(&Fetch::default(), json!({"url":URL}), XLSX, bytes)
        .await
        .unwrap();
    assert!(out.model_view.contains("Warning: Document truncated"));
    let size: usize = out
        .model_view
        .split("Total extracted bytes: ")
        .nth(1)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(((2 << 20) - 3..=2 << 20).contains(&size));
}

#[tokio::test]
async fn unknown_archives_legacy_office_and_unsafe_xml_are_not_text() {
    assert!(
        error("text/plain", b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1".to_vec())
            .await
            .contains("Legacy Office document detected")
    );
    assert!(
        error(
            "application/zip",
            zip(&[("word/document.xml", "<t>not OOXML</t>")])
        )
        .await
        .contains("Unknown ZIP content")
    );
    assert!(
        error(
            DOCX,
            office(&[(
                "word/document.xml",
                "<!DOCTYPE x [<!ENTITY test 'data'>]><x>&test;</x>"
            )])
        )
        .await
        .contains("Office XML")
    );
}

#[tokio::test]
async fn pdf_comments_between_operand_and_operator_do_not_truncate_page() {
    let bytes = pdf_streams(
        &[String::from(
            "BT /F2 12 Tf (First) Tj (Second) % comment\nTj (Third) Tj ET",
        )],
        None,
    );
    let out = download(&Fetch::default(), json!({"url":URL}), BINARY, bytes)
        .await
        .unwrap();
    assert!(
        out.model_view.contains("FirstSecondThird"),
        "{}",
        out.model_view
    );
}

#[tokio::test]
async fn pdf_identity_font_without_tounicode_warns_instead_of_fabricating_text() {
    let mut doc = Document::with_version("1.4");
    let pages = doc.new_object_id();
    let cid = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "CIDFontType2",
        "BaseFont" => "IdentityOnly",
    });
    let f1 = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "IdentityOnly",
        "Encoding" => "Identity-H",
        "DescendantFonts" => vec![cid.into()],
    });
    let f2 = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    let resources = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => f1, "F2" => f2 },
    });
    let content = doc.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 12 Tf <00410042> Tj /F2 12 Tf (Readable) Tj ET".to_vec(),
    ));
    let page = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages,
        "Contents" => content,
        "Resources" => resources,
    });
    doc.objects.insert(
        pages,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page.into()],
            "Count" => 1,
        }),
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", catalog);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();

    let out = download(&Fetch::default(), json!({"url":URL}), BINARY, bytes)
        .await
        .unwrap();
    assert!(out.model_view.contains("Readable"), "{}", out.model_view);
    assert!(!out.model_view.contains("AB"), "{}", out.model_view);
    assert!(
        out.model_view.contains("unmapped composite font"),
        "{}",
        out.model_view
    );
}

#[tokio::test]
async fn docx_alternate_content_and_xml_comments_extract_cleanly() {
    let bytes = office(&[(
        "word/document.xml",
        "<w:document xmlns:w='http://schemas.openxmlformats.org/wordprocessingml/2006/main' \
         xmlns:mc='http://schemas.openxmlformats.org/markup-compatibility/2006'>\
         <w:body>\
         <w:p><w:r><w:t>Revenue: 1<!-- note -->000</w:t></w:r></w:p>\
         <mc:AlternateContent>\
           <mc:Choice Requires='wps'><w:p><w:r><w:t>CHOICE_ONLY</w:t></w:r></w:p></mc:Choice>\
           <mc:Fallback><w:p><w:r><w:t>FALLBACK_ONLY</w:t></w:r></w:p></mc:Fallback>\
         </mc:AlternateContent>\
         </w:body></w:document>",
    )]);
    let out = download(&Fetch::default(), json!({"url":URL}), DOCX, bytes)
        .await
        .unwrap();
    assert!(
        out.model_view.contains("Revenue: 1000"),
        "{}",
        out.model_view
    );
    assert!(
        out.model_view.contains("FALLBACK_ONLY"),
        "{}",
        out.model_view
    );
    assert!(
        !out.model_view.contains("CHOICE_ONLY"),
        "{}",
        out.model_view
    );
}

#[tokio::test]
async fn xlsx_sanitizes_cell_separators_skips_chartsheets_and_accepts_custom_targets() {
    let bytes = office(&[
        (
            "xl/workbook.xml",
            "<workbook xmlns:r='http://schemas.openxmlformats.org/officeDocument/2006/relationships'>\
             <sheets>\
               <sheet name='Revenue' sheetId='1' r:id='r1'/>\
               <sheet name='Chart' sheetId='2' r:id='r2'/>\
             </sheets></workbook>",
        ),
        (
            "xl/_rels/workbook.xml.rels",
            "<Relationships>\
               <Relationship Id='r1' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet' Target='worksheets/revenue.xml'/>\
               <Relationship Id='r2' Type='http://schemas.openxmlformats.org/officeDocument/2006/relationships/chartsheet' Target='chartsheets/chart1.xml'/>\
             </Relationships>",
        ),
        (
            "xl/worksheets/revenue.xml",
            "<worksheet><sheetData>\
               <row r='1'>\
                 <c r='A1' t='inlineStr'><is><t>North&#10;Division&#9;West</t></is></c>\
                 <c r='B1'><v>1<!-- sep -->200</v></c>\
               </row>\
             </sheetData></worksheet>",
        ),
        ("xl/chartsheets/chart1.xml", "<chartsheet/>"),
    ]);
    let out = download(&Fetch::default(), json!({"url":URL}), XLSX, bytes)
        .await
        .unwrap();
    assert!(
        out.model_view.contains("North Division West\t1200"),
        "{}",
        out.model_view
    );
    assert!(
        out.model_view.contains("non-worksheet tabs"),
        "{}",
        out.model_view
    );
}

#[tokio::test]
async fn pptx_accepts_custom_slide_relationship_targets() {
    let bytes = office(&[
        (
            "ppt/presentation.xml",
            "<p:presentation xmlns:p='http://schemas.openxmlformats.org/presentationml/2006/main' \
             xmlns:r='http://schemas.openxmlformats.org/officeDocument/2006/relationships'>\
             <p:sldIdLst><p:sldId id='256' r:id='r1'/></p:sldIdLst></p:presentation>",
        ),
        (
            "ppt/_rels/presentation.xml.rels",
            "<Relationships>\
               <Relationship Id='r1' Target='slides/summary.xml'/>\
             </Relationships>",
        ),
        (
            "ppt/slides/summary.xml",
            "<p:sld xmlns:p='http://schemas.openxmlformats.org/presentationml/2006/main' \
             xmlns:a='http://schemas.openxmlformats.org/drawingml/2006/main'>\
             <a:p><a:r><a:t>Summary slide</a:t></a:r></a:p></p:sld>",
        ),
    ]);
    let out = download(
        &Fetch::default(),
        json!({"url":URL}),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        bytes,
    )
    .await
    .unwrap();
    assert!(
        out.model_view.contains("Summary slide"),
        "{}",
        out.model_view
    );
}

#[tokio::test]
async fn plain_text_mentioning_pdf_header_is_not_misclassified_as_pdf() {
    let body = b"%PDF-1.7 is the required header prefix for a PDF document.\n".to_vec();
    let out = download(&Fetch::default(), json!({"url":URL}), "text/plain", body)
        .await
        .unwrap();
    assert!(
        out.model_view
            .contains("%PDF-1.7 is the required header prefix"),
        "{}",
        out.model_view
    );
}

#[tokio::test]
async fn pdf_indirect_filter_and_extgstate_font_are_extracted() {
    let mut doc = Document::with_version("1.4");
    let pages = doc.new_object_id();
    let f1 = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    let gs1 = doc.add_object(dictionary! {
        "Type" => "ExtGState",
        "Font" => vec![f1.into(), Object::Integer(12)],
    });
    let resources = doc.add_object(dictionary! {
        "ExtGState" => dictionary! { "GS1" => gs1 },
    });
    let filter_ref = doc.add_object(Object::Name(b"FlateDecode".to_vec()));
    let mut stream = Stream::new(
        dictionary! {},
        format!("/GS1 gs BT {} (IndirectFlate) Tj ET", " ".repeat(128)).into_bytes(),
    );
    stream.compress().unwrap();
    assert!(stream.is_compressed());
    stream.dict.set("Filter", filter_ref);
    let content = doc.add_object(stream);
    let page = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages,
        "Contents" => content,
        "Resources" => resources,
    });
    doc.objects.insert(
        pages,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page.into()],
            "Count" => 1,
        }),
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", catalog);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();

    let out = download(&Fetch::default(), json!({"url":URL}), BINARY, bytes)
        .await
        .unwrap();
    assert!(
        out.model_view.contains("IndirectFlate"),
        "{}",
        out.model_view
    );
}

#[tokio::test]
async fn failed_initial_view_does_not_evict_existing_snapshots() {
    let tool = Fetch::default();
    let first = download(
        &tool,
        json!({"url": "https://example.org/0", "limit": 5}),
        "text/plain",
        b"first-doc-body".to_vec(),
    )
    .await
    .unwrap();
    let first_cursor = cursor(&first);
    for i in 1..8 {
        download(
            &tool,
            json!({"url": format!("https://example.org/{i}")}),
            "text/plain",
            format!("doc-{i}").into_bytes(),
        )
        .await
        .unwrap();
    }
    // 9th fetch fails view validation (offset beyond content) and must not evict snapshot 0.
    let err = download(
        &tool,
        json!({"url": "https://example.org/8", "offset": 999_999}),
        "text/plain",
        b"short".to_vec(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("offset"), "{err}");
    let resumed = page(&tool, first_cursor).await.unwrap();
    assert!(
        resumed.model_view.contains("-doc-"),
        "{}",
        resumed.model_view
    );
}

#[tokio::test]
async fn pdf_literal_code_fence_does_not_hide_subsequent_page_headings() {
    let bytes = pdf(
        &[
            "Intro with unclosed fence\n```rust\nlet x = 1;",
            "Second page has TargetSignal here",
        ],
        None,
    );
    let tool = Fetch::default();
    let outline = download(
        &tool,
        json!({"url": URL, "limit": 20}),
        "application/pdf",
        bytes.clone(),
    )
    .await
    .unwrap();
    assert!(
        outline.model_view.contains("## Page 1") && outline.model_view.contains("## Page 2"),
        "{}",
        outline.model_view
    );

    let found = download(
        &tool,
        json!({"url": URL, "find": "TargetSignal"}),
        "application/pdf",
        bytes,
    )
    .await
    .unwrap();
    assert!(
        found.model_view.contains("## Page 2]"),
        "{}",
        found.model_view
    );
}

#[tokio::test]
async fn pdf_variable_width_cmap_straddling_4k_boundary_decodes_cleanly() {
    let mut doc = Document::with_version("1.5");
    let pages = doc.new_object_id();
    let cmap = b"/CIDInit /ProcSet findresource begin\n\
12 dict begin\n\
begincmap\n\
/CMapName /Adobe-Identity-UCS def\n\
/CMapType 2 def\n\
2 begincodespacerange\n\
<00> <7F>\n\
<8000> <8FFF>\n\
endcodespacerange\n\
2 beginbfchar\n\
<41> <0041>\n\
<8140> <005A>\n\
endbfchar\n\
endcmap\n\
CMapName currentdict /CMap defineresource pop\n\
end\n\
end\n";
    let to_unicode = doc.add_object(Stream::new(dictionary! {}, cmap.to_vec()));
    let font = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "CustomVarWidth",
        "ToUnicode" => to_unicode,
    });
    let resources = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font },
    });
    // 4,095 single-byte <41> ('A') codes followed by 2-byte <8140> ('Z')
    // straddling the 4,096-byte boundary, then one more <41> ('A').
    let mut hex = String::with_capacity(4095 * 2 + 6);
    for _ in 0..4095 {
        hex.push_str("41");
    }
    hex.push_str("814041");
    let content = format!("BT /F1 12 Tf <{hex}> Tj ET");
    let stream = doc.add_object(Stream::new(dictionary! {}, content.into_bytes()));
    let page = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages,
        "Resources" => resources,
        "Contents" => stream,
    });
    doc.objects.insert(
        pages,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page.into()],
            "Count" => 1,
        }),
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", catalog);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();

    let out = download(
        &Fetch::default(),
        json!({"url": URL, "limit": 10000}),
        "application/pdf",
        bytes,
    )
    .await
    .unwrap();
    assert!(out.model_view.contains("AAZA"), "{}", out.model_view);
    assert!(!out.model_view.contains('\u{FFFD}'), "{}", out.model_view);
}

#[tokio::test]
async fn pdf_unmapped_three_byte_cmap_code_preserves_alignment() {
    let mut doc = Document::with_version("1.5");
    let pages = doc.new_object_id();
    let cmap = b"/CIDInit /ProcSet findresource begin\n\
12 dict begin\n\
begincmap\n\
/CMapName /Adobe-Identity-UCS def\n\
/CMapType 2 def\n\
2 begincodespacerange\n\
<00> <7F>\n\
<800000> <8FFFFF>\n\
endcodespacerange\n\
1 beginbfchar\n\
<41> <0041>\n\
endbfchar\n\
endcmap\n\
CMapName currentdict /CMap defineresource pop\n\
end\n\
end\n";
    let to_unicode = doc.add_object(Stream::new(dictionary! {}, cmap.to_vec()));
    let font = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type0",
        "BaseFont" => "CustomThreeByte",
        "ToUnicode" => to_unicode,
    });
    let resources = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font },
    });
    // Unmapped 3-byte code <814041> followed by mapped 1-byte <41> ('A').
    let stream = doc.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 12 Tf <81404141> Tj ET".to_vec(),
    ));
    let page = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages,
        "Resources" => resources,
        "Contents" => stream,
    });
    doc.objects.insert(
        pages,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page.into()],
            "Count" => 1,
        }),
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", catalog);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();

    let out = download(
        &Fetch::default(),
        json!({"url": URL}),
        "application/pdf",
        bytes,
    )
    .await
    .unwrap();
    assert!(out.model_view.ends_with("\u{FFFD}A"), "{}", out.model_view);
}
