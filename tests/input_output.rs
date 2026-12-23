//! Regression tests for bad input and output folder behaviour.
#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn work_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn archive(path: &Path, entries: &[(&str, &str)]) {
    let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, body) in entries {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}

fn convert(input: &Path, output: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_docx-to-md"))
        .arg(input)
        .arg("-o")
        .arg(output)
        .output()
        .unwrap()
}

#[test]
fn bad_input_gives_a_clear_error_and_no_output_folder() {
    let dir = work_dir("bad_input");
    let ole: &[u8] = &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0, 0];
    let cases: [(&str, &[u8], &str); 3] = [
        ("empty.docx", b"", "is empty"),
        ("locked.docx", ole, "password-protected"),
        ("garbage.docx", b"not a zip", "damaged"),
    ];
    for (name, bytes, expected) in cases {
        let input = dir.join(name);
        std::fs::write(&input, bytes).unwrap();
        let out = dir.join(format!("out-{name}"));
        let result = convert(&input, &out);
        let message = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{name}: {message}");
        assert!(message.contains(expected), "{name}: {message}");
        assert!(!out.exists(), "{name} left an output folder");
    }
}

#[test]
fn second_run_says_that_it_replaced_the_file() {
    let dir = work_dir("replace");
    let input = dir.join("a.docx");
    let w = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
    let xml = format!(
        r#"<w:document xmlns:w="{w}"><w:body><w:p><w:r><w:t>hi</w:t></w:r></w:p></w:body></w:document>"#
    );
    archive(&input, &[("word/document.xml", &xml)]);
    let out = dir.join("out");
    let first = convert(&input, &out);
    assert!(!String::from_utf8_lossy(&first.stderr).contains("Replaced"));
    let second = convert(&input, &out);
    assert!(String::from_utf8_lossy(&second.stderr).contains("Replaced"));
}

#[test]
fn strict_document_at_another_path_converts_and_keeps_both_images() {
    let dir = work_dir("strict");
    let input = dir.join("a.docx");
    let rels = r#"<Relationships><Relationship Id="m" Type="http://x/officeDocument" Target="/other/main.xml"/></Relationships>"#;
    let part_rels = r#"<Relationships><Relationship Id="a" Target="media/i.png"/><Relationship Id="b" Target="more/i.png"/></Relationships>"#;
    let image = |id: &str| {
        format!(
            r#"<w:r><w:drawing><wp:inline><a:blip r:embed="{id}"/></wp:inline></w:drawing></w:r>"#
        )
    };
    let xml = format!(
        r#"<w:document xmlns:w="http://purl.oclc.org/ooxml/wordprocessingml/main" xmlns:r="http://purl.oclc.org/ooxml/officeDocument/relationships" xmlns:wp="http://purl.oclc.org/ooxml/drawingml/wordprocessingDrawing" xmlns:a="http://purl.oclc.org/ooxml/drawingml/main"><w:body><w:p><w:r><w:t>strict text</w:t></w:r>{}{}</w:p></w:body></w:document>"#,
        image("a"),
        image("b")
    );
    archive(
        &input,
        &[
            ("_rels/.rels", rels),
            ("other/main.xml", &xml),
            ("other/_rels/main.xml.rels", part_rels),
            ("other/media/i.png", "first"),
            ("other/more/i.png", "second"),
        ],
    );
    let out = dir.join("out");
    assert!(convert(&input, &out).status.success());
    let md = std::fs::read_to_string(out.join("document.md")).unwrap();
    assert!(md.contains("strict text"), "{md}");
    assert_eq!(std::fs::read(out.join("assets/i.png")).unwrap(), b"first");
    assert_eq!(
        std::fs::read(out.join("assets/2-i.png")).unwrap(),
        b"second"
    );
}
