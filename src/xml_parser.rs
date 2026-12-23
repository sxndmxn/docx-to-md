use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write;
use std::path::Path;

use anyhow::Context;
use roxmltree::Node;

use crate::docx::{DocxArchive, Relationship, parse_xml};
use crate::embeds;
use crate::markdown;

const NS_W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const NS_WP: &str = "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing";
const NS_A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const NS_V: &str = "urn:schemas-microsoft-com:vml";
const NS_M: &str = "http://schemas.openxmlformats.org/officeDocument/2006/math";
const NS_MC: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";

const TRACKED: &str = "tracked changes: the output is the accepted version, without deleted text";

/// Convert the main document to markdown, resolving all embeds.
/// Also returns warnings about content that the output does not hold.
pub fn convert_document(
    docx: &DocxArchive,
    assets_dir: &Path,
) -> anyhow::Result<(String, Vec<String>)> {
    let xml = docx.read_xml(&docx.document_path)?;
    let doc = parse_xml(&xml).context("Failed to parse document.xml")?;

    let mut ctx = ConversionContext {
        docx,
        assets_dir,
        assets: embeds::Assets::default(),
        rels: docx.relationships.clone(),
        counters: HashMap::new(),
        restarted: HashSet::new(),
        notes: Vec::new(),
        warnings: BTreeSet::new(),
    };

    let body = doc
        .descendants()
        .find(|n| n.has_tag_name((NS_W, "body")))
        .context("No w:body element found in document.xml")?;

    let mut blocks = Vec::new();
    ctx.blocks(&body, &mut blocks)?;
    ctx.footnotes(&mut blocks)?;
    ctx.report_parts_left_out();

    for path in std::mem::take(&mut ctx.assets.replaced) {
        ctx.warnings
            .insert(format!("replaced an existing file: {path}"));
    }

    let output = render_blocks(&blocks);
    if output.trim().is_empty() {
        ctx.warnings
            .insert("the document has no text or images to convert".to_string());
    }

    Ok((output, ctx.warnings.into_iter().collect()))
}

struct ConversionContext<'a> {
    docx: &'a DocxArchive,
    assets_dir: &'a Path,
    assets: embeds::Assets,
    /// Relationships of the part that is being converted
    rels: HashMap<String, Relationship>,
    /// Maps (abstract list ID, level) → the last number used
    counters: HashMap<(i64, i64), u64>,
    /// (numId, level) pairs whose start override is already applied
    restarted: HashSet<(i64, i64)>,
    /// Referenced footnotes and endnotes in order: (element name, ID)
    notes: Vec<(&'static str, String)>,
    warnings: BTreeSet<String>,
}

/// One block of Markdown
enum Block {
    Text(String),
    /// A list item: nesting level, its number if the list is ordered, and text
    Item(usize, Option<u64>, String),
    /// Lines of code. Adjacent ones share one fence.
    Code(String),
    /// Rows of cell text
    Table(Vec<Vec<String>>),
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
struct RunFormat {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    code: bool,
}

enum ParagraphPart {
    Run { text: String, format: RunFormat },
    Preformatted(String),
}

impl ConversionContext<'_> {
    fn warn(&mut self, message: &str) {
        self.warnings.insert(message.to_string());
    }

    /// Convert the block-level children of a body, cell, text box or note.
    fn blocks(&mut self, container: &Node, out: &mut Vec<Block>) -> anyhow::Result<()> {
        for child in content_children(container) {
            if child.has_tag_name((NS_W, "p")) {
                self.paragraph(&child, out)?;
            } else if child.has_tag_name((NS_W, "tbl")) {
                self.table(&child, out)?;
            } else if child.has_tag_name((NS_M, "oMathPara")) || child.has_tag_name((NS_M, "oMath"))
            {
                out.push(Block::Text(self.math(&child)));
            } else if is_removed(&child) {
                self.warn(TRACKED);
            } else if child.has_tag_name((NS_W, "altChunk")) {
                self.warn("an imported part (w:altChunk) is not converted");
            } else if child
                .descendants()
                .any(|n| n.has_tag_name((NS_V, "imagedata")) || n.has_tag_name((NS_A, "blip")))
            {
                let name = child.tag_name().name();
                self.warnings
                    .insert(format!("an image inside a <{name}> element is left out"));
            } else if has_text(&child) {
                let name = child.tag_name().name();
                self.warnings
                    .insert(format!("text inside a <{name}> element is not converted"));
            }
        }
        Ok(())
    }

