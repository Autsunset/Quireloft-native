use crate::workbook::{column_label, Cell, Position, Range, MAX_COLS, MAX_ROWS};
use cpui::{Color, Font, Frame, Key, Rect, Response, Shortcut, Sizing, Ui};
use std::borrow::Cow;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

const ROW_HEIGHT: f32 = 38.0;
const COL_WIDTH: f32 = 142.0;
const ROW_HEADER: f32 = 56.0;
const COL_HEADER: f32 = 28.0;
const GRID: Color = Color::hex(0xd8e0dc);
const HEADER: Color = Color::hex(0xeff3f0);
const SURFACE: Color = Color::hex(0xffffff);
const INK: Color = Color::hex(0x26362d);
const MUTED: Color = Color::hex(0x506459);
const ACCENT: Color = Color::hex(0x237551);
const SELECTED: Color = Color::hex(0xe0f1e7);

pub enum Content<'a> {
    Plain(Cow<'a, str>),
    Formatted(&'a Cell),
}

pub struct Grid {
    pub active: Position,
    pub selection: Range,
    pub left: u32,
    viewport: Rect,
    anchor: Range,
    extent: Range,
    dragging: bool,
    reveal: Option<(u32, bool)>,
    first_visible_row: u32,
    last_edge_scroll: Option<Instant>,
    edge_wake: Option<Arc<AtomicBool>>,
}

impl Default for Grid {
    fn default() -> Self {
        Self {
            active: (1, 1),
            selection: Range::between((1, 1), (1, 1)),
            left: 1,
            viewport: Rect::default(),
            anchor: Range::between((1, 1), (1, 1)),
            extent: Range::between((1, 1), (1, 1)),
            dragging: false,
            reveal: None,
            first_visible_row: 1,
            last_edge_scroll: None,
            edge_wake: None,
        }
    }
}

impl Grid {
    pub fn workbook_size(&self, (rows, cols): Position) -> Position {
        let screen = (self.viewport.w / COL_WIDTH).ceil() as u32;
        (
            rows.saturating_add(12).clamp(36, MAX_ROWS),
            cols.saturating_add(screen).clamp(26, MAX_COLS),
        )
    }

    pub fn left_limit(&self, cols: u32) -> u32 {
        let visible = ((self.viewport.w - ROW_HEADER) / COL_WIDTH).floor() as u32;
        cols.saturating_sub(visible.max(1) - 1).max(1)
    }

    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        tag: u32,
        (rows, cols): Position,
        content_revision: u64,
        mut bounds: impl FnMut(Position) -> Range,
    ) -> (Response, Option<Position>) {
        let grid_height = COL_HEADER + rows as f32 * ROW_HEIGHT;
        let reveal = self.reveal.take();
        let revision = self.paint_revision((rows, cols), content_revision);
        let (response, area) = ui.column().fill().children_with_response(|ui| {
            ui.scroll().w_fill().h_fill().children(|ui| {
                ui.stack().w_fill().h(grid_height).children(|ui| {
                    let grid = ui
                        .custom_area(tag, Sizing::FILL, grid_height)
                        .opaque()
                        .revision(revision)
                        .keys(&[
                            Key::Up,
                            Key::Down,
                            Key::Left,
                            Key::Right,
                            Key::Escape,
                            Key::Enter,
                            Key::Delete,
                            Key::Backspace,
                            Key::F2,
                        ])
                        .response();
                    if let Some((row, toward_top)) = reveal {
                        // Show the target row below the fixed column header when scrolling upward.
                        let mut y = (row - 1) as f32 * ROW_HEIGHT;
                        if !toward_top {
                            y += COL_HEADER + ROW_HEIGHT - 1.0;
                        }
                        let marker = ui
                            .column()
                            .w(1)
                            .pt(y)
                            .children(|ui| ui.canvas(1, 1).paint(|_| {}));
                        ui.scroll_into_view(&marker);
                    }
                    grid
                })
            })
        });
        self.viewport = area.rect();
        if self.viewport.w == 0.0 {
            ui.request_repaint();
        }
        ui.grab(&response);

        let rect = response.rect();
        let body = self.body();
        let pointer = ui.pointer();
        let shift_click = ui.input().shift;
        let canceled = ui.input().cancel;
        if canceled && self.dragging {
            self.dragging = false;
            self.select(self.anchor);
        }
        let hit = pointer.filter(|_| !canceled).and_then(|(x, y)| {
            let in_cells = body.contains(x, y)
                && x < body.x + (cols.saturating_sub(self.left) + 1) as f32 * COL_WIDTH
                && y < rect.y + grid_height;
            if body.w >= 1.0 && body.h >= 1.0 && (in_cells || self.dragging) {
                let x = x.clamp(body.x, body.right() - 0.01);
                let y = y.clamp(body.y, body.bottom() - 0.01);
                Some(self.point(rect, x, y, rows, cols))
            } else {
                None
            }
        });
        let mut activated = None;
        if let Some(hit) = hit {
            if self.dragging {
                if !self.extent.contains(hit) {
                    self.extend_selection(bounds(hit));
                }
            } else if response.pressed() || response.clicked() {
                let hit_bounds = bounds(hit);
                if shift_click {
                    self.extend_selection(hit_bounds);
                } else {
                    self.select(hit_bounds);
                    activated = Some(hit);
                }
                self.dragging = response.pressed();
            }
        }
        if !response.pressed() {
            self.dragging = false;
            self.last_edge_scroll = None;
        }
        let visible = self.visible(rect, (rows, cols));
        self.first_visible_row = visible.first.0;
        let mut changed_scroll = false;
        if let Some((x, y)) = pointer.filter(|_| self.dragging) {
            let now = Instant::now();
            let target = if y < body.y + 14.0 && visible.first.0 > 1 {
                Some((visible.first.0 - 1, true))
            } else if y > body.bottom() - 14.0 && visible.last.0 < rows {
                Some((visible.last.0 + 1, false))
            } else {
                None
            };
            let left = if x < body.x + 14.0 {
                self.left.saturating_sub(1).max(1)
            } else if x > body.right() - 14.0 {
                self.left.saturating_add(1).min(self.left_limit(cols))
            } else {
                self.left
            };
            if target.is_some() || left != self.left {
                let interval = Duration::from_millis(45);
                let remaining = self.last_edge_scroll.map_or(Duration::ZERO, |last| {
                    interval.saturating_sub(now.duration_since(last))
                });
                if remaining.is_zero() {
                    self.reveal = target;
                    self.left = left;
                    self.last_edge_scroll = Some(now);
                    changed_scroll = true;
                } else if self
                    .edge_wake
                    .as_ref()
                    .is_none_or(|ready| ready.load(Ordering::Acquire))
                {
                    let ready = Arc::new(AtomicBool::new(false));
                    self.edge_wake = Some(Arc::clone(&ready));
                    let wake = ui.waker();
                    std::thread::spawn(move || {
                        std::thread::sleep(remaining);
                        ready.store(true, Ordering::Release);
                        wake.wake();
                    });
                }
            }
        }
        for (key, dr, dc) in [
            (Key::Up, -1, 0),
            (Key::Down, 1, 0),
            (Key::Left, 0, -1),
            (Key::Right, 0, 1),
        ] {
            let extend =
                response.focused() && ui.input().shortcuts.contains(&Shortcut::new(key).shift());
            if ui.key_pressed_on(&response, key) && rect.h > 0.0 {
                let current = if extend {
                    self.extent
                } else {
                    bounds(self.active)
                };
                let target = step_cell(current, dr, dc, rows, cols);
                let target_bounds = bounds(target);
                let edge = (
                    if dr > 0 {
                        target_bounds.last.0
                    } else {
                        target.0
                    },
                    if dc > 0 {
                        target_bounds.last.1
                    } else {
                        target.1
                    },
                );
                if edge.0 < visible.first.0 || edge.0 > visible.last.0 {
                    self.reveal = Some((edge.0, edge.0 < visible.first.0));
                }
                let full_cols = (body.w / COL_WIDTH).floor().max(1.0) as u32;
                self.left = self
                    .left
                    .clamp(edge.1.saturating_sub(full_cols - 1).max(1), edge.1);
                if extend {
                    self.extend_selection(target_bounds);
                } else {
                    self.select(target_bounds);
                    activated = Some(target);
                }
            }
        }
        if ui.key_pressed_on(&response, Key::Escape) {
            self.select(bounds(self.active));
        }
        if changed_scroll
            || self.reveal.is_some()
            || activated.is_some()
            || revision != self.paint_revision((rows, cols), content_revision)
        {
            ui.request_repaint();
        }
        (response, activated)
    }

    fn paint_revision(&self, dimensions: Position, content_revision: u64) -> u64 {
        let mut hash = DefaultHasher::new();
        (
            dimensions,
            content_revision,
            self.active,
            self.selection,
            self.left,
            [
                self.viewport.x,
                self.viewport.y,
                self.viewport.w,
                self.viewport.h,
            ]
            .map(f32::to_bits),
        )
            .hash(&mut hash);
        hash.finish()
    }

    pub fn select(&mut self, bounds: Range) {
        self.anchor = bounds;
        self.extent = bounds;
        self.selection = bounds;
    }

    fn extend_selection(&mut self, bounds: Range) {
        self.extent = bounds;
        self.selection = self.anchor.union(bounds);
    }

    pub fn reveal_cell(&mut self, point: Position, cols: u32) {
        self.reveal = Some((point.0, point.0 < self.first_visible_row));
        let visible = (self.body().w / COL_WIDTH).floor().max(1.0) as u32;
        self.left = self
            .left
            .clamp(point.1.saturating_sub(visible - 1).max(1), point.1);
        self.left = self.left.min(self.left_limit(cols));
    }

    fn body(&self) -> Rect {
        Rect::new(
            self.viewport.x + ROW_HEADER,
            self.viewport.y + COL_HEADER,
            (self.viewport.w - ROW_HEADER).max(0.0),
            (self.viewport.h - COL_HEADER).max(0.0),
        )
    }

    fn point(&self, rect: Rect, x: f32, y: f32, rows: u32, cols: u32) -> Position {
        (
            (((y - rect.y - COL_HEADER) / ROW_HEIGHT) as u32 + 1).min(rows),
            (((x - self.body().x) / COL_WIDTH) as u32 + self.left).min(cols),
        )
    }

    pub fn visible(&self, rect: Rect, (rows, cols): Position) -> Range {
        let body = self.body();
        Range::between(
            self.point(rect, body.x, body.y, rows, cols),
            self.point(rect, body.right() - 0.01, body.bottom() - 0.01, rows, cols),
        )
    }

    pub fn paint<'a>(
        &self,
        frame: &mut Frame<'_>,
        rect: Rect,
        visible: Range,
        row_offset: u64,
        cell_at: impl Fn(Position) -> (Range, Option<Content<'a>>),
    ) {
        if self.viewport.w <= ROW_HEADER || self.viewport.h <= COL_HEADER {
            return;
        }
        frame.rect(self.viewport, SURFACE);
        frame.within(self.body(), |frame| {
            for row in visible.first.0..=visible.last.0 {
                for col in visible.first.1..=visible.last.1 {
                    let (bounds, content) = cell_at((row, col));
                    let cell = match &content {
                        Some(Content::Formatted(cell)) => Some(*cell),
                        _ => None,
                    };
                    if (row, col)
                        != (
                            bounds.first.0.max(visible.first.0),
                            bounds.first.1.max(visible.first.1),
                        )
                    {
                        continue;
                    }
                    let start = (
                        bounds.first.0.max(visible.first.0),
                        bounds.first.1.max(visible.first.1),
                    );
                    let y = rect.y + COL_HEADER + (start.0 - 1) as f32 * ROW_HEIGHT;
                    let x = self.body().x + (start.1 - self.left) as f32 * COL_WIDTH;
                    let w = (bounds.last.1.min(visible.last.1) - start.1 + 1) as f32 * COL_WIDTH;
                    let h = (bounds.last.0.min(visible.last.0) - start.0 + 1) as f32 * ROW_HEIGHT;
                    let box_rect = Rect::new(x, y, w, h);
                    let fill = cell.and_then(|cell| color(&cell.fill)).unwrap_or(SURFACE);
                    frame.rect(box_rect, fill);
                    if self.selection.intersects(bounds) {
                        frame.rect(box_rect, SELECTED.alpha(0.82));
                    }
                    frame.rect(Rect::new(x, y + h - 1.0, w, 1.0), GRID);
                    frame.rect(Rect::new(x + w - 1.0, y, 1.0, h), GRID);
                    if let Some(Content::Plain(value)) = content {
                        let text_box = Rect::new(x + 7.0, y + 2.0, w - 14.0, h - 4.0);
                        for (index, line) in value.lines().take(2).enumerate() {
                            let (line, _) = line.split_at(line.floor_char_boundary(512));
                            frame.text(
                                Font::ui(14.0),
                                (text_box.x, y + 16.0 + index as f32 * 16.0),
                                line,
                                INK,
                                text_box,
                            );
                        }
                    } else if let Some(cell) = cell {
                        let size = cell
                            .size
                            .map_or(14.0, |pt| (pt as f32 * 4.0 / 3.0).clamp(1.0, 534.0));
                        let mut font = if cell.font.as_deref().is_some_and(|family| {
                            ["Consolas", "Courier", "Courier New", "monospace"]
                                .iter()
                                .any(|mono| family.eq_ignore_ascii_case(mono))
                        }) {
                            Font::mono(size)
                        } else {
                            Font::ui(size)
                        };
                        if cell.bold {
                            font = font.bold();
                        }
                        if cell.italic {
                            font = font.italic();
                        }
                        let ink = color(&cell.color).unwrap_or(INK);
                        let text_box = Rect::new(x + 7.0, y + 2.0, w - 14.0, h - 4.0);
                        let line_height = (size * 1.18).max(4.0);
                        for (i, line) in cell
                            .display
                            .lines()
                            .take((h / line_height).ceil() as usize)
                            .enumerate()
                        {
                            let align = cell.align.as_deref().unwrap_or(if cell.number {
                                "right"
                            } else {
                                "left"
                            });
                            let right =
                                matches!(align, "right") || align == "general" && cell.number;
                            let width = if right || align == "center" || cell.underline {
                                frame.measure(font, line)
                            } else {
                                0.0
                            };
                            let x = match align {
                                "center" => text_box.x + ((text_box.w - width) / 2.0).max(0.0),
                                _ if right => (text_box.right() - width).max(text_box.x),
                                _ => text_box.x,
                            };
                            let baseline = y + size + 2.0 + i as f32 * line_height;
                            frame.text(font, (x, baseline), line, ink, text_box);
                            if cell.underline {
                                frame.rect(
                                    Rect::new(x, baseline + 1.0, width, 1.0).intersect(text_box),
                                    ink,
                                );
                            }
                        }
                    }
                    if bounds.contains(self.active) {
                        outline(frame, box_rect);
                    }
                }
            }
        });
        self.selection_outline(frame, rect, visible);
        self.headers(frame, rect, visible, row_offset);
    }

    fn selection_outline(&self, frame: &mut Frame<'_>, rect: Rect, visible: Range) {
        let range = self.selection;
        if range.first == range.last || !range.intersects(visible) {
            return;
        }
        let body = self.body();
        let left = body.x + (range.first.1 as f32 - self.left as f32) * COL_WIDTH;
        let right = body.x + (range.last.1 as f32 - self.left as f32 + 1.) * COL_WIDTH;
        let top = rect.y + COL_HEADER + (range.first.0 - 1) as f32 * ROW_HEIGHT;
        let bottom = rect.y + COL_HEADER + range.last.0 as f32 * ROW_HEIGHT;
        frame.within(body, |frame| {
            outline(frame, Rect::new(left, top, right - left, bottom - top))
        });
    }

    fn headers(&self, frame: &mut Frame<'_>, rect: Rect, visible: Range, row_offset: u64) {
        let area = self.viewport;
        let rows = Rect::new(area.x, area.y + COL_HEADER, ROW_HEADER, area.h - COL_HEADER);
        let columns = Rect::new(area.x, area.y, area.w, COL_HEADER);
        frame.rect(rows, HEADER);
        frame.within(rows, |frame| {
            for row in visible.first.0..=visible.last.0 {
                let y = rect.y + COL_HEADER + (row - 1) as f32 * ROW_HEIGHT;
                let cell = Rect::new(area.x, y, ROW_HEADER, ROW_HEIGHT);
                let selected = (self.selection.first.0..=self.selection.last.0).contains(&row);
                header(
                    frame,
                    cell,
                    &(row_offset + u64::from(row)).to_string(),
                    selected,
                );
            }
        });
        frame.rect(columns, HEADER);
        frame.within(columns, |frame| {
            for col in visible.first.1..=visible.last.1 {
                let x = area.x + ROW_HEADER + (col - self.left) as f32 * COL_WIDTH;
                let cell = Rect::new(x, area.y, COL_WIDTH, COL_HEADER);
                let selected = (self.selection.first.1..=self.selection.last.1).contains(&col);
                header(frame, cell, &column_label(col), selected);
            }
            header(
                frame,
                Rect::new(area.x, area.y, ROW_HEADER, COL_HEADER),
                "",
                false,
            );
        });
    }
}

