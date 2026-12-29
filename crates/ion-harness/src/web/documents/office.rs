use super::{Format, Method, Output, check_cancel, compact, failed, needs_cleaning};
use crate::web::{fetch::unsupported, snapshot::Extraction};
use ion_agent::{CancellationToken, ToolError};
use roxmltree::{Document, Node, ParsingOptions};
use std::{
    collections::BTreeMap,
    io::{Cursor, Read},
};
use zip::{read::ZipFileEntry, unstable::read::ZipIterable};

const MAX_ENTRIES: usize = 256;
const MAX_ENTRY: usize = 2 << 20;
const MAX_TOTAL: usize = 4 << 20;
const MAX_PARTS: usize = 50;
const MAX_ROWS: usize = 2_000;
const MAX_CELLS: usize = 20_000;
const WORD: &str = "word/document.xml";
const BOOK: &str = "xl/workbook.xml";
const DECK: &str = "ppt/presentation.xml";
const SLIDE: &str = "ppt/slides/slide";
const SHEET: &str = "xl/worksheets/sheet";

fn malformed() -> ToolError {
    failed("Malformed or unsupported OOXML Office document")
}

struct Package<'a> {
    bytes: &'a [u8],
    cancel: &'a CancellationToken,
    entries: BTreeMap<String, ZipFileEntry<'static>>,
    remaining: usize,
}

impl<'a> Package<'a> {
    fn open(
        bytes: &'a [u8],
        declared: bool,
        cancel: &'a CancellationToken,
    ) -> Result<Self, ToolError> {
        // ZipArchive would index every file (and collapse duplicate names)
        // before we could enforce the entry limit.
        let mut zip =
            ZipIterable::try_new(Cursor::new(bytes), Default::default()).map_err(|_| {
                if declared {
                    malformed()
                } else {
                    unsupported("Unknown ZIP content")
                }
            })?;
        if zip.len() > MAX_ENTRIES {
            return Err(failed("ZIP exceeds the 256 entry limit"));
        }
        let mut entries = BTreeMap::new();
        for entry in zip.files().map_err(|_| malformed())? {
            check_cancel(cancel)?;
            let entry = entry.map_err(|_| malformed())?;
            let name = entry.name().map_err(|_| malformed())?.into_owned();
            if entries.insert(name, entry).is_some() {
                return Err(malformed());
            }
        }
        if !declared && !entries.contains_key("[Content_Types].xml") {
            return Err(unsupported("Unknown ZIP content"));
        }
        Ok(Self {
            bytes,
            cancel,
            entries,
            remaining: MAX_TOTAL,
        })
    }

    // Only open the XML parts we use. No paths are followed on disk or over
    // the network. Charge actual inflation even if the directory size lies.
    fn read(&mut self, name: &str) -> Result<String, ToolError> {
        check_cancel(self.cancel)?;
        let entry = self.entries.remove(name).ok_or_else(malformed)?;
        let limit = self.remaining.min(MAX_ENTRY);
        let oversized =
            || failed("Office XML exceeds decompression limit (2 MiB per entry, 4 MiB total)");
        if entry.size() > limit as u64 {
            return Err(oversized());
        }
        let mut reader = Cursor::new(self.bytes);
        let file = entry
            .with_reader(&mut reader, Default::default())
            .map_err(|_| malformed())?;
        let mut data = Vec::new();
        file.take(limit as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|_| malformed())?;
        if data.len() > limit {
            return Err(oversized());
        }
        check_cancel(self.cancel)?;
        self.remaining -= data.len();
        String::from_utf8(data).map_err(|_| malformed())
    }

