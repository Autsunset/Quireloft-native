use crate::pdf_source::PdfSource;
use cpui::{Color, Font, Rect, Sizing, Ui};
use quireloft_pdf::imposition::{
    Direction, Faces, Mode, Order, Paper, Scale, Settings, Sides, Watermark,
};
use std::path::PathBuf;

enum Choice {
    Cancel,
    Print,
    Export,
}
pub enum Action {
    Print(bool),
    Export(PathBuf),
}

struct Export {
    pages: Vec<usize>,
    settings: Settings,
}

pub struct PrintSettings {
    source: PdfSource,
    settings: Settings,
    ranges: String,
    style: u8,
    columns: usize,
    rows: usize,
    order: Order,
    faces: Faces,
    right_binding: bool,
    parity: u8,
    reverse: bool,
    scaling: u8,
    percent: f64,
    watermark: bool,
    mark_text: String,
    mark_color: String,
    mark_opacity: u8,
    mark_diagonal: bool,
    grayscale: bool,
    preview: usize,
    planned: Option<(Vec<usize>, Mode, Sides)>,
    export: Option<Export>,
}

impl PrintSettings {
    pub fn new(source: PdfSource) -> Self {
        let ranges = if source.current == source.last {
            source.current.to_string()
        } else {
            format!("{}-{}", source.current, source.last)
        };
        Self {
            source,
            settings: Settings::default(),
            ranges,
            style: 0,
            columns: 2,
            rows: 2,
            order: Order::Rows,
            faces: Faces::Both,
            right_binding: false,
            parity: 0,
            reverse: false,
            scaling: 0,
            percent: 100.,
            watermark: false,
            mark_text: "内部资料".into(),
            mark_color: "#646b74".into(),
            mark_opacity: 28,
            mark_diagonal: true,
            grayscale: false,
            preview: 0,
            planned: None,
            export: None,
        }
    }