    fn paragraph(&mut self, node: &Node, out: &mut Vec<Block>) -> anyhow::Result<()> {
        let p_pr = node.children().find(|n| n.has_tag_name((NS_W, "pPr")));
        let style_id = p_pr.as_ref().and_then(|pr| child_val(pr, "pStyle"));

        let mut parts = Vec::new();
        let mut text_boxes = Vec::new();
        self.inline(node, &mut parts, &mut text_boxes)?;
        let mut images = self.embeds(node)?;

        let code_style = style_id.is_some_and(|s| {
            let s = s.to_lowercase();
            s.contains("sourcecode") || s.contains("codeblock") || s == "code"
        });
        let has_runs = parts.iter().any(|p| matches!(p, ParagraphPart::Run { .. }));
        let all_code = has_runs
            && parts.iter().all(|p| {
                matches!(p, ParagraphPart::Run { text, format } if format.code || text.trim().is_empty())
            })
            && parts.iter().any(|p| {
                matches!(p, ParagraphPart::Run { text, format } if format.code && !text.trim().is_empty())
            });

        let heading = self.heading_level(p_pr.as_ref(), style_id);

        if heading.is_none() && (code_style && has_runs || all_code) {
            let code = parts
                .iter()
                .map(|p| match p {
                    ParagraphPart::Run { text, .. } => text.as_str(),
                    ParagraphPart::Preformatted(s) => s.as_str(),
                })
                .collect();
            out.push(Block::Code(code));
        } else {
            let text = render_parts(&merge_adjacent_runs(parts));
            let mut text = text.trim_matches(['\n', ' ']).to_string();
            let is_item =
                p_pr.is_some_and(|pr| pr.children().any(|n| n.has_tag_name((NS_W, "numPr"))));
            // A list item that holds only an image keeps its number.
            // An embedded table or file does not fit on the line of an item.
            let only_images = !images.is_empty() && images.iter().all(|i| i.starts_with("!["));
            if text.is_empty() && is_item && only_images {
                text = images.join(" ");
                images.clear();
            }
            if !text.is_empty() {
                out.push(self.text_block(p_pr.as_ref(), style_id, heading, &text));
            } else if is_item {
                // Word numbers an empty item too. Count it.
                self.list_marker(p_pr.as_ref(), style_id);
            }
        }

        if !images.is_empty() {
            out.push(Block::Text(images.join("\n\n")));
        }
        for text_box in text_boxes {
            self.blocks(&text_box, out)?;
        }
        Ok(())
    }

    /// Make a heading, list item or plain paragraph from the text of a paragraph.
    fn text_block(
        &mut self,
        p_pr: Option<&Node>,
        style_id: Option<&str>,
        heading: Option<usize>,
        text: &str,
    ) -> Block {
        let list = self.list_marker(p_pr, style_id);
        if let Some(level) = heading {
            // Keep the number of a numbered heading. A bullet adds nothing.
            let number = list
                .filter(|(marker, _)| marker != "-")
                .map_or_else(String::new, |(marker, _)| format!("{marker} "));
            let prefix = "#".repeat(level.clamp(1, 6));
            return Block::Text(format!("{prefix} {number}{}", text.replace('\n', " ")));
        }
        // A backslash at the end of a line is a Markdown line break.
        let text = text.lines().map(escape_line_start).collect::<Vec<_>>();
        match list {
            Some((marker, level)) => {
                let number = marker.strip_suffix('.').and_then(|n| n.parse().ok());
                Block::Item(level, number, format!("{marker} {}", text.join("\\\n")))
            }
            None => Block::Text(text.join("\\\n")),
        }
    }

