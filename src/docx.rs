use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use anyhow::Context;

/// The largest size of one unpacked archive entry. It stops zip bombs.
const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;

/// Deeper XML than this is not a real document. The limit protects the stack.
const MAX_DEPTH: usize = 256;

/// The largest XML tree. A small file can unpack to very many empty elements.
const MAX_NODES: u32 = 10_000_000;

/// The first bytes of an OLE file: a password-protected .docx or an old .doc.
const OLE_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// Strict Open XML namespaces and their usual (transitional) equivalents.
const STRICT_NAMESPACES: [(&str, &str); 5] = [
    (
        "http://purl.oclc.org/ooxml/officeDocument/math",
        "http://schemas.openxmlformats.org/officeDocument/2006/math",
    ),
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
    pub external: bool,
}

/// One level of a Word list
#[derive(Debug, Clone)]
pub struct ListLevel {
    /// `numFmt`, for example `bullet`, `decimal` or `none`
    pub format: String,
    pub start: u64,
    /// Lists with the same abstract ID continue one count
    pub abstract_id: i64,
    /// A new start value that applies when this list first appears
    pub restart: Option<u64>,
}

/// The parts of a paragraph style that change the Markdown
#[derive(Debug, Clone, Default)]
pub struct Style {
    pub heading: Option<usize>,
    /// (numId, ilvl) when the style itself makes a list
    pub numbering: Option<(i64, i64)>,
}

/// Represents an opened .docx archive with parsed relationships
pub struct DocxArchive {
    data: Vec<u8>,
    pub relationships: HashMap<String, Relationship>,
    /// Maps (numId, ilvl) → the list level definition
    pub numbering: HashMap<(i64, i64), ListLevel>,
    /// Maps a paragraph style ID → what the style means for Markdown
    pub styles: HashMap<String, Style>,
    file_list: Vec<String>,
    /// Archive path of the main document, usually `word/document.xml`
    pub document_path: String,
}

/// Read all of `reader`, but fail if it holds more than `max` bytes.
pub fn read_limited(reader: impl Read, max: u64, name: &str) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader.take(max + 1).read_to_end(&mut buf)?;
    anyhow::ensure!(
        buf.len() as u64 <= max,
        "Archive entry is too large (more than {max} bytes unpacked): {name}"
    );
    Ok(buf)
}

/// Parse XML after a check of its depth.
pub fn parse_xml(xml: &str) -> anyhow::Result<roxmltree::Document<'_>> {
    anyhow::ensure!(depth_is_safe(xml), "The XML is nested too deeply");
    let options = roxmltree::ParsingOptions {
        nodes_limit: MAX_NODES,
        ..roxmltree::ParsingOptions::default()
    };
    Ok(roxmltree::Document::parse_with_options(xml, options)?)
}

