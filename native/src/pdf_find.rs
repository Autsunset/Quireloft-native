use cpui::{Key, Ui, Waker};
use quireloft_pdf::PdfDocument;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

const MAX_MATCHES: usize = 10_000;
const MAX_BOXES: usize = 100_000;

pub type BoxRect = [f32; 4];

struct Hit {
    page: usize,
    boxes: Vec<BoxRect>,
}

#[derive(Default)]
struct Results {
    hits: Vec<Hit>,
    capped: bool,
}

pub struct Scan {
    query: String,
    answer: mpsc::Sender<Result<Results, String>>,
    canceled: Arc<AtomicBool>,
    wake: Waker,
    next_page: usize,
    results: Results,
    total_boxes: usize,
}

impl Scan {
    pub fn advance(mut self, pdf: &PdfDocument, count: usize) -> Option<Self> {
        if self.canceled.load(Ordering::Relaxed) {
            return None;
        }
        let result = self.scan_page(pdf, count);
        if matches!(result, Ok(true)) {
            return Some(self);
        }
        if !self.canceled.load(Ordering::Relaxed)
            && self.answer.send(result.map(|_| self.results)).is_ok()
        {
            self.wake.wake();
        }
        None
    }

    fn scan_page(&mut self, pdf: &PdfDocument, count: usize) -> Result<bool, String> {
        if self.next_page >= count {
            return Ok(false);
        }
        let page = self.next_page;
        self.next_page += 1;
        let first = self.results.hits.len();
        let limit = (MAX_MATCHES - first + 1).min(257);
        for (index, boxes) in pdf
            .text_matches(page, &self.query, limit)?
            .into_iter()
            .enumerate()
        {
            if index == 256 {
                self.results.capped = true;
                break;
            }
            self.total_boxes += boxes.len();
            if self.results.hits.len() == MAX_MATCHES || self.total_boxes > MAX_BOXES {
                self.results.capped = true;
                return Ok(false);
            }
            self.results.hits.push(Hit { page, boxes });
        }
        Ok(self.next_page < count)
    }
}

struct Job {
    results: mpsc::Receiver<Result<Results, String>>,
    canceled: Arc<AtomicBool>,
    forward: bool,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct PdfFind {
    open: bool,
    focus: bool,
    query: String,
    scan: Option<Job>,
    results: Option<Results>,
    current: usize,
    error: String,
}

impl PdfFind {
    pub fn update(
        &mut self,
        ui: &mut Ui<'_>,
        shortcut: bool,
        active_page: usize,
        submit: impl FnOnce(Scan) -> bool,
    ) -> Option<usize> {
        if shortcut {
            self.open = true;
            self.focus = true;
        }
        let direction = self.controls(ui);
        let mut target = self.poll(active_page);
        if let Some(forward) = direction {
            if let Some(results) = &self.results {
                let len = results.hits.len();
                if len > 0 {
                    self.current = if forward {
                        (self.current + 1) % len
                    } else {
                        (self.current + len - 1) % len
                    };
                    target = Some(results.hits[self.current].page);
                }
            } else if self.scan.is_none() {
                let (answer, results) = mpsc::channel();
                let canceled = Arc::new(AtomicBool::new(false));
                let scan = Scan {
                    query: self.query.clone(),
                    answer,
                    canceled: canceled.clone(),
                    wake: ui.waker(),
                    next_page: 0,
                    results: Results::default(),
                    total_boxes: 0,
                };
                self.error.clear();
                if submit(scan) {
                    self.scan = Some(Job {
                        results,
                        canceled,
                        forward,
                    });
                } else {
                    self.error = "PDF 后台任务已中断。".into();
                }
            }
        }
        if target.is_some() || direction.is_some() {
            ui.request_repaint();
        }
        target
    }

    pub fn cancel_pending(&mut self) {
        self.scan = None;
    }

    pub fn boxes(&self, page: usize) -> impl Iterator<Item = (&[BoxRect], bool)> + '_ {
        let hits = self.results.as_ref().map_or(&[][..], |r| r.hits.as_slice());
        let start = hits.partition_point(|hit| hit.page < page);
        hits[start..]
            .iter()
            .take_while(move |hit| hit.page == page)
            .enumerate()
            .map(move |(i, hit)| (hit.boxes.as_slice(), i + start == self.current))
    }

    fn reset(&mut self) {
        self.scan = None;
        self.results = None;
        self.error.clear();
    }

    fn poll(&mut self, page: usize) -> Option<usize> {
        let job = self.scan.as_ref()?;
        let result = match job.results.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err("PDF 搜索任务已中断。".into()),
        };
        let forward = job.forward;
        self.scan = None;
        match result {
            Ok(results) => {
                let hits = &results.hits;
                self.current = if forward {
                    let at = hits.partition_point(|hit| hit.page < page);
                    if at == hits.len() {
                        0
                    } else {
                        at
                    }
                } else {
                    hits.partition_point(|hit| hit.page <= page)
                        .checked_sub(1)
                        .unwrap_or(hits.len().saturating_sub(1))
                };
                let target = hits.get(self.current).map(|hit| hit.page);
                self.results = Some(results);
                target
            }
            Err(error) => {
                self.error = error;
                None
            }
        }
    }

    fn controls(&mut self, ui: &mut Ui<'_>) -> Option<bool> {
        let action = ui.row().w_fill().px(16).py(5).gap(6).children(|ui| {
            if !self.open {
                if ui.button("查找").small().ghost().clicked() {
                    self.open = true;
                    self.focus = true;
                    ui.request_repaint();
                }
                return None;
            }
            let input = ui
                .text_input(&mut self.query)
                .w_fill()
                .max_length(1024)
                .placeholder("查找 PDF 文字")
                .aria_label("查找 PDF 文字")
                .response();
            if std::mem::take(&mut self.focus) {
                ui.focus(&input);
            }
            if input.changed() {
                self.reset();
            }
            let disabled = self.query.is_empty() || self.scan.is_some();
            let before = ui
                .button("上一处")
                .outline()
                .small()
                .disabled(disabled)
                .clicked();
            let after = ui
                .button("下一处")
                .outline()
                .small()
                .disabled(disabled)
                .clicked();
            if ui.button("关闭查找").ghost().small().clicked()
                || input.focused() && ui.key_pressed(Key::Escape)
            {
                self.open = false;
                self.reset();
                ui.request_repaint();
                None
            } else if !disabled && (after || input.submitted()) {
                Some(true)
            } else {
                before.then_some(false)
            }
        });
        if self.open && (self.scan.is_some() || self.results.is_some() || !self.error.is_empty()) {
            ui.row().w_fill().px(16).pb(4).children(|ui| {
                if self.scan.is_some() {
                    ui.text("正在查找 PDF…").text_sm().muted();
                } else if !self.error.is_empty() {
                    ui.text(&self.error).text_sm().muted();
                } else if let Some(results) = &self.results {
                    if let Some(hit) = results.hits.get(self.current) {
                        let suffix = if results.capped { "+" } else { "" };
                        ui.text(format!(
                            "{}/{}{suffix} · 第 {} 页",
                            self.current + 1,
                            results.hits.len(),
                            hit.page + 1
                        ))
                        .text_sm()
                        .muted();
                    } else {
                        ui.text("未找到匹配文字。").text_sm().muted();
                    }
                }
            });
        }
        action
    }
}