    fn heading_level(&self, p_pr: Option<&Node>, style_id: Option<&str>) -> Option<usize> {
        let direct = p_pr
            .and_then(|pr| child_val(pr, "outlineLvl"))
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|level| *level < 9)
            .map(|level| level + 1);
        direct
            .or_else(|| self.docx.styles.get(style_id?)?.heading)
            .or_else(|| heading_from_style_id(style_id?))
    }

    /// The list marker and level of a paragraph, if it is a list item.
    fn list_marker(
        &mut self,
        p_pr: Option<&Node>,
        style_id: Option<&str>,
    ) -> Option<(String, usize)> {
        let num_pr = p_pr.and_then(|pr| pr.children().find(|n| n.has_tag_name((NS_W, "numPr"))));
        let style_numbering = style_id
            .and_then(|id| self.docx.styles.get(id))
            .and_then(|s| s.numbering);

        let num_id = num_pr
            .as_ref()
            .and_then(|n| child_val(n, "numId"))
            .and_then(|v| v.parse::<i64>().ok())
            .or_else(|| style_numbering.map(|(id, _)| id));
        let ilvl = num_pr
            .as_ref()
            .and_then(|n| child_val(n, "ilvl"))
            .and_then(|v| v.parse::<i64>().ok())
            .or_else(|| style_numbering.map(|(_, level)| level))
            .unwrap_or(0);
        let depth = usize::try_from(ilvl).unwrap_or(0).min(8);

        // numId 0 means "no list"
        if num_id == Some(0) {
            return None;
        }

        let Some(num_id) = num_id else {
            // No numbering data: use the style name.
            let lower = style_id?.to_lowercase();
            if lower.contains("listnumber") {
                return Some(("1.".to_string(), 0));
            }
            return lower.contains("listbullet").then(|| ("-".to_string(), 0));
        };

        let Some(level) = self.docx.numbering.get(&(num_id, ilvl)) else {
            return Some(("-".to_string(), depth));
        };
        match level.format.as_str() {
            "none" => None,
            "bullet" => Some(("-".to_string(), depth)),
            _ => {
                let key = (level.abstract_id, ilvl);
                if let Some(start) = level.restart
                    && self.restarted.insert((num_id, ilvl))
                {
                    self.counters.insert(key, start.saturating_sub(1));
                }
                let number = self
                    .counters
                    .get(&key)
                    .map_or(level.start, |last| last.saturating_add(1));
                self.counters.insert(key, number);
                // A new item restarts the levels below it.
                self.counters
                    .retain(|&(id, deeper), _| id != level.abstract_id || deeper <= ilvl);
                Some((format!("{number}."), depth))
            }
        }
    }

    /// Collect the inline content of a paragraph, link or wrapper element.
    fn inline<'a, 'i>(
        &mut self,
        node: &Node<'a, 'i>,
        parts: &mut Vec<ParagraphPart>,
        text_boxes: &mut Vec<Node<'a, 'i>>,
    ) -> anyhow::Result<()> {
        for child in content_children(node) {
            if child.has_tag_name((NS_W, "r")) {
                self.run(&child, parts, text_boxes);
            } else if child.has_tag_name((NS_W, "hyperlink")) {
                let mut inner = Vec::new();
                self.inline(&child, &mut inner, text_boxes)?;
                for part in &mut inner {
                    if let ParagraphPart::Run { format, .. } = part {
                        format.underline = false;
                    }
                }
                let text = render_parts(&merge_adjacent_runs(inner));
                if !text.is_empty() {
                    parts.push(ParagraphPart::Preformatted(self.link(&child, &text)));
                }
            } else if child.has_tag_name((NS_M, "oMath")) || child.has_tag_name((NS_M, "oMathPara"))
            {
                parts.push(ParagraphPart::Preformatted(self.math(&child)));
            } else if is_removed(&child) {
                self.warn(TRACKED);
            } else if child.has_tag_name((NS_W, "pPr")) {
                // Paragraph properties hold no text.
            } else {
                if child.has_tag_name((NS_W, "ins")) || child.has_tag_name((NS_W, "moveTo")) {
                    self.warn(TRACKED);
                }
                if child
                    .attribute((NS_W, "instr"))
                    .is_some_and(|i| i.contains("HYPERLINK"))
                {
                    self.warn("a link stored as a field keeps its text, but not its address");
                }
                self.inline(&child, parts, text_boxes)?;
            }
        }
        Ok(())
    }

    fn run<'a, 'i>(
        &mut self,
        node: &Node<'a, 'i>,
        parts: &mut Vec<ParagraphPart>,
        text_boxes: &mut Vec<Node<'a, 'i>>,
    ) {
        let format = run_format(node);
        let mut text = String::new();

        for child in content_children(node) {
            if child.has_tag_name((NS_W, "t")) {
                text.push_str(child.text().unwrap_or_default());
            } else if child.has_tag_name((NS_W, "tab")) || child.has_tag_name((NS_W, "ptab")) {
                text.push('\t');
            } else if child.has_tag_name((NS_W, "br")) || child.has_tag_name((NS_W, "cr")) {
                text.push('\n');
            } else if child.has_tag_name((NS_W, "ruby")) {
                let part = |name| {
                    child
                        .children()
                        .filter(|n| n.has_tag_name((NS_W, name)))
                        .flat_map(|n| n.descendants())
                        .filter(|n| n.has_tag_name((NS_W, "t")))
                        .filter_map(|n| n.text())
                        .collect::<String>()
                };
                text.push_str(&part("rubyBase"));
                let reading = part("rt");
                if !reading.is_empty() {
                    let _ = write!(text, " ({reading})");
                }
            } else if child.has_tag_name((NS_W, "noBreakHyphen")) {
                text.push('-');
            } else if child.has_tag_name((NS_W, "sym")) {
                self.warn("symbol-font characters (w:sym) are not converted");
            } else if child.has_tag_name((NS_W, "instrText")) {
                if child.text().is_some_and(|t| t.contains("HYPERLINK")) {
                    self.warn("a link stored as a field keeps its text, but not its address");
                }
            } else if child.has_tag_name((NS_W, "fldChar")) {
                if child.children().any(|n| n.has_tag_name((NS_W, "ffData"))) {
                    self.warn("form fields (check boxes and drop-down lists) are not converted");
                }
            } else if child.has_tag_name((NS_W, "commentReference")) {
                self.warn("comments are not included");
            } else if let Some((kind, id)) = note_reference(&child) {
                push_run(parts, &mut text, format);
                let label = note_label(kind, id);
                parts.push(ParagraphPart::Preformatted(format!("[^{label}]")));
                self.notes.push((kind, id.to_string()));
            } else if child.has_tag_name((NS_W, "drawing"))
                || child.has_tag_name((NS_W, "pict"))
                || child.has_tag_name((NS_W, "object"))
            {
                // A box inside a box is converted together with the outer box.
                text_boxes.extend(
                    visible_descendants(child).filter(|n| {
                        n.has_tag_name((NS_W, "txbxContent")) && !in_text_box(n, child)
                    }),
                );
            }
        }
        push_run(parts, &mut text, format);
    }

    fn math(&mut self, node: &Node) -> String {
        self.warn("equations are kept as plain text, without their layout");
        let text: String = node
            .descendants()
            .filter(|n| n.has_tag_name((NS_M, "t")))
            .filter_map(|n| n.text())
            .collect();
        escape_text(&text)
    }

    fn link(&self, node: &Node, text: &str) -> String {
        let anchor = node.attribute((NS_W, "anchor"));
        if let Some(rel) = node
            .attribute((NS_R, "id"))
            .and_then(|id| self.rels.get(id))
        {
            let fragment = anchor.map_or_else(String::new, |a| format!("#{a}"));
            return format!(
                "[{text}]({})",
                link_target(&format!("{}{fragment}", rel.target))
            );
        }
        anchor.map_or_else(|| text.to_string(), |a| format!("[{text}](#{a})"))
    }

    fn table(&mut self, node: &Node, out: &mut Vec<Block>) -> anyhow::Result<()> {
        let mut rows: Vec<Vec<String>> = Vec::new();

        for row_node in content_children(node) {
            if !row_node.has_tag_name((NS_W, "tr")) {
                if is_removed(&row_node) {
                    self.warn(TRACKED);
                }
                continue;
            }
            let row_pr = row_node.children().find(|n| n.has_tag_name((NS_W, "trPr")));
            if row_pr.is_some_and(|pr| pr.children().any(|n| n.has_tag_name((NS_W, "del")))) {
                self.warn(TRACKED);
                continue;
            }

            let skipped = row_pr
                .and_then(|pr| child_val(&pr, "gridBefore"))
                .map_or(0, span_count);
            let mut cells = vec![String::new(); skipped];

            for cell_node in content_children(&row_node) {
                if !cell_node.has_tag_name((NS_W, "tc")) {
                    continue;
                }
                cells.push(self.cell(&cell_node)?);
                // A merged cell keeps its column places, so later cells stay aligned.
                let span = cell_node
                    .children()
                    .find(|n| n.has_tag_name((NS_W, "tcPr")))
                    .and_then(|pr| child_val(&pr, "gridSpan"))
                    .map_or(1, span_count);
                cells.extend(std::iter::repeat_n(String::new(), span.saturating_sub(1)));
            }

            rows.push(cells);
        }

        if !rows.is_empty() {
            out.push(Block::Table(rows));
        }
        Ok(())
    }

    /// Put all content of a table cell on one line.
    fn cell(&mut self, node: &Node) -> anyhow::Result<String> {
        if content_children(node).any(|n| n.has_tag_name((NS_W, "tbl"))) {
            self.warn("a table inside a table cell is flattened into that cell");
        }
        let mut blocks = Vec::new();
        self.blocks(node, &mut blocks)?;
        let lines: Vec<String> = blocks
            .iter()
            .map(|block| match block {
                Block::Text(text) | Block::Item(_, _, text) => text.replace("\\\n", "<br>"),
                Block::Code(code) => code_span(code),
                // A nested table becomes "a / b; c / d".
                Block::Table(rows) => rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .filter(|cell| !cell.is_empty())
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(" / ")
                    })
                    .filter(|row| !row.is_empty())
                    .collect::<Vec<_>>()
                    .join("; "),
            })
            .collect();
        Ok(lines.join(" ").replace('\n', " "))
    }

    /// Embedded images and files of one paragraph, without those in text boxes.
    fn embeds(&mut self, node: &Node) -> anyhow::Result<Vec<String>> {
        let mut content = Vec::new();

        for desc in visible_descendants(*node) {
            if in_text_box(&desc, *node) {
                continue;
            }
            if desc.has_tag_name((NS_WP, "inline")) || desc.has_tag_name((NS_WP, "anchor")) {
                self.drawing(&desc, &mut content)?;
            } else if desc.has_tag_name((NS_W, "object")) {
                let object = self.object(&desc);
                if !object.trim().is_empty() {
                    content.push(object.trim().to_string());
                }
            } else if desc.has_tag_name((NS_V, "imagedata"))
                // Images inside w:object are handled above.
                && !has_ancestor_tag(&desc, NS_W, "object")
                && let Some(rid) = desc.attribute((NS_R, "id"))
            {
                self.image(rid, "image", &mut content)?;
            }
        }

        Ok(content)
    }

    fn drawing(&mut self, node: &Node, content: &mut Vec<String>) -> anyhow::Result<()> {
        if node.descendants().any(|n| {
            let tag = n.tag_name();
            tag.name() == "relIds" || tag.name() == "chart" && n.attribute((NS_R, "id")).is_some()
        }) {
            self.warn("charts and SmartArt are not converted");
        }
        let alt = node
            .descendants()
            .find(|n| n.has_tag_name((NS_WP, "docPr")))
            .and_then(|n| n.attribute("descr"))
            .unwrap_or("image");
        for blip in visible_descendants(*node)
            .filter(|n| n.has_tag_name((NS_A, "blip")) && !in_text_box(n, *node))
        {
            if let Some(rid) = blip
                .attribute((NS_R, "embed"))
                .or_else(|| blip.attribute((NS_R, "link")))
            {
                self.image(rid, alt, content)?;
            }
        }
        Ok(())
    }

    fn image(&mut self, rid: &str, alt: &str, content: &mut Vec<String>) -> anyhow::Result<()> {
        let alt = escape_text(&alt.split_whitespace().collect::<Vec<_>>().join(" "))
            .replace('[', "\\[")
            .replace(']', "\\]");
        let Some(rel) = self.rels.get(rid) else {
            self.warn("an image has no relationship entry and is left out");
            return Ok(());
        };
        if rel.external {
            content.push(format!("![{alt}]({})", link_target(&rel.target)));
            return Ok(());
        }
        let path = self.docx.sibling(&rel.target);
        if !self.docx.has_file(&path) {
            self.warnings
                .insert(format!("image is missing from the file: {path}"));
            return Ok(());
        }
        let md_path = embeds::extract_image(self.docx, &path, self.assets_dir, &mut self.assets)?;
        content.push(format!("![{alt}]({})", link_target(&md_path)));
        Ok(())
    }

    fn object(&mut self, node: &Node) -> String {
        for child in node.descendants() {
            let tag = child.tag_name().name();

            if (tag == "OLEObject" || tag == "oleObject")
                && let Some(rid) = child.attribute((NS_R, "id"))
                && let Some(rel) = self.rels.get(rid)
            {
                let path = self.docx.sibling(&rel.target);
                if self.docx.has_file(&path) {
                    return match self.embedded_file(&path) {
                        Ok(text) => text,
                        Err(error) => {
                            self.warnings
                                .insert(format!("embedded file not converted: {path} ({error})"));
                            String::new()
                        }
                    };
                }
            }
        }

        self.warn("an embedded object has no readable data and is left out");
        String::new()
    }

    fn embedded_file(&mut self, archive_path: &str) -> anyhow::Result<String> {
        let ext = Path::new(archive_path)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase());

        match ext.as_deref() {
            Some("xlsx" | "xls") => embeds::extract_spreadsheet(self.docx, archive_path),
            Some("pdf") => embeds::extract_pdf(self.docx, archive_path),
            Some("csv") => {
                let text = self.docx.read_file_string(archive_path)?;
                embeds::csv_to_markdown(&text)
            }
            Some("bin") => embeds::extract_ole_object(self.docx, archive_path),
            Some("xml" | "xsd" | "xsl" | "xslt") => {
                let text = self.docx.read_file_string(archive_path)?;
                Ok(fence(&text, "xml"))
            }
            Some(ext) if is_image_ext(ext) => {
                let md_path = embeds::extract_image(
                    self.docx,
                    archive_path,
                    self.assets_dir,
                    &mut self.assets,
                )?;
                Ok(format!("![embedded]({})", link_target(&md_path)))
            }
            _ => {
                self.warnings.insert(format!(
                    "embedded file has an unsupported format: {archive_path}"
                ));
                Ok(format!(
                    "> *Embedded file: {archive_path} (unsupported format)*"
                ))
            }
        }
    }

    /// Add the text of each referenced footnote and endnote at the end.
    fn footnotes(&mut self, out: &mut Vec<Block>) -> anyhow::Result<()> {
        let notes = std::mem::take(&mut self.notes);
        for kind in ["footnote", "endnote"] {
            let ids: Vec<&String> = notes
                .iter()
                .filter(|(k, _)| *k == kind)
                .map(|(_, id)| id)
                .collect();
            if ids.is_empty() {
                continue;
            }
            let part = self.docx.sibling(&format!("{kind}s.xml"));
            if !self.docx.has_file(&part) {
                self.warnings
                    .insert(format!("{kind} text is missing from the file"));
                continue;
            }
            // Damaged notes must not cost the whole document.
            let xml = self.docx.read_xml(&part).unwrap_or_default();
            let Ok(doc) = parse_xml(&xml) else {
                self.warnings
                    .insert(format!("{kind} text is not converted: {part} is damaged"));
                continue;
            };
            self.rels = self.docx.relationships_of(&part).unwrap_or_else(|_| {
                self.warnings
                    .insert(format!("the links and images of {part} are damaged"));
                HashMap::new()
            });
            let mut done = HashSet::new();
            for id in ids {
                if !done.insert(id) {
                    continue;
                }
                let Some(note) = doc.descendants().find(|n| {
                    n.has_tag_name((NS_W, kind)) && n.attribute((NS_W, "id")) == Some(id)
                }) else {
                    self.warnings
                        .insert(format!("{kind} text is missing from the file"));
                    continue;
                };
                let mut blocks = Vec::new();
                self.blocks(&note, &mut blocks)?;
                // Later lines of a note need four spaces.
                let body = render_blocks(&blocks).trim_end().replace('\n', "\n    ");
                out.push(Block::Text(format!("[^{}]: {body}", note_label(kind, id))));
            }
        }
        Ok(())
    }

    /// Warn about document parts that hold text and are never converted.
    fn report_parts_left_out(&mut self) {
        for name in self.docx.file_names() {
            let Some(file) = name.rsplit('/').next() else {
                continue;
            };
            let message = if file.starts_with("header") || file.starts_with("footer") {
                "page headers and footers are not included"
            } else if file == "comments.xml" {
                "comments are not included"
            } else {
                continue;
            };
            let holds_text =
                self.docx.read_xml(name).ok().is_some_and(|xml| {
                    parse_xml(&xml).is_ok_and(|doc| has_text(&doc.root_element()))
                });
            if holds_text {
                self.warnings.insert(message.to_string());
            }
        }
    }
}