/// Count open elements. Comments, CDATA and quoted values can hold `<`, `>` and `/`.
fn depth_is_safe(xml: &str) -> bool {
    let mut depth = 0usize;
    let mut rest = xml;
    while let Some(start) = rest.find('<') {
        rest = &rest[start..];
        let skip_to = [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?", "?>")]
            .iter()
            .find(|(open, _)| rest.starts_with(open));
        if let Some((open, close)) = skip_to {
            let Some(end) = rest[open.len()..].find(close) else {
                break;
            };
            rest = &rest[open.len() + end + close.len()..];
            continue;
        }

        let mut quote = None;
        let mut previous = '<';
        let mut end = rest.len();
        for (i, c) in rest.char_indices().skip(1) {
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                }
            } else if c == '"' || c == '\'' {
                quote = Some(c);
            } else if c == '>' {
                end = i + 1;
                break;
            }
            previous = c;
        }

        if rest.starts_with("</") {
            depth = depth.saturating_sub(1);
        } else if !rest.starts_with("<!") && previous != '/' {
            depth += 1;
            if depth > MAX_DEPTH {
                return false;
            }
        }
        rest = &rest[end..];
    }
    true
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
                format!(
                    "Not a .docx file, or the file is damaged: {}",
                    path.display()
                )
            })?;
            (0..archive.len())
                .filter_map(|i| archive.name_for_index(i).map(String::from))
                .collect::<Vec<_>>()
        };

        let mut docx = Self {
            data,
            relationships: HashMap::new(),
            numbering: HashMap::new(),
            styles: HashMap::new(),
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
        docx.relationships = docx.relationships_of(&docx.document_path)?;
        docx.numbering = docx.parse_numbering();
        docx.styles = docx.parse_styles();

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
        self.document_path
            .rsplit_once('/')
            .map_or("", |(dir, _)| dir)
    }

    /// The archive path of a part that sits next to the main document.
    pub fn sibling(&self, name: &str) -> String {
        join_part(self.base_dir(), name)
    }

    /// Find the main document through the package relationships.
    fn find_main_document(&self) -> anyhow::Result<Option<String>> {
        if !self.has_file("_rels/.rels") {
            return Ok(None);
        }
        let xml = self.read_xml("_rels/.rels")?;
        let doc = parse_xml(&xml).context("Failed to parse _rels/.rels")?;
        Ok(doc
            .descendants()
            .find(|n| {
                n.attribute("Type")
                    .is_some_and(|t| t.ends_with("/officeDocument"))
            })
            .and_then(|n| n.attribute("Target"))
            .map(|target| join_part("", target)))
    }

    /// Parse `numbering.xml` to build a map of (numId, ilvl) → list level.
    fn parse_numbering(&self) -> HashMap<(i64, i64), ListLevel> {
        let mut result = HashMap::new();
        let Ok(xml) = self.read_xml(&self.sibling("numbering.xml")) else {
            return result;
        };
        let Ok(doc) = parse_xml(&xml) else {
            return result;
        };

        // abstractNumId → [(ilvl, format, start)]
        let mut abstract_defs: HashMap<i64, Vec<(i64, String, u64)>> = HashMap::new();
        for node in doc.descendants().filter(|n| is_w(n, "abstractNum")) {
            let Some(id) = w_number(&node, "abstractNumId") else {
                continue;
            };
            let levels = node
                .children()
                .filter(|n| is_w(n, "lvl"))
                .filter_map(|lvl| {
                    Some((
                        w_number(&lvl, "ilvl")?,
                        child_val(&lvl, "numFmt").unwrap_or_default().to_string(),
                        child_val(&lvl, "start")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(1),
                    ))
                })
                .collect();
            abstract_defs.insert(id, levels);
        }

        for node in doc.descendants().filter(|n| is_w(n, "num")) {
            let Some(num_id) = w_number(&node, "numId") else {
                continue;
            };
            let Some(abstract_id) =
                child_val(&node, "abstractNumId").and_then(|v| v.parse::<i64>().ok())
            else {
                continue;
            };
            let Some(levels) = abstract_defs.get(&abstract_id) else {
                continue;
            };
            for (ilvl, format, start) in levels {
                let restart = node
                    .children()
                    .find(|n| is_w(n, "lvlOverride") && w_number(n, "ilvl") == Some(*ilvl))
                    .and_then(|n| child_val(&n, "startOverride"))
                    .and_then(|v| v.parse().ok());
                result.insert(
                    (num_id, *ilvl),
                    ListLevel {
                        format: format.clone(),
                        start: *start,
                        abstract_id,
                        restart,
                    },
                );
            }
        }

        result
    }

    /// Parse `styles.xml`. A style takes values from the style it is based on.
    fn parse_styles(&self) -> HashMap<String, Style> {
        let mut result = HashMap::new();
        let Ok(xml) = self.read_xml(&self.sibling("styles.xml")) else {
            return result;
        };
        let Ok(doc) = parse_xml(&xml) else {
            return result;
        };

        let nodes: HashMap<&str, roxmltree::Node> = doc
            .descendants()
            .filter(|n| is_w(n, "style"))
            .filter_map(|n| Some((n.attribute((NS_W, "styleId"))?, n)))
            .collect();

        for (&id, &node) in &nodes {
            let mut style = Style::default();
            let mut current = Some(node);
            // The limit stops a loop of styles that are based on each other.
            for _ in 0..20 {
                let Some(node) = current else { break };
                let p_pr = node.children().find(|n| is_w(n, "pPr"));
                if style.heading.is_none() {
                    style.heading = p_pr
                        .and_then(|pr| child_val(&pr, "outlineLvl"))
                        .and_then(|v| v.parse::<usize>().ok())
                        .filter(|level| *level < 9)
                        .map(|level| level + 1)
                        .or_else(|| {
                            child_val(&node, "name")?
                                .to_lowercase()
                                .strip_prefix("heading ")?
                                .parse()
                                .ok()
                        });
                }
                if style.numbering.is_none() {
                    style.numbering = p_pr
                        .and_then(|pr| pr.children().find(|n| is_w(n, "numPr")))
                        .and_then(|num| {
                            Some((
                                child_val(&num, "numId")?.parse().ok()?,
                                child_val(&num, "ilvl")
                                    .and_then(|v| v.parse().ok())
                                    .unwrap_or(0),
                            ))
                        });
                }
                current = child_val(&node, "basedOn").and_then(|base| nodes.get(base).copied());
            }
            result.insert(id.to_string(), style);
        }

        result
    }

    /// Read the relationships of one part, such as the document or footnotes.
    pub fn relationships_of(&self, part: &str) -> anyhow::Result<HashMap<String, Relationship>> {
        let file_name = part.rsplit('/').next().unwrap_or_default();
        let rels_path = self.sibling(&format!("_rels/{file_name}.rels"));
        let mut rels_map = HashMap::new();

        if !self.has_file(&rels_path) {
            return Ok(rels_map);
        }

        let xml = self.read_xml(&rels_path)?;
        let doc = parse_xml(&xml).with_context(|| format!("Failed to parse {rels_path}"))?;

        for node in doc.descendants() {
            if node.tag_name().name() == "Relationship"
                && let (Some(id), Some(target)) = (node.attribute("Id"), node.attribute("Target"))
            {
                rels_map.insert(
                    id.to_string(),
                    Relationship {
                        target: target.to_string(),
                        external: node.attribute("TargetMode") == Some("External"),
                    },
                );
            }
        }

        Ok(rels_map)
    }

    /// The names of all entries in the archive
    pub fn file_names(&self) -> &[String] {
        &self.file_list
    }
}