    // Resolve only local parts already present in the archive. Presentation
    // and workbook order comes from the ID list, not the ZIP or part numbers.
    fn relationships(
        &mut self,
        path: &str,
        dir: &str,
    ) -> Result<BTreeMap<String, (String, String)>, ToolError> {
        let data = self.read(path)?;
        let mut rels = BTreeMap::new();
        for rel in xml(&data)?
            .root_element()
            .children()
            .filter(|n| n.has_tag_name("Relationship"))
        {
            check_cancel(self.cancel)?;
            if rel.attribute("TargetMode") == Some("External") {
                continue;
            }
            let id = rel.attribute("Id").ok_or_else(malformed)?;
            let target = rel.attribute("Target").ok_or_else(malformed)?;
            let kind = rel.attribute("Type").unwrap_or_default().to_owned();
            let Some(resolved) = resolve_target(dir, target) else {
                continue;
            };
            if self.entries.contains_key(&resolved)
                && rels.insert(id.to_owned(), (resolved, kind)).is_some()
            {
                return Err(malformed());
            }
        }
        Ok(rels)
    }

    fn numbered(&self, prefix: &str) -> Vec<(u32, String)> {
        let mut parts: Vec<_> = self
            .entries
            .keys()
            .filter_map(|path| {
                let n = path
                    .strip_prefix(prefix)?
                    .strip_suffix(".xml")?
                    .parse()
                    .ok()?;
                Some((n, path.clone()))
            })
            .collect();
        parts.sort_unstable();
        parts
    }
}

// A slide also has an unqualified numeric `id`. Only r:id names a relationship.
fn relation<'a>(node: Node<'a, '_>) -> Option<&'a str> {
    node.attributes()
        .find(|a| a.name() == "id" && a.namespace().is_some())
        .map(|a| a.value())
}

fn xml(data: &str) -> Result<Document<'_>, ToolError> {
    // roxmltree copies inherited bindings on redeclaration and checks each
    // attribute against its siblings. Bound those costs before building the DOM.
    // A literal '<' cannot occur inside an XML attribute.
    if data.matches("xmlns").nth(1024).is_some()
        || data
            .split('<')
            .any(|part| part.len() > 1024 && part.matches('=').nth(512).is_some())
    {
        return Err(failed("Office XML exceeds namespace or attribute limits"));
    }
    Document::parse_with_options(
        data,
        ParsingOptions {
            allow_dtd: false,
            nodes_limit: 150_000,
            ..Default::default()
        },
    )
    .map_err(|_| failed("Invalid or too complex Office XML"))
}

pub(super) fn extract(
    bytes: &[u8],
    declared: bool,
    format: Format,
    cancel: &CancellationToken,
) -> Result<Extraction, ToolError> {
    let mut package = Package::open(bytes, declared, cancel)?;
    let mut out = Output::new(format);
    if package.entries.contains_key(WORD) {
        let data = package.read(WORD)?;
        if !paragraphs(xml(&data)?.root_element(), &mut out, cancel, 0)? {
            return Err(failed("No extractable text in the Word document body"));
        }
    } else if package.entries.contains_key(BOOK) {
        workbook(&mut package, &mut out)?;
    } else {
        presentation(&mut package, &mut out)?;
    }
    let mut title = String::new();
    if package.entries.contains_key("docProps/core.xml") {
        let data = package.read("docProps/core.xml")?;
        if let Some(node) = xml(&data)?.descendants().find(|n| n.has_tag_name("title")) {
            title.push_str(&text_content(node));
        }
    }
    Ok(out.finish(Method::Office, &title))
}

fn resolve_target(dir: &str, target: &str) -> Option<String> {
    let mut segments: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            seg => segments.push(seg),
        }
    }
    Some(segments.join("/"))
}

fn text_content(node: Node<'_, '_>) -> String {
    node.children()
        .filter(|n| n.is_text())
        .filter_map(|n| n.text())
        .collect()
}