/// Element children, looking through wrappers that only group other content.
fn content_children<'a, 'i>(node: &Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    let mut stack: Vec<Node<'a, 'i>> = node.children().filter(Node::is_element).collect();
    stack.reverse();
    std::iter::from_fn(move || {
        loop {
            let next = stack.pop()?;
            let wrapper = if next.has_tag_name((NS_MC, "AlternateContent")) {
                preferred_branch(&next)
            } else if ["sdt", "sdtContent", "customXml", "smartTag"]
                .iter()
                .any(|name| next.has_tag_name((NS_W, *name)))
            {
                Some(next)
            } else {
                return Some(next);
            };
            if let Some(wrapper) = wrapper {
                let start = stack.len();
                stack.extend(wrapper.children().filter(|n| {
                    n.is_element()
                        && !n.has_tag_name((NS_W, "sdtPr"))
                        && !n.has_tag_name((NS_W, "sdtEndPr"))
                        && !n.has_tag_name((NS_W, "smartTagPr"))
                        && !n.has_tag_name((NS_W, "customXmlPr"))
                }));
                stack[start..].reverse();
            }
        }
    })
}

/// `AlternateContent` holds the same thing twice. Take the first usable form.
fn preferred_branch<'a, 'i>(node: &Node<'a, 'i>) -> Option<Node<'a, 'i>> {
    let usable = |branch: &Node| {
        branch
            .descendants()
            .any(|n| ["t", "blip", "imagedata", "txbxContent"].contains(&n.tag_name().name()))
    };
    node.children()
        .filter(Node::is_element)
        .find(usable)
        .or_else(|| node.first_element_child())
}

