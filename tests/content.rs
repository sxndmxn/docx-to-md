//! Regression tests for the Markdown that the converter writes.
#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;

const NS: &str = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006""#;

/// Convert a document and return (Markdown, stderr).
fn convert(name: &str, body: &str, extra: &[(&str, String)]) -> (String, String) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("in.docx");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&input).unwrap());
    let document = format!("<w:document {NS}><w:body>{body}</w:body></w:document>");
    for (part, xml) in std::iter::once(&("word/document.xml", document)).chain(extra) {
        zip.start_file(*part, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(xml.as_bytes()).unwrap();
    }
    zip.finish().unwrap();

    let out = dir.join("out");
    let result = Command::new(env!("CARGO_BIN_EXE_docx-to-md"))
        .arg(&input)
        .arg("-o")
        .arg(&out)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(result.status.success(), "{stderr}");
    (
        std::fs::read_to_string(out.join("document.md")).unwrap(),
        stderr,
    )
}

fn run(text: &str, properties: &str) -> String {
    format!(r#"<w:r><w:rPr>{properties}</w:rPr><w:t xml:space="preserve">{text}</w:t></w:r>"#)
}

fn para(content: &str) -> String {
    format!("<w:p>{content}</w:p>")
}

fn plain(text: &str) -> String {
    para(&run(text, ""))
}

fn item(text: &str, num: u32, level: u32) -> String {
    format!(
        r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="{level}"/><w:numId w:val="{num}"/></w:numPr></w:pPr>{}</w:p>"#,
        run(text, "")
    )
}

fn cell(content: &str, properties: &str) -> String {
    format!("<w:tc><w:tcPr>{properties}</w:tcPr>{content}</w:tc>")
}

#[test]
fn text_in_wrappers_and_text_boxes_is_kept_once() {
    let text_box = format!("<w:txbxContent>{}</w:txbxContent>", plain("BOX"));
    let body = [
        para(&format!("<w:ins>{}</w:ins>", run("INSERTED", ""))),
        para("<w:del><w:r><w:delText>DELETED</w:delText></w:r></w:del>"),
        format!("<w:sdt><w:sdtContent>{}</w:sdtContent></w:sdt>", plain("BLOCK")),
        para(&format!("<w:smartTag>{}</w:smartTag>", run("SMART", ""))),
        para(&format!(r#"<w:fldSimple w:instr="DATE">{}</w:fldSimple>"#, run("FIELD", ""))),
        para(&format!(
            "<mc:AlternateContent><mc:Choice><w:r><w:drawing>{text_box}</w:drawing></w:r></mc:Choice><mc:Fallback><w:r><w:pict>{text_box}</w:pict></w:r></mc:Fallback></mc:AlternateContent>"
        )),
        para("<m:oMath><m:r><m:t>MATH</m:t></m:r></m:oMath>"),
    ]
    .concat();
    let (md, stderr) = convert("wrappers", &body, &[]);
    assert_eq!(md, "INSERTED\n\nBLOCK\n\nSMART\n\nFIELD\n\nBOX\n\nMATH\n");
    assert!(stderr.contains("tracked changes"), "{stderr}");
    assert!(stderr.contains("equations"), "{stderr}");
}

#[test]
fn footnotes_are_kept_and_comments_are_reported() {
    let body = para(&format!(
        r#"{}<w:r><w:footnoteReference w:id="2"/></w:r><w:r><w:commentReference w:id="0"/></w:r>"#,
        run("text", "")
    ));
    let part = |root: &str, content: String| format!("<w:{root} {NS}>{content}</w:{root}>");
    let (md, stderr) = convert(
        "notes",
        &body,
        &[
            (
                "word/footnotes.xml",
                part(
                    "footnotes",
                    format!(r#"<w:footnote w:id="2">{}</w:footnote>"#, plain("NOTE")),
                ),
            ),
            ("word/header1.xml", part("hdr", plain("HEAD"))),
        ],
    );
    assert_eq!(md, "text[^2]\n\n[^2]: NOTE\n");
    assert!(stderr.contains("comments are not included"), "{stderr}");
    assert!(stderr.contains("headers and footers"), "{stderr}");
}

#[test]
fn lists_nest_and_numbers_continue_and_restart() {
    let numbering = format!(
        r#"<w:numbering {NS}><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="decimal"/></w:lvl><w:lvl w:ilvl="1"><w:numFmt w:val="decimal"/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num><w:num w:numId="2"><w:abstractNumId w:val="0"/><w:lvlOverride w:ilvl="0"><w:startOverride w:val="1"/></w:lvlOverride></w:num></w:numbering>"#
    );
    let body = [
        item("a", 1, 0),
        item("a1", 1, 1),
        item("b", 1, 0),
        plain("between"),
        item("c", 1, 0),
        item("again", 2, 0),
    ]
    .concat();
    let (md, _) = convert("lists", &body, &[("word/numbering.xml", numbering)]);
    assert_eq!(
        md,
        "1. a\n    1. a1\n2. b\n\nbetween\n\n3. c\n\n<!-- -->\n\n1. again\n"
    );
}

#[test]
fn style_definitions_make_headings_and_lists() {
    let styles = format!(
        r#"<w:styles {NS}><w:style w:styleId="berschrift2"><w:name w:val="heading 2"/></w:style></w:styles>"#
    );
    let body = [
        format!(
            r#"<w:p><w:pPr><w:pStyle w:val="berschrift2"/></w:pPr>{}</w:p>"#,
            run("Titel", "")
        ),
        format!(
            r#"<w:p><w:pPr><w:pStyle w:val="ListParagraph"/></w:pPr>{}</w:p>"#,
            run("indented only", "")
        ),
    ]
    .concat();
    let (md, _) = convert("styles", &body, &[("word/styles.xml", styles)]);
    assert_eq!(md, "## Titel\n\nindented only\n");
}

#[test]
fn merged_and_nested_table_cells_stay_in_their_columns() {
    let nested = format!("<w:tbl><w:tr>{}</w:tr></w:tbl>", cell(&plain("in"), ""));
    let body = format!(
        "<w:tbl><w:tr>{}{}</w:tr><w:tr>{}{}{}</w:tr></w:tbl>",
        cell(&plain("wide"), r#"<w:gridSpan w:val="2"/>"#),
        cell(&plain("C"), ""),
        cell(&plain("a"), ""),
        cell(&plain("b"), ""),
        cell(&nested, ""),
    );
    let (md, stderr) = convert("tables", &body, &[]);
    let rows: Vec<Vec<&str>> = md
        .lines()
        .map(|line| line.split('|').map(str::trim).collect())
        .collect();
    assert_eq!(rows[0], ["", "wide", "", "C", ""]);
    assert_eq!(rows[2], ["", "a", "b", "in", ""]);
    assert!(stderr.contains("flattened"), "{stderr}");
}

#[test]
fn formatting_and_literal_characters_survive() {
    let body = [
        para(&[run("bold ", "<w:b/>"), run("next", "")].concat()),
        para(&run(
            "off",
            r#"<w:b w:val="0"/><w:i w:val="false"/><w:strike w:val="0"/>"#,
        )),
        plain("a *literal* &lt;tag&gt; snake_case"),
        plain("# no heading"),
        plain("1. no list"),
        para("<w:r><w:t>one</w:t><w:br/><w:t>two</w:t></w:r>"),
    ]
    .concat();
    let (md, _) = convert("format", &body, &[]);
    assert_eq!(
        md,
        "**bold** next\n\noff\n\na \\*literal\\* \\<tag> snake_case\n\n\\# no heading\n\n1\\. no list\n\none\\\ntwo\n"
    );
}

#[test]
fn adjacent_code_paragraphs_share_one_fence() {
    let code = |text: &str| para(&run(text, r#"<w:rFonts w:ascii="Consolas"/>"#));
    let mut body = code("def f():");
    let _ = write!(body, "{}{}", code("    return 1"), para(&run(" ", "")));
    let (md, _) = convert("code", &body, &[]);
    assert_eq!(md, "```\ndef f():\n    return 1\n```\n");
}

#[test]
fn links_with_spaces_and_missing_images() {
    let rels = r#"<Relationships><Relationship Id="h" Target="https://x.test/a (b)" TargetMode="External"/><Relationship Id="i" Target="media/none.png"/></Relationships>"#;
    let body = para(
        r#"<w:hyperlink r:id="h"><w:r><w:rPr><w:u w:val="single"/></w:rPr><w:t>link</w:t></w:r></w:hyperlink><w:r><w:pict><v:imagedata xmlns:v="urn:schemas-microsoft-com:vml" r:id="i"/></w:pict></w:r>"#,
    );
    let (md, stderr) = convert(
        "links",
        &body,
        &[("word/_rels/document.xml.rels", rels.to_string())],
    );
    assert_eq!(md, "[link](<https://x.test/a (b)>)\n");
    assert!(stderr.contains("image is missing"), "{stderr}");
}

#[test]
fn empty_document_is_reported() {
    let (md, stderr) = convert("nothing", "", &[]);
    assert_eq!(md, "");
    assert!(stderr.contains("no text or images"), "{stderr}");
}

#[test]
fn form_fields_are_reported() {
    let body = para(r#"<w:r><w:fldChar w:fldCharType="begin"><w:ffData/></w:fldChar></w:r>"#);
    let (_, stderr) = convert("form", &body, &[]);
    assert!(stderr.contains("form fields"), "{stderr}");
}

#[test]
fn deep_styles_part_does_not_crash() {
    let styles = "<a>".repeat(100_000) + &"</a>".repeat(100_000);
    let (md, _) = convert("deep_styles", &plain("ok"), &[("word/styles.xml", styles)]);
    assert_eq!(md, "ok\n");
}

#[test]
fn an_image_used_twice_is_written_once() {
    let rels = r#"<Relationships><Relationship Id="i" Target="media/a.png"/></Relationships>"#;
    let image = r#"<w:r><w:pict><v:imagedata xmlns:v="urn:schemas-microsoft-com:vml" r:id="i"/></w:pict></w:r>"#;
    let (md, _) = convert(
        "twice",
        &para(&image.repeat(2)),
        &[
            ("word/_rels/document.xml.rels", rels.to_string()),
            ("word/media/a.png", "bytes".to_string()),
        ],
    );
    assert_eq!(md, "![image](assets/a.png)\n\n![image](assets/a.png)\n");
}

#[test]
fn nested_text_boxes_appear_once() {
    let mut inner = plain("X");
    for _ in 0..30 {
        inner = para(&format!(
            "<w:r><w:pict><w:txbxContent>{inner}</w:txbxContent></w:pict></w:r>"
        ));
    }
    let (md, _) = convert("nested_boxes", &inner, &[]);
    assert_eq!(md, "X\n");
}

#[test]
fn ruby_text_and_strict_equations_are_kept() {
    let ruby = para(&format!(
        "<w:r><w:ruby><w:rt>{}</w:rt><w:rubyBase>{}</w:rubyBase></w:ruby></w:r>",
        run("kana", ""),
        run("base", "")
    ));
    let math = r#"<w:p><n:oMath xmlns:n="http://purl.oclc.org/ooxml/officeDocument/math"><n:r><n:t>E=mc2</n:t></n:r></n:oMath></w:p>"#;
    let (md, _) = convert("ruby", &(ruby + math), &[]);
    assert_eq!(md, "base (kana)\n\nE=mc2\n");
}

#[test]
fn empty_and_image_only_items_keep_the_count() {
    let numbering = format!(
        r#"<w:numbering {NS}><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="decimal"/></w:lvl></w:abstractNum><w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num></w:numbering>"#
    );
    let rels = r#"<Relationships><Relationship Id="i" Target="media/a.png"/></Relationships>"#;
    let picture = item("", 1, 0).replace(
        "</w:p>",
        r#"<w:r><w:pict><v:imagedata xmlns:v="urn:schemas-microsoft-com:vml" r:id="i"/></w:pict></w:r></w:p>"#,
    );
    let body = [item("one", 1, 0), picture, item("three", 1, 0)].concat();
    let (md, _) = convert(
        "image_item",
        &body,
        &[
            ("word/numbering.xml", numbering),
            ("word/_rels/document.xml.rels", rels.to_string()),
            ("word/media/a.png", "bytes".to_string()),
        ],
    );
    assert_eq!(md, "1. one\n2. ![image](assets/a.png)\n3. three\n");
}

#[test]
fn text_that_looks_like_markdown_stays_text() {
    let body = [
        plain("[x]: y"),
        plain("~~~"),
        plain("&amp;copy;"),
        para("<w:r><w:t>1.</w:t><w:tab/><w:t>first</w:t></w:r>"),
        para(&[run("Note:", "<w:b/>"), run("text", "")].concat()),
    ]
    .concat();
    let (md, _) = convert("lookalikes", &body, &[]);
    assert_eq!(
        md,
        "[x\\]: y\n\n\\~~~\n\n\\&copy;\n\n1\\.\tfirst\n\n<strong>Note:</strong>text\n"
    );
}

fn zipped(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body) in entries {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

/// Convert a document that embeds one file as an OLE object.
fn convert_embedded(name: &str, file: &str, data: &[u8]) -> (String, String) {
    let object = r#"<w:r><w:object><OLEObject r:id="o"/></w:object></w:r>"#;
    convert_embedded_in(name, file, data, &para(&(run("before", "") + object)))
}

fn convert_embedded_in(name: &str, file: &str, data: &[u8], body: &str) -> (String, String) {
    let rels = format!(
        r#"<Relationships><Relationship Id="o" Target="embeddings/{file}"/></Relationships>"#
    );
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut zip = zip::ZipWriter::new(std::fs::File::create(dir.join("in.docx")).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    let document = format!("<w:document {NS}><w:body>{body}</w:body></w:document>");
    for (part, bytes) in [
        ("word/document.xml".to_string(), document.as_bytes()),
        ("word/_rels/document.xml.rels".to_string(), rels.as_bytes()),
        (format!("word/embeddings/{file}"), data),
    ] {
        zip.start_file(part, options).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_docx-to-md"))
        .arg(dir.join("in.docx"))
        .arg("-o")
        .arg(dir.join("out"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(result.status.success(), "{stderr}");
    (
        std::fs::read_to_string(dir.join("out/document.md")).unwrap(),
        stderr,
    )
}

fn workbook(cells: &str) -> Vec<u8> {
    workbook_with(cells, "comments1.xml", "<calcChain/>")
}

fn workbook_with(cells: &str, comments: &str, calc_chain: &str) -> Vec<u8> {
    let main = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    let r = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    let sheet = format!(
        r#"<worksheet xmlns="{main}" xmlns:r="{r}"><sheetData>{cells}</sheetData><hyperlinks><hyperlink ref="B2" r:id="l"/></hyperlinks></worksheet>"#
    );
    let book = format!(
        r#"<workbook xmlns="{main}" xmlns:r="{r}"><sheets><sheet name="Budget" sheetId="1" r:id="s"/></sheets></workbook>"#
    );
    let sheet_rels = format!(
        r#"<Relationships><Relationship Id="l" Target="https://x.test/comments"/><Relationship Id="c" Target="../{comments}"/></Relationships>"#
    );
    zipped(&[
        ("xl/workbook.xml", &book),
        (
            "xl/_rels/workbook.xml.rels",
            r#"<Relationships><Relationship Id="s" Type="http://x/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
        ),
        ("xl/worksheets/sheet1.xml", &sheet),
        ("xl/worksheets/_rels/sheet1.xml.rels", &sheet_rels),
        (
            &format!("xl/{comments}"),
            r#"<comments><commentList><comment ref="B2"><text><t>why</t></text></comment></commentList></comments>"#,
        ),
        ("xl/calcChain.xml", calc_chain),
    ])
}

fn text_cell(at: &str, text: &str) -> String {
    format!(r#"<c r="{at}" t="inlineStr"><is><t>{text}</t></is></c>"#)
}

#[test]
fn embedded_sheet_keeps_its_links_and_comments() {
    let cells = format!(
        r#"<row r="2">{}{}</row><row r="3">{}{}</row>"#,
        text_cell("B2", "site"),
        text_cell("C2", "b"),
        text_cell("B3", "c"),
        text_cell("C3", "d")
    );
    // The formula list covers all sheets, so its rectangle is not the size of a sheet.
    let calc_chain = r#"<calcChain><c r="A1048576"/><c r="XFD1"/></calcChain>"#;
    for comments in ["comments1.xml", "comments/comment1.xml"] {
        let data = workbook_with(&cells, comments, calc_chain);
        let (md, stderr) = convert_embedded("sheet_links", "a.xlsx", &data);
        assert!(
            md.contains("[site](https://x.test/comments) *(Note: why)*"),
            "{comments}: {md}{stderr}"
        );
    }
}

#[test]
fn a_sheet_in_a_list_item_stays_a_table() {
    let cells = format!(
        r#"<row r="2">{}{}</row><row r="3">{}{}</row>"#,
        text_cell("B2", "a"),
        text_cell("C2", "b"),
        text_cell("B3", "c"),
        text_cell("C3", "d")
    );
    let object = r#"<w:r><w:object><OLEObject r:id="o"/></w:object></w:r>"#;
    let body = item("", 1, 0).replace("</w:p>", &format!("{object}</w:p>"));
    let (md, _) = convert_embedded_in("sheet_item", "a.xlsx", &workbook(&cells), &body);
    assert!(md.starts_with('|'), "{md}");
    assert!(!md.contains("|\\\n"), "{md}");
}

#[test]
fn huge_sheet_and_bad_pdf_are_skipped_with_a_warning() {
    let cells = format!(
        r#"<row r="1">{}</row><row r="1048576">{}</row>"#,
        text_cell("A1", "a"),
        text_cell("XFD1048576", "z")
    );
    let pdf = b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF";
    let large = " ".repeat(33 * 1024 * 1024);
    // The undeclared prefix stops the strict XML reader, but not the spreadsheet reader.
    let damaged = format!(
        r#"<row r="1">{}</row><row r="1000001">{}</row><x:y/>"#,
        text_cell("A1", "a"),
        text_cell("B1000001", "z")
    );
    for (name, file, data) in [
        ("huge_sheet", "a.xlsx", workbook(&cells)),
        ("damaged_sheet", "a.xlsx", workbook(&damaged)),
        (
            "large_entry",
            "a.xlsx",
            zipped(&[("xl/comments1.xml", &large)]),
        ),
        ("bad_pdf", "a.pdf", pdf.to_vec()),
    ] {
        let (md, stderr) = convert_embedded(name, file, &data);
        assert_eq!(md, "before\n", "{name}");
        assert!(stderr.contains("not converted"), "{name}: {stderr}");
    }
}

#[test]
fn damaged_footnotes_give_a_warning_not_a_failure() {
    let body = para(&(run("text", "") + r#"<w:r><w:footnoteReference w:id="2"/></w:r>"#));
    let (md, stderr) = convert(
        "bad_notes",
        &body,
        &[("word/footnotes.xml", "<broken".to_string())],
    );
    assert_eq!(md, "text[^2]\n");
    assert!(stderr.contains("is damaged"), "{stderr}");
}

#[test]
fn damaged_footnote_links_give_a_warning_not_a_failure() {
    let body = para(&(run("text", "") + r#"<w:r><w:footnoteReference w:id="2"/></w:r>"#));
    let notes = format!(
        r#"<w:footnotes {NS}><w:footnote w:id="2">{}</w:footnote></w:footnotes>"#,
        plain("NOTE")
    );
    let (md, stderr) = convert(
        "bad_note_links",
        &body,
        &[
            ("word/footnotes.xml", notes),
            ("word/_rels/footnotes.xml.rels", "<broken".to_string()),
        ],
    );
    assert_eq!(md, "text[^2]\n\n[^2]: NOTE\n");
    assert!(stderr.contains("are damaged"), "{stderr}");
}