fn presentation(package: &mut Package<'_>, out: &mut Output) -> Result<(), ToolError> {
    if package.entries.contains_key(DECK) {
        let data = package.read(DECK)?;
        let doc = xml(&data)?;
        let list = doc
            .root_element()
            .children()
            .find(|n| n.has_tag_name("sldIdLst"))
            .ok_or_else(malformed)?;
        let rels = package.relationships("ppt/_rels/presentation.xml.rels", "ppt")?;
        let slides = list
            .children()
            .filter(|n| n.has_tag_name("sldId"))
            .enumerate()
            .map(|(i, slide)| {
                let (target, kind) = relation(slide).and_then(|id| rels.get(id))?;
                if !(kind.ends_with("/slide") || target.starts_with("ppt/slides/")) {
                    return None;
                }
                Some((i as u32 + 1, target.as_str()))
            });
        slides_in_order(package, out, slides)
    } else {
        let parts = package.numbered(SLIDE);
        if parts.is_empty() {
            return Err(unsupported("Unsupported ZIP or Office document"));
        }
        out.notice("Missing presentation order; using slide part numbers");
        slides_in_order(
            package,
            out,
            parts.iter().map(|(n, path)| Some((*n, path.as_str()))),
        )
    }
}

fn slides_in_order<'a>(
    package: &mut Package<'_>,
    out: &mut Output,
    slides: impl Iterator<Item = Option<(u32, &'a str)>>,
) -> Result<(), ToolError> {
    for (i, slide) in slides.enumerate() {
        if i == MAX_PARTS {
            out.stop("Presentation truncated at the 50 slide limit");
            break;
        }
        let (n, path) = slide.ok_or_else(malformed)?;
        let start = out.text.len();
        if !out.heading(&format!("Slide {n}")) {
            break;
        }
        let data = package.read(path)?;
        if !paragraphs(xml(&data)?.root_element(), out, package.cancel, 0)? {
            out.text.truncate(start);
            out.notice("Some slides yielded no text and were skipped; images require OCR");
        }
        if out.stopped() {
            break;
        }
    }
    if out.text.is_empty() {
        return Err(failed(
            "No extractable text in the slides inspected (images require OCR)",
        ));
    }
    Ok(())
}

// WordprocessingML and DrawingML both use paragraphs containing text runs.
// Only visible runs count as content, not generated headings or separators.
fn paragraphs(
    node: Node<'_, '_>,
    out: &mut Output,
    cancel: &CancellationToken,
    depth: usize,
) -> Result<bool, ToolError> {
    check_cancel(cancel)?;
    if depth > 64 {
        return Err(malformed());
    }
    let tag = node.tag_name().name();
    let mut visible = false;
    match tag {
        "t" => {
            let start = out.text.len();
            for child in node.children().filter(|n| n.is_text()) {
                if let Some(text) = child.text() {
                    out.push(text);
                }
            }
            visible = has_text(&out.text[start..]);
        }
        // OOXML markup compatibility: prefer Fallback when it yields visible
        // text, otherwise fall back to Choice so image-only fallbacks don't
        // hide extractable text.
        "AlternateContent" => {
            let fallback = node
                .children()
                .find(|n| n.is_element() && n.has_tag_name("Fallback"));
            let choice = node
                .children()
                .find(|n| n.is_element() && n.has_tag_name("Choice"));
            if let Some(branch) = fallback {
                let start = out.text.len();
                for child in branch.children().filter(Node::is_element) {
                    visible |= paragraphs(child, out, cancel, depth + 1)?;
                    if out.stopped() {
                        return Ok(visible);
                    }
                }
                if !visible {
                    out.text.truncate(start);
                }
            }
            if !visible && let Some(branch) = choice {
                for child in branch.children().filter(Node::is_element) {
                    visible |= paragraphs(child, out, cancel, depth + 1)?;
                    if out.stopped() {
                        return Ok(visible);
                    }
                }
            }
        }
        // Tab stops in paragraph properties are not tab characters in runs.
        "tabs" | "pPrChange" => {}
        "tab" => out.push("\t"),
        "br" | "cr" => out.push("\n"),
        "pStyle" if out.format == Format::Markdown => {
            if let Some(style) = node.attributes().find(|a| a.name() == "val") {
                let style = style.value().to_ascii_lowercase();
                if let Some(level) = style
                    .strip_prefix("heading")
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    .filter(|n| (1..=6).contains(n))
                {
                    out.push(&"#".repeat(level));
                    out.push(" ");
                }
            }
        }
        _ => {
            for child in node.children().filter(Node::is_element) {
                visible |= paragraphs(child, out, cancel, depth + 1)?;
                if out.stopped() {
                    return Ok(visible);
                }
            }
            match tag {
                "p" => out.push("\n"),
                "tc" | "tr" => {
                    let (old, new) = if tag == "tc" {
                        ('\n', "\t")
                    } else {
                        ('\t', "\n")
                    };
                    if out.text.ends_with(old) {
                        out.text.pop();
                    }
                    out.push(new);
                }
                _ => {}
            }
        }
    }
    Ok(visible)
}