    pub fn show(&mut self, ui: &mut Ui<'_>) -> Option<(Action, PdfSource, Vec<usize>, Settings)> {
        if let Some([path]) = ui.file_dialog_result("pdf-print-export") {
            if let Some(export) = self.export.take() {
                return Some((
                    Action::Export(path.clone()),
                    self.source.clone(),
                    export.pages,
                    export.settings,
                ));
            }
        }
        let scroll_height = (ui.window_size().1 - 165.).clamp(190., 500.);
        let choice = ui
            .dialog("pdf-print")
            .title("PDF 打印设置")
            .children(|ui| {
                let valid = ui
                    .scroll()
                    .w_fill()
                    .h(scroll_height)
                    .gap(8)
                    .children(|ui| self.form(ui));
                let mut choice = None;
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button("取消").ghost().clicked() {
                        choice = Some(Choice::Cancel);
                    }
                    if ui.button("导出 PDF").outline().disabled(!valid).clicked() {
                        choice = Some(Choice::Export);
                    }
                    if ui.button("打印").primary().disabled(!valid).clicked() {
                        choice = Some(Choice::Print);
                    }
                });
                choice
            })
            .flatten();
        match choice {
            Some(Choice::Cancel) => ui.close_dialog("pdf-print"),
            Some(Choice::Print) => {
                let (pages, _, _) = self.planned.as_ref()?;
                ui.close_dialog("pdf-print");
                return Some((
                    Action::Print(self.grayscale),
                    self.source.clone(),
                    pages.clone(),
                    self.settings.clone(),
                ));
            }
            Some(Choice::Export) => {
                let (pages, _, _) = self.planned.as_ref()?;
                let stem = self
                    .source
                    .path
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy();
                self.export = Some(Export {
                    pages: pages.clone(),
                    settings: self.settings.clone(),
                });
                ui.show_file_dialog(
                    "pdf-print-export",
                    cpui::FileDialog::save_file()
                        .title("导出打印版 PDF")
                        .file_name(format!("{stem}-print.pdf"))
                        .filter("PDF", &["pdf"]),
                );
            }
            None => {}
        }
        None
    }

    fn form(&mut self, ui: &mut Ui<'_>) -> bool {
        ui.tabs(
            &mut self.style,
            &[(0, "页面大小"), (1, "一张多页"), (2, "小册子")],
        )
        .line();
        ui.row().w_fill().gap(7).children(|ui| {
            ui.text("页码").muted();
            ui.text_input(&mut self.ranges)
                .w_fill()
                .placeholder("1–3, 5")
                .aria_label("打印页码");
            if ui.button("当前页").small().ghost().clicked() {
                self.ranges = self.source.current.to_string();
            }
            if ui.button("全部").small().ghost().clicked() {
                self.ranges = format!("1-{}", self.source.last);
            }
        });
        ui.flow().w_fill().gap(7).children(|ui| {
            ui.select(
                &mut self.settings.paper,
                &[
                    (Paper::A4, "A4"),
                    (Paper::Letter, "Letter"),
                    (Paper::Original, "原页大小"),
                ],
            )
            .w(98)
            .aria_label("纸张");
            ui.select(
                &mut self.settings.direction,
                &[
                    (Direction::Auto, "自动方向"),
                    (Direction::Portrait, "纵向"),
                    (Direction::Landscape, "横向"),
                ],
            )
            .w(108)
            .aria_label("纸张方向");
            ui.select(
                &mut self.parity,
                &[(0, "奇偶页"), (1, "奇数页"), (2, "偶数页")],
            )
            .w(95)
            .aria_label("奇偶页");
        });
        ui.flow().w_fill().gap(7).children(|ui| {
            ui.text("边距 mm").muted();
            ui.number_input(&mut self.settings.margin_mm, 0. ..=40.)
                .decimals(1)
                .step(1.)
                .w(80)
                .aria_label("页边距");
            ui.checkbox(&mut self.reverse, "逆序");
            ui.checkbox(&mut self.settings.center, "居中");
            ui.checkbox(&mut self.settings.rotate, "自动旋转");
            ui.checkbox(&mut self.grayscale, "灰度打印");
        });
        match self.style {
            1 => {
                ui.flow().w_fill().gap(6).children(|ui| {
                    ui.text("列").muted();
                    ui.number_input(&mut self.columns, 1..=8)
                        .w(70)
                        .aria_label("列数");
                    ui.text("行").muted();
                    ui.number_input(&mut self.rows, 1..=8)
                        .w(70)
                        .aria_label("行数");
                    ui.checkbox(&mut self.settings.border, "边框");
                });
                ui.select(
                    &mut self.order,
                    &[
                        (Order::Rows, "先横后纵，从左到右"),
                        (Order::RowsRight, "先横后纵，从右到左"),
                        (Order::Columns, "先纵后横，从左到右"),
                        (Order::ColumnsRight, "先纵后横，从右到左"),
                    ],
                )
                .w(215)
                .aria_label("页面顺序");
                self.settings.mode = Mode::Multiple {
                    columns: self.columns,
                    rows: self.rows,
                    order: self.order,
                };
            }
            2 => {
                ui.row().gap(7).children(|ui| {
                    ui.select(
                        &mut self.faces,
                        &[
                            (Faces::Both, "正面和背面"),
                            (Faces::Fronts, "仅正面"),
                            (Faces::Backs, "仅背面"),
                        ],
                    )
                    .w(130)
                    .aria_label("小册子纸面");
                    ui.select(
                        &mut self.right_binding,
                        &[(false, "左侧装订"), (true, "右侧装订")],
                    )
                    .w(125)
                    .aria_label("装订方向");
                });
                self.settings.mode = Mode::Booklet {
                    right_binding: self.right_binding,
                    faces: self.faces,
                };
            }
            _ => {
                ui.row().gap(7).children(|ui| {
                    ui.select(
                        &mut self.scaling,
                        &[
                            (0, "适合纸张"),
                            (1, "实际大小"),
                            (2, "仅缩小"),
                            (3, "自定义比例"),
                        ],
                    )
                    .w(135)
                    .aria_label("打印缩放");
                    if self.scaling == 3 {
                        ui.number_input(&mut self.percent, 1. ..=1000.)
                            .step(1.)
                            .w(100)
                            .aria_label("比例");
                        ui.text("%");
                    }
                });
                self.settings.mode = Mode::Single;
            }
        }
        self.settings.scale = match self.scaling {
            1 => Scale::Actual,
            2 => Scale::Shrink,
            3 => Scale::Percent(self.percent),
            _ => Scale::Fit,
        };
        ui.checkbox(&mut self.watermark, "水印");
        if self.watermark {
            ui.text_input(&mut self.mark_text)
                .w_fill()
                .aria_label("水印文字");
            ui.flow().w_fill().gap(8).children(|ui| {
                ui.text_input(&mut self.mark_color)
                    .w(91)
                    .aria_label("水印颜色")
                    .placeholder("#646b74");
                ui.number_input(&mut self.mark_opacity, 1..=100)
                    .w(85)
                    .aria_label("水印不透明度");
                ui.text("%").muted();
                ui.checkbox(&mut self.mark_diagonal, "斜向");
            });
            let color = self.mark_color.trim().trim_start_matches('#');
            let Some(color) = u32::from_str_radix(color, 16)
                .ok()
                .filter(|_| color.len() == 6)
            else {
                ui.text("请输入六位十六进制水印颜色。");
                return false;
            };
            if self.mark_text.trim().is_empty() || self.mark_text.chars().count() > 120 {
                ui.text("水印文字须为 1–120 个字符。");
                return false;
            }
            self.settings.watermark = Some(Watermark {
                text: self.mark_text.clone(),
                color: [(color >> 16) as u8, (color >> 8) as u8, color as u8],
                opacity: self.mark_opacity,
                diagonal: self.mark_diagonal,
            });
        } else {
            self.settings.watermark = None;
        }
        let result = select_pages(&self.ranges, self.source.last, self.parity, self.reverse);
        match result {
            Ok(pages) => self.plan(ui, pages),
            Err(error) => {
                self.planned = None;
                ui.text(error);
                false
            }
        }
    }

    fn plan(&mut self, ui: &mut Ui<'_>, pages: Vec<usize>) -> bool {
        if self
            .planned
            .as_ref()
            .is_none_or(|(previous, mode, _)| *previous != pages || *mode != self.settings.mode)
        {
            let sides = match self.settings.arrange(&pages) {
                Ok(sides) => sides,
                Err(error) => {
                    self.planned = None;
                    ui.text(error);
                    return false;
                }
            };
            self.planned = Some((pages, self.settings.mode, sides));
            self.preview = 0;
        }
        let (_, _, sides) = self.planned.as_ref().unwrap();
        ui.row().w_fill().gap(7).children(|ui| {
            ui.text("纸面顺序").muted();
            let mut side = self.preview + 1;
            ui.number_input(&mut side, 1..=sides.len())
                .w(96)
                .aria_label("纸面编号");
            self.preview = side - 1;
            ui.text(format!("/ {}", sides.len())).muted();
        });
        let (columns, rows) = self.settings.grid();
        let side = &sides[self.preview];
        let height = (rows as f32 * 25.).clamp(52., 100.);
        ui.canvas(Sizing::FILL, height)
            .aria_label("纸面页码位置")
            .paint(|painter| {
                let (w, h) = painter.size();
                let (cw, ch) = (w / columns as f32, h / rows as f32);
                for (slot, index) in side.iter().enumerate() {
                    let x = (slot % columns) as f32 * cw;
                    let y = (slot / columns) as f32 * ch;
                    painter.rect(
                        Rect::new(x + 1., y + 1., (cw - 2.).max(0.), (ch - 2.).max(0.)),
                        if index.is_some() {
                            Color::hex(0xe3f1e9)
                        } else {
                            Color::hex(0xf0f1f2)
                        },
                    );
                    let label = index.map_or_else(|| "—".into(), |page| (page + 1).to_string());
                    let font = Font::ui(11.);
                    let tw = painter.measure(font, &label);
                    painter.text(
                        font,
                        (x + (cw - tw) / 2., y + (ch - 11.) / 2.),
                        label,
                        Color::hex(0x23382d),
                    );
                }
            });
        true
    }
}

fn select_pages(
    ranges: &str,
    count: usize,
    parity: u8,
    reverse: bool,
) -> Result<Vec<usize>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut pages: Vec<_> = crate::pdf_pages::ranges(ranges, count)?
        .into_iter()
        .flatten()
        .filter(|n| parity == 0 || n % 2 == usize::from(parity == 2))
        .filter(|n| seen.insert(*n))
        .collect();
    if pages.is_empty() {
        return Err("所选范围没有可打印页面。".into());
    }
    if reverse {
        pages.reverse();
    }
    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::select_pages;

    #[test]
    fn ranges_validate_filter_deduplicate_and_reverse() {
        assert_eq!(
            select_pages("1–3， 3, 5-8", 8, 1, true).unwrap(),
            vec![6, 4, 2, 0]
        );
        assert!(select_pages("0, 2", 3, 0, false).is_err());
        assert!(select_pages("1", 3, 2, false).is_err());
        assert!(select_pages("4-2", 5, 0, false).is_err());
        assert_eq!(
            select_pages("5, 1-3, 2", 5, 0, false).unwrap(),
            vec![4, 0, 1, 2]
        );
    }
}
