use cpui::{Bitmap, Color, Ui};
use latex_rust::{Dim, MathFont, SvgOptions};
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, TryRecvError};

pub type Formula = (String, bool);
type Formulas = HashMap<Formula, Option<Bitmap>>;
type Page = (u64, usize, [u8; 3]);

#[derive(Default)]
pub struct MathView {
    page: Option<Page>,
    formulas: Formulas,
    task: Option<Receiver<(Page, Formulas)>>,
}

impl MathView {
    pub fn release(&mut self) -> bool {
        let released = !self.formulas.is_empty();
        self.formulas.clear();
        self.page = None;
        if let Some(task) = &self.task {
            if !matches!(task.try_recv(), Err(TryRecvError::Empty)) {
                self.task = None;
            }
        }
        released
    }

    pub fn prepare<'a>(
        &mut self,
        ui: &Ui<'_>,
        revision: u64,
        page: usize,
        formulas: impl Iterator<Item = &'a Formula>,
    ) {
        let Color { r, g, b, .. } = ui.theme().foreground;
        let color = [r, g, b].map(|part| (part * 255.0).round() as u8);
        let key = (revision, page, color);
        if let Some(task) = &self.task {
            match task.try_recv() {
                Ok((key, formulas)) => {
                    self.page = Some(key);
                    self.formulas = formulas;
                }
                Err(TryRecvError::Disconnected) => self.page = Some(key),
                Err(TryRecvError::Empty) => return,
            }
            self.task = None;
        }
        if self.page == Some(key) {
            return;
        }
        self.formulas.clear();
        let formulas: Vec<_> = formulas
            .filter(|(formula, _)| formula.len() <= 2048)
            .take(160)
            .cloned()
            .collect();
        if formulas.is_empty() {
            self.page = Some(key);
            return;
        }
        let (send, receive) = mpsc::channel();
        let wake = ui.waker();
        std::thread::spawn(move || {
            let mut output = Formulas::new();
            let mut pixels = 0_u64;
            if let Ok(font) = MathFont::stix_two_math() {
                for formula in formulas {
                    output
                        .entry(formula)
                        .or_insert_with_key(|(source, display)| {
                            if pixels >= 2_000_000 {
                                return None;
                            }
                            let bitmap = render(source, *display, color, &font)?;
                            let (width, height) = bitmap.size();
                            pixels += u64::from(width) * u64::from(height);
                            (pixels <= 2_000_000).then_some(bitmap)
                        });
                }
            }
            if send.send((key, output)).is_ok() {
                wake.wake();
            }
        });
        self.task = Some(receive);
    }

    pub fn show(&self, ui: &mut Ui<'_>, formula: &Formula, width: f32) {
        if let Some(bitmap) = self.formulas.get(formula).and_then(Option::as_ref) {
            let (w, h) = bitmap.size();
            let fit = 0.5_f32.min(width / w as f32);
            ui.image(bitmap)
                .size(w as f32 * fit, h as f32 * fit)
                .alt(&formula.0);
        } else {
            ui.text(&formula.0).mono().w(width.min(440.0));
        }
    }
}

fn render(source: &str, display: bool, color: [u8; 3], font: &MathFont) -> Option<Bitmap> {
    let options = SvgOptions {
        font_size_pt: Dim::from_i64(if display { 30 } else { 23 }),
        color: latex_rust::Color::rgb(color[0], color[1], color[2]),
        display,
    };
    let svg = latex_rust::latex_to_svg(source, font, &options).ok()?;
    crate::svg_view::render(&svg).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typesets_common_formulas() {
        let font = MathFont::stix_two_math().unwrap();
        for source in [
            r"\frac{1}{2}",
            r"\int_0^\infty e^{-x}\,dx",
            r"\begin{bmatrix}a & b\\c & d\end{bmatrix}",
        ] {
            let bitmap =
                render(source, true, [23, 35, 48], &font).unwrap_or_else(|| panic!("{source}"));
            let (w, h) = bitmap.size();
            assert!(w >= 10 && h >= 12, "{source}: {w} × {h}");
        }
    }
}