/// All descendants, without deleted content and the unused alternate form.
fn visible_descendants<'a, 'i>(node: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    node.descendants().filter(move |n| {
        !n.ancestors().take_while(|a| *a != node).any(|a| {
            is_removed(&a)
                || a.parent().is_some_and(|p| {
                    p.has_tag_name((NS_MC, "AlternateContent")) && preferred_branch(&p) != Some(a)
                })
        })
    })
}

/// Is there a text box between `node` and its ancestor `top`?
fn in_text_box(node: &Node, top: Node) -> bool {
    node.ancestors()
        .skip(1)
        .take_while(|a| *a != top)
        .any(|a| a.has_tag_name((NS_W, "txbxContent")))
}

/// Content that a tracked change removed
fn is_removed(node: &Node) -> bool {
    node.has_tag_name((NS_W, "del")) || node.has_tag_name((NS_W, "moveFrom"))
}

fn has_text(node: &Node) -> bool {
    node.descendants()
        .any(|n| n.tag_name().name() == "t" && n.text().is_some_and(|t| !t.trim().is_empty()))
}

/// The `w:val` of the first child element with this name
fn child_val<'a>(node: &Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|n| n.has_tag_name((NS_W, name)))?
        .attribute((NS_W, "val"))
}

fn span_count(value: &str) -> usize {
    // Word allows 63 columns. The limit stops a huge value from filling memory.
    value.parse().unwrap_or(1).min(63)
}