const NS_W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";

fn is_w(node: &roxmltree::Node, name: &str) -> bool {
    node.has_tag_name((NS_W, name))
}

fn w_number(node: &roxmltree::Node, attribute: &str) -> Option<i64> {
    node.attribute((NS_W, attribute))?.parse().ok()
}

/// The `w:val` of the first child element with this name
fn child_val<'a>(node: &roxmltree::Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|n| is_w(n, name))?
        .attribute((NS_W, "val"))
}

#[cfg(test)]
mod tests {
    use super::{MAX_DEPTH, depth_is_safe, join_part, read_limited};

    #[test]
    fn entry_over_the_limit_is_an_error() {
        assert!(read_limited(&[0u8; 11][..], 10, "x").is_err());
        assert_eq!(
            read_limited(&[0u8; 10][..], 10, "x").map(|b| b.len()).ok(),
            Some(10)
        );
    }

    #[test]
    fn relationship_targets_resolve_inside_the_archive() {
        assert_eq!(join_part("word", "media/a.png"), "word/media/a.png");
        assert_eq!(join_part("word", "/media/a.png"), "media/a.png");
        assert_eq!(join_part("word", "../media/a.png"), "media/a.png");
        assert_eq!(join_part("word", "../../../a.png"), "a.png");
    }

    #[test]
    fn hidden_end_tags_do_not_hide_the_depth() {
        for decoy in ["<!--</z>-->", "<![CDATA[</z>]]>", "<b c=\"/>\"/>"] {
            let deep = format!("<a>{decoy}").repeat(MAX_DEPTH + 1);
            assert!(!depth_is_safe(&deep), "{decoy}");
        }
        assert!(depth_is_safe(&"<a x='/>'></a><b/>".repeat(MAX_DEPTH * 2)));
    }
}
