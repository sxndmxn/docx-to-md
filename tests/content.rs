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