fn has_text(text: &str) -> bool {
    text.contains(|c: char| !c.is_whitespace() && !needs_cleaning(c))
}

fn rich_text(node: Node<'_, '_>) -> String {
    let mut out = String::new();
    collect_rich_text(node, &mut out, 0);
    out
}

fn collect_rich_text(node: Node<'_, '_>, out: &mut String, depth: usize) {
    if depth > 64 {
        return;
    }
    match node.tag_name().name() {
        // Phonetic annotations (rPh) also contain t elements but aren't values.
        "rPh" => {}
        "t" => {
            for child in node.children().filter(|c| c.is_text()) {
                if let Some(text) = child.text() {
                    out.push_str(text);
                }
            }
        }
        "AlternateContent" => {
            let fallback = node
                .children()
                .find(|n| n.is_element() && n.has_tag_name("Fallback"));
            let start = out.len();
            if let Some(branch) = fallback {
                for child in branch.children().filter(Node::is_element) {
                    collect_rich_text(child, out, depth + 1);
                }
            }
            if !has_text(&out[start..]) {
                for branch in node
                    .children()
                    .filter(|n| n.is_element() && n.has_tag_name("Choice"))
                {
                    out.truncate(start);
                    for child in branch.children().filter(Node::is_element) {
                        collect_rich_text(child, out, depth + 1);
                    }
                    if has_text(&out[start..]) {
                        break;
                    }
                }
            }
        }
        _ => {
            for child in node.children().filter(Node::is_element) {
                collect_rich_text(child, out, depth + 1);
            }
        }
    }
}