fn note_reference<'a>(node: &Node<'a, '_>) -> Option<(&'static str, &'a str)> {
    let kind = if node.has_tag_name((NS_W, "footnoteReference")) {
        "footnote"
    } else if node.has_tag_name((NS_W, "endnoteReference")) {
        "endnote"
    } else {
        return None;
    };
    Some((kind, node.attribute((NS_W, "id"))?))
}

fn note_label(kind: &str, id: &str) -> String {
    if kind == "footnote" {
        id.to_string()
    } else {
        format!("end{id}")
    }
}

/// Read the formatting flags of a run.
fn run_format(node: &Node) -> RunFormat {
    let mut format = RunFormat::default();
    let Some(pr) = node.children().find(|n| n.has_tag_name((NS_W, "rPr"))) else {
        return format;
    };
    let is_on = |name: &str| {
        pr.children().any(|n| {
            n.has_tag_name((NS_W, name))
                && !matches!(
                    n.attribute((NS_W, "val")),
                    Some("0" | "false" | "off" | "none")
                )
        })
    };
    format.bold = is_on("b");
    format.italic = is_on("i");
    format.underline = is_on("u");
    format.strike = is_on("strike") || is_on("dstrike");
    format.code = pr.children().any(|n| {
        n.has_tag_name((NS_W, "rFonts"))
            && n.attribute((NS_W, "ascii")).is_some_and(is_monospace_font)
    }) || child_val(&pr, "rStyle").is_some_and(|s| {
        let s = s.to_lowercase();
        s.contains("verbatim") || s.contains("code")
    });
    format
}

