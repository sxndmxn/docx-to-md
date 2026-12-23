use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::Context;

/// The largest size of one unpacked archive entry. It stops zip bombs.
const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;

/// The first bytes of an OLE file: a password-protected .docx or an old .doc.
const OLE_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// Strict Open XML namespaces and their usual (transitional) equivalents.
const STRICT_NAMESPACES: [(&str, &str); 4] = [
    (
        "http://purl.oclc.org/ooxml/wordprocessingml/main",
        "http://schemas.openxmlformats.org/wordprocessingml/2006/main",
    ),
    (
        "http://purl.oclc.org/ooxml/officeDocument/relationships",
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships",
    ),
    (
        "http://purl.oclc.org/ooxml/drawingml/wordprocessingDrawing",
        "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing",
    ),
    (
        "http://purl.oclc.org/ooxml/drawingml/main",
        "http://schemas.openxmlformats.org/drawingml/2006/main",
    ),
];

/// A parsed relationship from `document.xml.rels`
#[derive(Debug, Clone)]
pub struct Relationship {
    pub target: String,
}

/// Represents an opened .docx archive with parsed relationships
pub struct DocxArchive {
    data: Vec<u8>,
    pub relationships: HashMap<String, Relationship>,
    /// Maps (numId, ilvl) → true if bullet (unordered), false if ordered
    pub numbering_formats: HashMap<(i64, i64), bool>,
    file_list: Vec<String>,
    /// Archive path of the main document, usually `word/document.xml`
    pub document_path: String,
}

/// Read all of `reader`, but fail if it holds more than `max` bytes.
fn read_limited(reader: impl Read, max: u64, name: &str) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader.take(max + 1).read_to_end(&mut buf)?;
    anyhow::ensure!(
        buf.len() as u64 <= max,
        "Archive entry is too large (more than {max} bytes unpacked): {name}"
    );
    Ok(buf)
}