fn workbook(package: &mut Package<'_>, out: &mut Output) -> Result<(), ToolError> {
    let mut strings = Vec::new();
    if package.entries.contains_key("xl/sharedStrings.xml") {
        let data = package.read("xl/sharedStrings.xml")?;
        strings = xml(&data)?
            .root_element()
            .children()
            .filter(|n| n.has_tag_name("si"))
            .map(rich_text)
            .collect();
    }
    let rels = if package.entries.contains_key("xl/_rels/workbook.xml.rels") {
        Some(package.relationships("xl/_rels/workbook.xml.rels", "xl")?)
    } else {
        None
    };
    let parts = package.numbered(SHEET);
    let book = package.read(BOOK)?;
    let book = xml(&book)?;
    let mut rows = 0;
    let mut cells = 0;
    let sheets = book
        .root_element()
        .children()
        .find(|n| n.has_tag_name("sheets"))
        .ok_or_else(malformed)?;
    for (i, sheet) in sheets
        .children()
        .filter(|n| n.has_tag_name("sheet"))
        .enumerate()
    {
        if i == MAX_PARTS {
            out.stop("Workbook truncated at the 50 sheet limit");
            break;
        }
        let path = match (&rels, relation(sheet)) {
            (Some(rels), Some(id)) => {
                let (target, kind) = rels.get(id).ok_or_else(malformed)?;
                if kind.ends_with("/chartsheet")
                    || kind.ends_with("/dialogsheet")
                    || target.starts_with("xl/chartsheets/")
                    || target.starts_with("xl/dialogsheets/")
                {
                    out.notice("Some non-worksheet tabs (charts or dialogs) were skipped");
                    continue;
                }
                if !(kind.ends_with("/worksheet") || target.starts_with("xl/worksheets/")) {
                    return Err(malformed());
                }
                target.as_str()
            }
            (None, None) => parts
                .get(i)
                .map(|(_, p)| p.as_str())
                .ok_or_else(malformed)?,
            _ => return Err(malformed()),
        };
        let name = compact(sheet.attribute("name").unwrap_or_default(), 256);
        if !out.heading(&format!("Sheet: {name}")) {
            break;
        }
        let data = package.read(path)?;
        let body = out.text.len();
        let doc = xml(&data)?;
        let table = doc
            .root_element()
            .children()
            .find(|n| n.has_tag_name("sheetData"))
            .ok_or_else(malformed)?;
        for row in table.children().filter(|n| n.has_tag_name("row")) {
            check_cancel(package.cancel)?;
            rows += 1;
            if rows > MAX_ROWS {
                out.stop("Workbook truncated at the 2,000 row limit");
                return Ok(());
            }
            let mut column = 0;
            for cell in row.children().filter(|n| n.has_tag_name("c")) {
                check_cancel(package.cancel)?;
                cells += 1;
                if cells > MAX_CELLS {
                    out.stop("Workbook truncated at the 20,000 cell limit");
                    return Ok(());
                }
                // XLSX omits empty cells. Preserve gaps so values stay under
                // their column headings without materializing an entire grid.
                let next = cell
                    .attribute("r")
                    .map(column_number)
                    .transpose()?
                    .unwrap_or(column + 1);
                if next <= column {
                    return Err(malformed());
                }
                for _ in column.max(1)..next {
                    out.push("\t");
                    if out.stopped() {
                        return Ok(());
                    }
                }
                column = next;
                write_cell(cell, &strings, out)?;
                if out.stopped() {
                    return Ok(());
                }
            }
            out.push("\n");
            if out.stopped() {
                return Ok(());
            }
        }
        if !has_text(&out.text[body..]) {
            out.notice("Some sheets yielded no cell values; only their names are shown");
        }
    }
    Ok(())
}

fn column_number(address: &str) -> Result<usize, ToolError> {
    let mut n = 0;
    for c in address.bytes().take_while(u8::is_ascii_uppercase) {
        n = n * 26 + usize::from(c - b'A' + 1);
        if n > 16_384 {
            return Err(malformed());
        }
    }
    Ok(n)
}

fn push_cell_value(out: &mut Output, value: &str) {
    // Keep one spreadsheet row per line and preserve TSV column boundaries.
    if !value.contains(['\r', '\n', '\t']) {
        out.push(value);
        return;
    }
    let mut cleaned = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                cleaned.push(' ');
            }
            '\n' | '\t' => cleaned.push(' '),
            _ => cleaned.push(c),
        }
    }
    out.push(&cleaned);
}

fn write_cell(cell: Node<'_, '_>, strings: &[String], out: &mut Output) -> Result<(), ToolError> {
    let value = cell
        .children()
        .find(|n| n.has_tag_name("v"))
        .map(text_content)
        .unwrap_or_default();
    if value.is_empty() && cell.children().any(|n| n.has_tag_name("f")) {
        out.notice("Some formulas have no cached value; their cells are blank in this extraction");
        return Ok(());
    }
    match cell.attribute("t") {
        Some("s") => {
            let string = value
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|i| strings.get(i))
                .ok_or_else(malformed)?;
            push_cell_value(out, string);
        }
        Some("inlineStr") => push_cell_value(out, &rich_text(cell)),
        _ => push_cell_value(out, &value),
    }
    Ok(())
}