fn push_run(parts: &mut Vec<ParagraphPart>, text: &mut String, format: RunFormat) {
    if !text.is_empty() {
        parts.push(ParagraphPart::Run {
            text: std::mem::take(text),
            format,
        });
    }
}

/// Merge consecutive runs that share the same formatting into single runs.
fn merge_adjacent_runs(parts: Vec<ParagraphPart>) -> Vec<ParagraphPart> {
    let mut result: Vec<ParagraphPart> = Vec::new();
    for part in parts {
        match part {
            ParagraphPart::Run { text, format } => {
                if let Some(&mut ParagraphPart::Run {
                    text: ref mut prev_text,
                    format: ref prev_fmt,
                }) = result.last_mut()
                    && *prev_fmt == format
                {
                    prev_text.push_str(&text);
                    continue;
                }
                result.push(ParagraphPart::Run { text, format });
            }
            other @ ParagraphPart::Preformatted(_) => result.push(other),
        }
    }
    result
}

fn render_parts(parts: &[ParagraphPart]) -> String {
    parts
        .iter()
        .enumerate()
        .map(|(i, p)| match p {
            ParagraphPart::Run { text, format } => {
                let before = i
                    .checked_sub(1)
                    .and_then(|j| part_text(&parts[j]).chars().last());
                let after = parts.get(i + 1).and_then(|n| part_text(n).chars().next());
                apply_format(text, *format, before, after)
            }
            ParagraphPart::Preformatted(s) => s.clone(),
        })
        .collect()
}

fn part_text(part: &ParagraphPart) -> &str {
    match part {
        ParagraphPart::Run { text, .. } | ParagraphPart::Preformatted(text) => text,
    }
}

/// Apply markdown formatting markers around text.
fn apply_format(text: &str, fmt: RunFormat, before: Option<char>, after: Option<char>) -> String {
    // Markdown markers do not work next to a space, so spaces stay outside.
    let core = text.trim();
    if core.is_empty() {
        return text.to_string();
    }
    let lead = &text[..text.len() - text.trim_start().len()];
    let trail = &text[text.trim_end().len()..];

    let mut result = if fmt.code {
        code_span(core)
    } else {
        escape_text(core)
    };
    let stars = match (fmt.bold, fmt.italic) {
        (true, true) => "***",
        (true, false) => "**",
        (false, true) => "*",
        (false, false) => "",
    };
    // Stars do not work between punctuation and a letter, as in "**Note:**text".
    let punctuation = |c: Option<char>| c.is_some_and(|c| c.is_ascii_punctuation());
    let letter = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let blocked = (lead.is_empty() && letter(before) && punctuation(core.chars().next()))
        || (trail.is_empty() && letter(after) && punctuation(core.chars().last()));
    result = match (blocked, fmt.bold, fmt.italic) {
        (true, true, true) => format!("<strong><em>{result}</em></strong>"),
        (true, true, false) => format!("<strong>{result}</strong>"),
        (true, false, true) => format!("<em>{result}</em>"),
        _ => format!("{stars}{result}{stars}"),
    };
    if fmt.underline {
        result = format!("<u>{result}</u>");
    }
    if fmt.strike {
        result = format!("~~{result}~~");
    }
    format!("{lead}{result}{trail}")
}