fn step_cell(current: Range, dr: i32, dc: i32, rows: u32, cols: u32) -> Position {
    let offset = |first: u32, last: u32, step, limit| {
        let edge = if step > 0 { last } else { first };
        edge.saturating_add_signed(step).clamp(1, limit)
    };
    (
        offset(current.first.0, current.last.0, dr, rows),
        offset(current.first.1, current.last.1, dc, cols),
    )
}

fn color(code: &Option<String>) -> Option<Color> {
    let rgb = code.as_deref()?.strip_prefix('#')?;
    u32::from_str_radix(rgb, 16).ok().map(Color::hex)
}

fn outline(frame: &mut Frame<'_>, r: Rect) {
    frame.rect(Rect::new(r.x, r.y, r.w, 2.0), ACCENT);
    frame.rect(Rect::new(r.x, r.bottom() - 2.0, r.w, 2.0), ACCENT);
    frame.rect(Rect::new(r.x, r.y, 2.0, r.h), ACCENT);
    frame.rect(Rect::new(r.right() - 2.0, r.y, 2.0, r.h), ACCENT);
}

fn header(frame: &mut Frame<'_>, cell: Rect, label: &str, selected: bool) {
    if selected {
        frame.rect(cell, SELECTED);
    }
    frame.rect(Rect::new(cell.x, cell.bottom() - 1.0, cell.w, 1.0), GRID);
    frame.rect(Rect::new(cell.right() - 1.0, cell.y, 1.0, cell.h), GRID);
    let font = Font::ui(13.0);
    let width = frame.measure(font, label);
    frame.text(
        font,
        (cell.x + (cell.w - width) / 2.0, cell.y + cell.h / 2.0 + 4.5),
        label,
        MUTED,
        cell,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extending_and_reversing_keeps_the_original_active_cell() {
        let mut grid = Grid::default();
        grid.active = (3, 4);
        let merged = Range::between((3, 4), (3, 6));
        grid.select(merged);
        let next = step_cell(grid.extent, 0, 1, 100, 100);
        assert_eq!(next, (3, 7));
        grid.extend_selection(Range::between(next, next));
        assert_eq!(grid.selection, Range::between((3, 4), (3, 7)));

        let previous = step_cell(grid.extent, 0, -1, 100, 100);
        assert_eq!(previous, (3, 6));
        grid.extend_selection(merged);
        assert_eq!(grid.selection, merged);
        grid.extend_selection(Range::between((5, 2), (5, 2)));
        assert_eq!(grid.selection, Range::between((3, 2), (5, 6)));
        assert_eq!(grid.active, (3, 4));
    }

    #[test]
    fn unrelated_frames_do_not_invalidate_grid_pixels() {
        #[derive(Default)]
        struct App {
            grid: Grid,
            revision: u64,
        }
        impl cpui::App for App {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().fill().children(|ui| {
                    self.grid.show(ui, 0, (40, 20), self.revision, |point| {
                        Range::between(point, point)
                    });
                });
            }

            fn paint(&mut self, _tag: u32, frame: &mut Frame<'_>, rect: Rect) {
                frame.rect(rect, SURFACE);
            }
        }

        let mut surface = cpui::Offscreen::new(480., 360., 1.).unwrap();
        let mut context = cpui::Context::new(cpui::Theme::light());
        let mut app = App::default();
        for _ in 0..4 {
            context.frame(&mut surface, &mut app);
        }
        context.input.pointer = Some((125., 92.));
        context.frame(&mut surface, &mut app);
        context.input.pointer = Some((127., 100.));
        let unchanged = context.frame(&mut surface, &mut app);
        // CPUI may invalidate the scrollbar while the pointer is inside its scroll area.
        assert!(unchanged.damaged < 480. * 360. / 10.);

        app.grid.extend_selection(Range::between((2, 2), (2, 2)));
        assert!(context.frame(&mut surface, &mut app).damaged > 480. * 360. / 2.);
        app.revision += 1;
        assert!(context.frame(&mut surface, &mut app).damaged > 480. * 360. / 2.);
    }
}