/// Join a relationship target to the folder of its source part.
fn join_part(base_dir: &str, target: &str) -> String {
    let (base, rest) = target
        .strip_prefix('/')
        .map_or((base_dir, target), |absolute| ("", absolute));
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(rest.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

impl DocxArchive {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let data = std::fs::read(path)
            .with_context(|| format!("Failed to read docx file: {}", path.display()))?;

        anyhow::ensure!(!data.is_empty(), "The file is empty: {}", path.display());
        anyhow::ensure!(
            !data.starts_with(&OLE_MAGIC),
            "The file is password-protected, or it is an old Word 97-2003 .doc file. \
             Remove the password or save it as .docx, then try again: {}",
            path.display()
        );

        let file_list = {
            let cursor = std::io::Cursor::new(&data);
            let archive = zip::ZipArchive::new(cursor).with_context(|| {
                format!("Not a .docx file, or the file is damaged: {}", path.display())
            })?;
            (0..archive.len())
                .filter_map(|i| archive.name_for_index(i).map(String::from))
                .collect::<Vec<_>>()
        };

        let mut docx = Self {
            data,
            relationships: HashMap::new(),
            numbering_formats: HashMap::new(),
            file_list,
            document_path: "word/document.xml".to_string(),
        };

        if let Some(main) = docx.find_main_document()? {
            docx.document_path = main;
        }
        anyhow::ensure!(
            docx.has_file(&docx.document_path),
            "Not a Word document (no {} inside): {}",
            docx.document_path,
            path.display()
        );
        docx.relationships = docx.parse_relationships()?;
        docx.numbering_formats = docx.parse_numbering();

        Ok(docx)
    }

    /// Read a file from the archive by its path
    pub fn read_file(&self, name: &str) -> anyhow::Result<Vec<u8>> {
        let cursor = std::io::Cursor::new(&self.data);
        let mut archive = zip::ZipArchive::new(cursor).context("Failed to open ZIP archive")?;
        let file = archive
            .by_name(name)
            .with_context(|| format!("File not found in archive: {name}"))?;
        read_limited(file, MAX_ENTRY_BYTES, name)
    }

    /// Read a file as UTF-8 string
    pub fn read_file_string(&self, name: &str) -> anyhow::Result<String> {
        let bytes = self.read_file(name)?;
        String::from_utf8(bytes).with_context(|| format!("File is not valid UTF-8: {name}"))
    }

    /// Read an XML part. Strict Open XML namespaces become the usual ones.
    pub fn read_xml(&self, name: &str) -> anyhow::Result<String> {
        let mut xml = self.read_file_string(name)?;
        if xml.contains("http://purl.oclc.org/ooxml/") {
            for (strict, usual) in STRICT_NAMESPACES {
                xml = xml.replace(strict, usual);
            }
        }
        Ok(xml)
    }

    /// Check if a file exists in the archive
    pub fn has_file(&self, name: &str) -> bool {
        self.file_list.iter().any(|f| f == name)
    }

    /// The folder of the main document, usually `word`.
    fn base_dir(&self) -> &str {
        self.document_path.rsplit_once('/').map_or("", |(dir, _)| dir)
    }

    /// The archive path of a part that sits next to the main document.
    pub fn sibling(&self, name: &str) -> String {
        join_part(self.base_dir(), name)
    }

    /// Get the archive path for a relationship ID
    pub fn resolve_relationship(&self, rel_id: &str) -> Option<PathBuf> {
        self.relationships
            .get(rel_id)
            .map(|rel| PathBuf::from(self.sibling(&rel.target)))
    }

    /// Find the main document through the package relationships.
    fn find_main_document(&self) -> anyhow::Result<Option<String>> {
        if !self.has_file("_rels/.rels") {
            return Ok(None);
        }
        let xml = self.read_xml("_rels/.rels")?;
        let doc = roxmltree::Document::parse(&xml).context("Failed to parse _rels/.rels")?;
        Ok(doc
            .descendants()
            .find(|n| {
                n.attribute("Type")
                    .is_some_and(|t| t.ends_with("/officeDocument"))
            })
            .and_then(|n| n.attribute("Target"))
            .map(|target| join_part("", target)))
    }

    /// Parse `word/numbering.xml` to build a map of (numId, ilvl) → `is_bullet`.
    fn parse_numbering(&self) -> HashMap<(i64, i64), bool> {
        let ns_w = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

        let Ok(xml) = self.read_xml(&self.sibling("numbering.xml")) else {
            return HashMap::new();
        };

        let Ok(doc) = roxmltree::Document::parse(&xml) else {
            return HashMap::new();
        };

        // Step 1: parse abstractNum definitions → abstractNumId -> [(ilvl, is_bullet)]
        let mut abstract_defs: HashMap<i64, Vec<(i64, bool)>> = HashMap::new();

        for node in doc.descendants() {
            if node.has_tag_name((ns_w, "abstractNum")) {
                let Some(id) = node
                    .attribute((ns_w, "abstractNumId"))
                    .and_then(|v| v.parse::<i64>().ok())
                else {
                    continue;
                };

                let mut levels = Vec::new();
                for lvl in node.children() {
                    if !lvl.has_tag_name((ns_w, "lvl")) {
                        continue;
                    }
                    let Some(ilvl) = lvl
                        .attribute((ns_w, "ilvl"))
                        .and_then(|v| v.parse::<i64>().ok())
                    else {
                        continue;
                    };
                    let num_fmt = lvl
                        .children()
                        .find(|n| n.has_tag_name((ns_w, "numFmt")))
                        .and_then(|n| n.attribute((ns_w, "val")))
                        .unwrap_or("");
                    levels.push((ilvl, num_fmt == "bullet"));
                }
                abstract_defs.insert(id, levels);
            }
        }

        // Step 2: map numId → abstractNumId, then flatten into (numId, ilvl) → is_bullet
        let mut result = HashMap::new();
        for node in doc.descendants() {
            if node.has_tag_name((ns_w, "num")) {
                let Some(num_id) = node
                    .attribute((ns_w, "numId"))
                    .and_then(|v| v.parse::<i64>().ok())
                else {
                    continue;
                };
                let Some(abstract_id) = node
                    .children()
                    .find(|n| n.has_tag_name((ns_w, "abstractNumId")))
                    .and_then(|n| n.attribute((ns_w, "val")))
                    .and_then(|v| v.parse::<i64>().ok())
                else {
                    continue;
                };

                if let Some(levels) = abstract_defs.get(&abstract_id) {
                    for &(ilvl, is_bullet) in levels {
                        result.insert((num_id, ilvl), is_bullet);
                    }
                }
            }
        }

        result
    }

    fn parse_relationships(&self) -> anyhow::Result<HashMap<String, Relationship>> {
        let file_name = self.document_path.rsplit('/').next().unwrap_or_default();
        let rels_path = self.sibling(&format!("_rels/{file_name}.rels"));
        let mut rels_map = HashMap::new();

        if !self.has_file(&rels_path) {
            return Ok(rels_map);
        }

        let xml = self.read_xml(&rels_path)?;
        let doc = roxmltree::Document::parse(&xml)
            .with_context(|| format!("Failed to parse {rels_path}"))?;

        for node in doc.descendants() {
            if node.tag_name().name() == "Relationship"
                && let (Some(id), Some(target)) = (node.attribute("Id"), node.attribute("Target"))
            {
                rels_map.insert(
                    id.to_string(),
                    Relationship {
                        target: target.to_string(),
                    },
                );
            }
        }

        Ok(rels_map)
    }
}

#[cfg(test)]
mod tests {
    use super::{join_part, read_limited};

    #[test]
    fn entry_over_the_limit_is_an_error() {
        assert!(read_limited(&[0u8; 11][..], 10, "x").is_err());
        assert_eq!(read_limited(&[0u8; 10][..], 10, "x").map(|b| b.len()).ok(), Some(10));
    }

    #[test]
    fn relationship_targets_resolve_inside_the_archive() {
        assert_eq!(join_part("word", "media/a.png"), "word/media/a.png");
        assert_eq!(join_part("word", "/media/a.png"), "media/a.png");
        assert_eq!(join_part("word", "../media/a.png"), "media/a.png");
        assert_eq!(join_part("word", "../../../a.png"), "a.png");
    }
}