/// Escape characters that Markdown would read as markup.
fn escape_text(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (i, &c) in chars.iter().enumerate() {
        let previous = i.checked_sub(1).map(|p| chars[p]);
        let next = chars.get(i + 1).copied();
        let escape = match c {
            '*' | '`' => true,
            '\\' => next.is_none_or(|n| n.is_ascii_punctuation()),
            '_' => {
                !(previous.is_some_and(char::is_alphanumeric)
                    && next.is_some_and(char::is_alphanumeric))
            }
            '<' => next.is_some_and(|n| n.is_ascii_alphabetic() || "/!?".contains(n)),
            ']' => matches!(next, Some('(' | '[' | ':')),
            // Text such as "&copy;" must not turn into a symbol.
            '&' => next.is_some_and(|n| n.is_ascii_alphanumeric() || n == '#'),
            _ => false,
        };
        if escape {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Stop plain text at the start of a line from becoming a heading or list.
fn escape_line_start(line: &str) -> String {
    let line = line.trim_start();
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits > 0 {
        let rest = &line[digits..];
        if rest.starts_with(['.', ')']) && rest[1..].starts_with([' ', '\t']) {
            return format!("{}\\{rest}", &line[..digits]);
        }
    }
    let marker = line.starts_with(['#', '>'])
        || line.starts_with("- ")
        || line.starts_with("-\t")
        || line.starts_with("+ ")
        || line.starts_with("+\t")
        || line.starts_with("~~~")
        || (line.len() >= 3 && line.chars().all(|c| c == '-' || c == '='));
    if marker {
        format!("\\{line}")
    } else {
        line.to_string()
    }
}

/// The longest run of backticks in the text
fn longest_backticks(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

fn code_span(code: &str) -> String {
    let ticks = "`".repeat(longest_backticks(code) + 1);
    let pad = if code.starts_with('`') || code.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{ticks}{pad}{code}{pad}{ticks}")
}

fn fence(code: &str, language: &str) -> String {
    let ticks = "`".repeat((longest_backticks(code) + 1).max(3));
    format!(
        "{ticks}{language}\n{}\n{ticks}",
        code.trim_end_matches('\n')
    )
}

/// Join blocks with blank lines. Items of one list stay together.
fn render_blocks(blocks: &[Block]) -> String {
    let mut out = String::new();
    let mut code = String::new();
    // Level of the previous list item
    let mut list_level: Option<usize> = None;
    // The last number at each level of the current list
    let mut numbers: Vec<Option<u64>> = Vec::new();

    for (i, block) in blocks.iter().enumerate() {
        match block {
            Block::Code(line) => {
                code.push_str(line);
                if matches!(blocks.get(i + 1), Some(Block::Code(_))) {
                    code.push('\n');
                    continue;
                }
                let _ = write!(out, "{}\n\n", fence(&code, ""));
                code.clear();
                list_level = None;
            }
            Block::Table(rows) => {
                let _ = write!(out, "{}\n\n", markdown::render_table(rows).trim_end());
                list_level = None;
            }
            Block::Text(text) => {
                let _ = write!(out, "{text}\n\n");
                list_level = None;
            }
            Block::Item(level, number, text) => {
                // A list cannot start indented: Markdown would read it as code.
                let level = (*level).min(list_level.map_or(0, |previous| previous + 1));
                let indent = "    ".repeat(level);
                if list_level.is_none() {
                    numbers.clear();
                }
                // Markdown counts on by itself. A comment starts a new list,
                // so a restarted number stays.
                if let (Some(Some(last)), Some(number)) = (numbers.get(level), number)
                    && *number != last.saturating_add(1)
                {
                    let _ = write!(out, "\n{indent}<!-- -->\n\n");
                }
                numbers.resize(level + 1, None);
                numbers[level] = *number;
                let text = text.replace('\n', &format!("\n{indent}    "));
                let _ = writeln!(out, "{indent}{text}");
                list_level = Some(level);
                if !matches!(blocks.get(i + 1), Some(Block::Item(..))) {
                    out.push('\n');
                }
            }
        }
    }

    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("{trimmed}\n")
    }
}

// --- Helpers ---

/// A heading level guessed from a style ID, for files without `styles.xml`.
fn heading_from_style_id(val: &str) -> Option<usize> {
    if let Some(stripped) = val.strip_prefix("Heading") {
        return stripped.parse().ok();
    }

    let digits: String = val.chars().rev().take_while(char::is_ascii_digit).collect();
    let digits: String = digits.chars().rev().collect();

    let lower = val.to_lowercase();
    if lower.contains("heading") || lower.contains("title") {
        let level: usize = digits.parse().unwrap_or(1);
        return Some(level.max(1));
    }

    None
}

/// Put a link address in angle brackets if it would end the link early.
fn link_target(target: &str) -> String {
    if target.contains([' ', '(', ')', '<', '>']) {
        format!("<{}>", target.replace('<', "%3C").replace('>', "%3E"))
    } else {
        target.to_string()
    }
}

fn is_monospace_font(font: &str) -> bool {
    let lower = font.to_lowercase();
    lower.contains("courier")
        || lower.contains("consolas")
        || lower.contains("mono")
        || lower.contains("menlo")
        || lower.contains("source code")
}

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "bmp", "tiff", "tif", "emf", "wmf", "svg",
];

fn is_image_ext(ext: &str) -> bool {
    IMAGE_EXTENSIONS
        .iter()
        .any(|image_ext| ext.eq_ignore_ascii_case(image_ext))
}

/// Check if a node has an ancestor with the given namespace and tag name.
fn has_ancestor_tag(node: &Node, ns: &str, tag: &str) -> bool {
    node.ancestors()
        .skip(1)
        .any(|parent| parent.has_tag_name((ns, tag)))
}
