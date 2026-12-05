use serde::Deserialize;
use serde_json::Value;
use std::ops::Range;

#[derive(Clone, Copy, Deserialize)]
#[serde(default)]
pub struct Paper {
    width: f32,
    height: f32,
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
}

impl Default for Paper {
    fn default() -> Self {
        Self {
            width: 595.3,
            height: 841.9,
            left: 72.,
            right: 72.,
            top: 72.,
            bottom: 72.,
        }
    }
}

impl Paper {
    pub fn pixels(self, available: f32) -> [f32; 6] {
        let w = self.width.clamp(72., 2880.);
        let h = self.height.clamp(72., 2880.);
        let scale = (available / w).clamp(0.05, 4. / 3.);
        [
            w,
            h,
            self.left.clamp(0., w * 0.4),
            self.right.clamp(0., w * 0.4),
            self.top.clamp(0., h * 0.4),
            self.bottom.clamp(0., h * 0.4),
        ]
        .map(|n| n * scale)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Slice {
    Whole,
    Spans { from: usize, to: usize },
    Rows { from: usize, to: usize },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Unit {
    pub block: usize,
    pub slice: Slice,
}

pub fn paginate<'a>(
    blocks: impl Iterator<Item = &'a Value>,
    paper: Paper,
    edits: &crate::session::WordChanges,
) -> Vec<Vec<Unit>> {
    let [width, height, left, right, top, bottom] = paper.pixels(f32::INFINITY);
    let body_width = width - left - right;
    let capacity = height - top - bottom;
    let mut pages = vec![Vec::new()];
    let mut used = 0.;
    let add = |pages: &mut Vec<Vec<Unit>>, used: &mut f32, unit, height| {
        if *used + height > capacity && !pages.last().unwrap().is_empty() {
            new_page(pages, used);
        }
        pages.last_mut().unwrap().push(unit);
        *used += height;
    };
    for (index, block) in blocks.enumerate() {
        match block["type"].as_str() {
            Some("p") => {
                if block["style"]["pageBefore"].as_bool() == Some(true) {
                    new_page(&mut pages, &mut used);
                }
                let spans = array(&block["spans"]);
                let mut from = 0;
                for (i, span) in spans.iter().enumerate() {
                    if span["type"] == "page" {
                        if i != from {
                            add(
                                &mut pages,
                                &mut used,
                                Unit {
                                    block: index,
                                    slice: Slice::Spans { from, to: i },
                                },
                                paragraph_height(block, &spans[from..i], body_width, edits),
                            );
                        }
                        new_page(&mut pages, &mut used);
                        from = i + 1;
                    }
                }
                if from < spans.len() || spans.is_empty() {
                    add(
                        &mut pages,
                        &mut used,
                        Unit {
                            block: index,
                            slice: if from == 0 {
                                Slice::Whole
                            } else {
                                Slice::Spans {
                                    from,
                                    to: spans.len(),
                                }
                            },
                        },
                        paragraph_height(block, &spans[from..], body_width, edits),
                    );
                }
                if block["nextPage"].as_bool() == Some(true) {
                    new_page(&mut pages, &mut used);
                }
            }
            Some("table") => {
                let rows = array(&block["rows"]);
                let mut from = 0;
                while from < rows.len() {
                    let to = group_end(rows, from);
                    let height = rows[from..to]
                        .iter()
                        .map(|row| row_height(row, body_width, edits))
                        .sum::<f32>();
                    add(
                        &mut pages,
                        &mut used,
                        Unit {
                            block: index,
                            slice: Slice::Rows { from, to },
                        },
                        height,
                    );
                    from = to;
                }
            }
            _ => add(
                &mut pages,
                &mut used,
                Unit {
                    block: index,
                    slice: Slice::Whole,
                },
                20.,
            ),
        }
    }
    if pages.len() > 1 && pages.last().unwrap().is_empty() {
        pages.pop();
    }
    // Leave consecutive row groups from one table together on each paper.
    for page in &mut pages {
        let mut joined: Vec<Unit> = Vec::with_capacity(page.len());
        for unit in std::mem::take(page) {
            if let Some(last) = joined.last_mut().filter(|last| last.block == unit.block) {
                if let (Slice::Rows { to, .. }, Slice::Rows { from, to: end }) =
                    (&mut last.slice, unit.slice)
                {
                    if *to == from {
                        *to = end;
                        continue;
                    }
                }
            }
            joined.push(unit);
        }
        *page = joined;
    }
    pages
}

fn new_page(pages: &mut Vec<Vec<Unit>>, used: &mut f32) {
    if !pages.last().unwrap().is_empty() {
        pages.push(Vec::new());
    }
    *used = 0.;
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn paragraph_height(
    block: &Value,
    spans: &[Value],
    width: f32,
    edits: &crate::session::WordChanges,
) -> f32 {
    let size = |value: &Value| {
        value
            .as_f64()
            .filter(|n| n.is_finite() && *n > 0.)
            .map(|n| n.clamp(1., 400.) as f32 * 4. / 3.)
    };
    let points =
        |key: &str| block["style"][key].as_f64().unwrap_or(0.).clamp(0., 288.) as f32 * 4. / 3.;
    let base = size(&block["style"]["size"]).unwrap_or(14.7);
    let leading = block["style"]["line"].as_f64().unwrap_or(1.).clamp(0.5, 4.) as f32 * 1.24;
    let width = (width - points("left")).max(10.);
    let mut line = 0_f32;
    let mut line_height = base * leading;
    let mut height = 5. + points("before") + points("after");
    for span in spans {
        let id = span["id"].as_u64().map(|n| n as usize);
        let font = id
            .and_then(|id| edits.formats.get(&id))
            .into_iter()
            .flatten()
            .filter_map(|seg| seg.style.size)
            .map(|n| n.clamp(1., 400.) as f32 * 4. / 3.)
            .fold(size(&span["style"]["size"]).unwrap_or(base), f32::max);
        if span["type"] == "image" {
            let w = span["width"].as_f64().unwrap_or(160.).max(1.) as f32;
            let h = span["height"].as_f64().unwrap_or(100.).max(1.) as f32;
            height += h * (width / w).min(1.);
        } else if span["type"] == "break" {
            height += line_height;
            line = 0.;
            line_height = base * leading;
        } else if let Some(text) = id
            .and_then(|id| edits.text.get(&id))
            .map(String::as_str)
            .or(span["text"].as_str())
        {
            for char in text.chars() {
                if char == '\n' {
                    height += line_height;
                    line = 0.;
                    line_height = base * leading;
                    continue;
                }
                let advance = font * if char.is_ascii() { 0.55 } else { 1. };
                if line + advance > width && line > 0. {
                    height += line_height;
                    line = 0.;
                    line_height = base * leading;
                }
                line += advance;
                line_height = line_height.max(font * leading);
            }
        }
    }
    height + line_height
}

fn row_height(row: &Value, width: f32, edits: &crate::session::WordChanges) -> f32 {
    let cells = array(row);
    let n = cells.len().max(1) as f32;
    cells
        .iter()
        .map(|cell| {
            array(&cell["blocks"])
                .iter()
                .map(|block| {
                    if block["type"] == "p" {
                        paragraph_height(
                            block,
                            array(&block["spans"]),
                            (width / n - 9.).max(10.),
                            edits,
                        )
                    } else {
                        32.
                    }
                })
                .sum::<f32>()
                + 8.
        })
        .fold(24., f32::max)
}

fn group_end(rows: &[Value], start: usize) -> usize {
    let mut last = start + 1;
    let mut row = start;
    while row < last {
        for cell in array(&rows[row]) {
            let span = cell["rowSpan"].as_u64().unwrap_or(1).min(rows.len() as u64) as usize;
            last = last.max((row + span).min(rows.len()));
        }
        row += 1;
    }
    last
}

pub fn offsets(widths: impl IntoIterator<Item = f32>) -> Vec<f32> {
    std::iter::once(0.)
        .chain(widths.into_iter().scan(0., |at, width| {
            *at += width;
            Some(*at)
        }))
        .collect()
}

pub fn grow_rows(rows: &mut [f32], range: Range<usize>, height: f32) {
    let rows = &mut rows[range];
    let existing: f32 = rows.iter().sum();
    if height > existing {
        let extra = (height - existing) / rows.len() as f32;
        for row in rows {
            *row += extra;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn honors_document_breaks_and_keeps_vertically_merged_rows_together() {
        let blocks = [
            json!({"type":"p","spans":[{"text":"before"},{"type":"page"},{"text":"after"}]}),
            json!({"type":"p","style":{"pageBefore":true},"spans":[{"text":"third"}],"nextPage":true}),
            json!({"type":"table","rows":[[{"rowSpan":2}], [], [{"rowSpan":1}]]}),
        ];
        let pages = paginate(
            blocks.iter(),
            Paper {
                height: 94.,
                top: 10.,
                bottom: 10.,
                ..Paper::default()
            },
            &crate::session::WordChanges::default(),
        );
        assert_eq!(pages.len(), 4);
        assert!(matches!(pages[0][0].slice, Slice::Spans { from: 0, to: 1 }));
        assert!(matches!(pages[1][0].slice, Slice::Spans { from: 2, to: 3 }));
        assert!(matches!(pages[3][0].slice, Slice::Rows { from: 0, to: 3 }));
    }
}
