//! Scan one loaded page using the same mapped text as chat, not terminal rows
//! from a previous paint. A hit survives reflow through its source position.
use ion_core::TranscriptItem;

use super::{BlockLayout, ContentRoot, MappedLine, ReadingPoint, RenderOptions, layout_with};

pub(in crate::transcript_render) struct Scan {
    query: String,
    folded: String,
    points: Vec<(usize, ReadingPoint)>,
    hits: Vec<ReadingPoint>,
    limit: usize,
}

impl Scan {
    pub(super) fn row(&mut self, root: ContentRoot, row: &MappedLine) {
        if self.hits.len() >= self.limit {
            return;
        }
        let mut column = 0;
        let mut mappings = row
            .map
            .iter()
            .filter(|run| !run.display.is_empty())
            .peekable();
        for span in &row.line.spans {
            for (byte, ch) in span.content.char_indices() {
                let display = column + byte;
                while mappings
                    .peek()
                    .is_some_and(|run| run.display.end <= display)
                {
                    mappings.next();
                }
                // Renderer-added continuation prefixes have no source runs.
                let Some(run) = mappings.peek().filter(|run| run.display.contains(&display)) else {
                    continue;
                };
                let point = ReadingPoint::from_origin(root, &run.origin_at(display));
                if self
                    .points
                    .last()
                    .is_none_or(|&(_, previous)| previous != point)
                {
                    self.points.push((self.folded.len(), point));
                }
                self.folded.extend(ch.to_lowercase());
            }
            column += span.content.len();
        }
        if !row.soft_wrap {
            self.finish_line();
        }
    }

    fn finish_line(&mut self) {
        for (offset, _) in self.folded.match_indices(&self.query) {
            let index = self.points.partition_point(|(start, _)| *start <= offset);
            let point = self.points[index - 1].1;
            if self.hits.last() != Some(&point) {
                self.hits.push(point);
                if self.hits.len() == self.limit {
                    break;
                }
            }
        }
        self.folded.clear();
        self.points.clear();
    }
}

pub(crate) fn find(
    item: &TranscriptItem,
    width: usize,
    options: &RenderOptions<'_>,
    folded_query: &str,
    limit: usize,
) -> Vec<ReadingPoint> {
    if folded_query.is_empty() || limit == 0 || matches!(item, TranscriptItem::Oversized { .. }) {
        return Vec::new();
    }
    let scan = Scan {
        query: folded_query.to_owned(),
        folded: String::new(),
        points: Vec::new(),
        hits: Vec::new(),
        limit,
    };
    let block = layout_with(
        item,
        width,
        options,
        BlockLayout {
            search: Some(Box::new(scan)),
            ..Default::default()
        },
    );
    let mut scan = block.search.expect("search collector is part of the block");
    // Finish defensively even for a fitted tool preview that dropped the last row.
    if scan.hits.len() < limit {
        scan.finish_line();
    }
    scan.hits
}
