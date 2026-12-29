use super::{Format, Method, Output, check_cancel, compact, failed};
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
        self.remaining -= data.len();
        String::from_utf8(data).map_err(|_| malformed())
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
    let slides = package.numbered(SLIDE);
    if package.entries.contains_key(WORD) {
        let data = package.read(WORD)?;
        paragraphs(xml(&data)?.root_element(), &mut out, 0)?;
    } else if !slides.is_empty() {
        for (i, (n, path)) in slides.into_iter().enumerate() {
            if i == MAX_PARTS {
                out.warning = Some("Presentation truncated at the 50 slide limit");
                break;
            }
            let data = package.read(&path)?;
            out.heading(&format!("Slide {n}"));
            paragraphs(xml(&data)?.root_element(), &mut out, 0)?;
            if out.warning.is_some() {
                break;
            }
        }
    } else if package.entries.contains_key(BOOK) {
        workbook(&mut package, &mut out)?;
    } else {
        return Err(unsupported("Unsupported ZIP or Office document"));
    }
    let mut title = String::new();
    if package.entries.contains_key("docProps/core.xml") {
        let data = package.read("docProps/core.xml")?;
        if let Some(text) = xml(&data)?
            .descendants()
            .find(|n| n.has_tag_name("title"))
            .and_then(|n| n.text())
        {
            title.push_str(text);
        }
    }
    Ok(out.finish(Method::Office, &title))
}

// WordprocessingML and DrawingML both use paragraphs containing text runs.
// Preserve run whitespace, but never emit indentation or field instructions.
fn paragraphs(node: Node<'_, '_>, out: &mut Output, depth: usize) -> Result<(), ToolError> {
    if depth > 64 {
        return Err(malformed());
    }
    let tag = node.tag_name().name();
    match tag {
        "t" => out.push(node.text().unwrap_or_default()),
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
                paragraphs(child, out, depth + 1)?;
                if out.warning.is_some() {
                    return Ok(());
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
    Ok(())
}

fn rich_text(node: Node<'_, '_>) -> String {
    node.descendants()
        .filter(|n| n.has_tag_name("t"))
        .filter_map(|n| n.text())
        .collect()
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
    // A sheet's display order and sheetId need not match its part number.
    // Resolve workbook relationships only against the numbered local parts.
    let mut rels = BTreeMap::new();
    if package.entries.contains_key("xl/_rels/workbook.xml.rels") {
        let data = package.read("xl/_rels/workbook.xml.rels")?;
        for rel in xml(&data)?
            .root_element()
            .children()
            .filter(|n| n.has_tag_name("Relationship"))
        {
            if let (Some(id), Some(target)) = (rel.attribute("Id"), rel.attribute("Target")) {
                let target = target.strip_prefix("/xl/").unwrap_or(target);
                let target = target.strip_prefix("./").unwrap_or(target);
                rels.insert(id.to_owned(), format!("xl/{target}"));
            }
        }
    }
    let parts = package.numbered(SHEET);
    let book = package.read(BOOK)?;
    let book = xml(&book)?;
    let mut rows = 0;
    let mut cells = 0;
    for (i, sheet) in book
        .descendants()
        .filter(|n| n.has_tag_name("sheet"))
        .enumerate()
    {
        if i == MAX_PARTS {
            out.warning = Some("Workbook truncated at the 50 sheet limit");
            break;
        }
        let target = sheet
            .attributes()
            .find(|a| a.name() == "id")
            .and_then(|a| rels.get(a.value()));
        let (_, path) = match target {
            Some(target) => parts.iter().find(|(_, path)| path == target),
            None => parts.get(i),
        }
        .ok_or_else(malformed)?;
        let data = package.read(path)?;
        let name = compact(sheet.attribute("name").unwrap_or_default(), 256);
        out.heading(&format!("Sheet: {name}"));
        let doc = xml(&data)?;
        let Some(table) = doc
            .root_element()
            .children()
            .find(|n| n.has_tag_name("sheetData"))
        else {
            continue;
        };
        for row in table.children().filter(|n| n.has_tag_name("row")) {
            check_cancel(package.cancel)?;
            rows += 1;
            if rows > MAX_ROWS {
                out.warning = Some("Workbook truncated at the 2,000 row limit");
                return Ok(());
            }
            let mut column = 0;
            for cell in row.children().filter(|n| n.has_tag_name("c")) {
                cells += 1;
                if cells > MAX_CELLS {
                    out.warning = Some("Workbook truncated at the 20,000 cell limit");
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
                }
                column = next;
                write_cell(cell, &strings, out)?;
                if out.warning.is_some() {
                    return Ok(());
                }
            }
            out.push("\n");
            if out.warning.is_some() {
                return Ok(());
            }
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

fn write_cell(cell: Node<'_, '_>, strings: &[String], out: &mut Output) -> Result<(), ToolError> {
    let value = cell
        .children()
        .find(|n| n.has_tag_name("v"))
        .and_then(|n| n.text())
        .unwrap_or_default();
    match cell.attribute("t") {
        Some("s") => {
            let string = value
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|i| strings.get(i))
                .ok_or_else(malformed)?;
            out.push(string);
        }
        Some("inlineStr") => out.push(&rich_text(cell)),
        _ => out.push(value),
    }
    Ok(())
}
