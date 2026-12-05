use cpui::{Key, Ui};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

const MAX_HITS: usize = 100_000;

#[derive(Clone, Copy)]
pub struct Hit<T = usize> {
    pub page: usize,
    pub offset: T,
}

pub struct Matches<T = usize> {
    hits: Vec<Hit<T>>,
    capped: bool,
}

impl<T> Default for Matches<T> {
    fn default() -> Self {
        Self {
            hits: Vec::new(),
            capped: false,
        }
    }
}

impl<T> Matches<T> {
    pub fn push(&mut self, page: usize, offset: T) -> bool {
        if self.hits.len() == MAX_HITS {
            self.capped = true;
            false
        } else {
            self.hits.push(Hit { page, offset });
            true
        }
    }
}

pub struct Find<T = usize> {
    open: bool,
    focus: bool,
    query: String,
    matches: Option<Matches<T>>,
    current: usize,
    task: Option<Task<T>>,
    message: String,
}

impl<T> Default for Find<T> {
    fn default() -> Self {
        Self {
            open: false,
            focus: false,
            query: String::new(),
            matches: None,
            current: 0,
            task: None,
            message: String::new(),
        }
    }
}

struct Task<T> {
    cancel: Arc<AtomicBool>,
    result: mpsc::Receiver<Result<Matches<T>, String>>,
    forward: bool,
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl<T: Copy + Send + 'static> Find<T> {
    pub fn invalidate(&mut self) {
        self.task = None;
        self.matches = None;
        self.message.clear();
    }

    pub fn controls(&mut self, ui: &mut Ui<'_>, shortcut: bool) -> Option<bool> {
        self.controls_with_label(ui, shortcut, "查找全文")
    }

    pub fn controls_with_label(
        &mut self,
        ui: &mut Ui<'_>,
        shortcut: bool,
        label: &str,
    ) -> Option<bool> {
        if shortcut {
            self.open = true;
            self.focus = true;
        }
        let mut direction = None;
        ui.row().w_fill().px(16).py(6).gap(8).children(|ui| {
            if !self.open {
                if ui.button("查找").ghost().small().clicked() {
                    self.open = true;
                    self.focus = true;
                    ui.request_repaint();
                }
                return;
            }
            let input = ui
                .text_input(&mut self.query)
                .w_fill()
                .max_length(1024)
                .placeholder(label)
                .aria_label(label)
                .response();
            if std::mem::take(&mut self.focus) {
                ui.focus(&input);
            }
            if input.changed() {
                self.invalidate();
            }
            if ui
                .button("上一处")
                .outline()
                .small()
                .disabled(self.query.is_empty())
                .clicked()
            {
                direction = Some(false);
            }
            let next = ui
                .button("下一处")
                .outline()
                .small()
                .disabled(self.query.is_empty())
                .clicked();
            if !self.query.is_empty() && (input.submitted() || next) {
                direction = Some(true);
            }
            if ui.button("关闭查找").ghost().small().clicked()
                || input.focused() && ui.key_pressed(Key::Escape)
            {
                self.open = false;
                self.invalidate();
                ui.request_repaint();
                direction = None;
            }
        });
        direction
    }

    pub fn needs_search(&self) -> bool {
        self.matches.is_none()
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn step(&mut self, forward: bool) -> Option<Hit<T>> {
        let matches = self.matches.as_ref()?;
        let count = matches.hits.len();
        if count == 0 {
            return None;
        }
        self.current = if forward {
            (self.current + 1) % count
        } else {
            (self.current + count - 1) % count
        };
        matches.hits.get(self.current).copied()
    }

    pub fn accept(&mut self, result: Result<Matches<T>, String>, forward: bool) -> Option<Hit<T>> {
        match result {
            Ok(matches) => {
                self.current = if forward {
                    0
                } else {
                    matches.hits.len().saturating_sub(1)
                };
                let hit = matches.hits.get(self.current).copied();
                self.matches = Some(matches);
                self.message.clear();
                hit
            }
            Err(error) => {
                self.message = error;
                None
            }
        }
    }

    pub fn start(
        &mut self,
        ui: &Ui<'_>,
        forward: bool,
        run: impl FnOnce(&str, &AtomicBool) -> Result<Matches<T>, String> + Send + 'static,
    ) {
        if self.task.is_some() {
            return;
        }
        let query = self.query.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (tx, result) = mpsc::channel();
        let wake = ui.waker();
        self.message.clear();
        std::thread::spawn(move || {
            let result = run(&query, &worker_cancel);
            if !worker_cancel.load(Ordering::Relaxed) {
                let _ = tx.send(result);
                wake.wake();
            }
        });
        self.task = Some(Task {
            cancel,
            result,
            forward,
        });
    }

    pub fn poll(&mut self) -> Option<Hit<T>> {
        let task = self.task.as_ref()?;
        let result = match task.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err("查找任务中断。".into()),
        };
        let forward = task.forward;
        self.task = None;
        self.accept(result, forward)
    }

    pub fn current_hit(&self) -> Option<Hit<T>> {
        self.matches.as_ref()?.hits.get(self.current).copied()
    }

    pub fn location_summary(&self, ui: &mut Ui<'_>, location: impl FnOnce(Hit<T>) -> String) {
        if !self.open {
            return;
        }
        let label = if self.task.is_some() {
            "正在查找…".into()
        } else if !self.message.is_empty() {
            self.message.clone()
        } else if let Some(matches) = &self.matches {
            if let Some(hit) = self.current_hit() {
                let suffix = if matches.capped { "+" } else { "" };
                format!(
                    "{}/{}{suffix} · {}",
                    self.current + 1,
                    matches.hits.len(),
                    location(hit)
                )
            } else {
                "未找到匹配项。".into()
            }
        } else {
            return;
        };
        ui.row().w_fill().px(16).pb(6).children(|ui| {
            ui.text(label).muted();
        });
    }
}

impl Find {
    pub fn summary(&self, ui: &mut Ui<'_>, text: &str, first_line: u64, page: usize, utf16: bool) {
        if !self.open {
            return;
        }
        if self.task.is_some() || !self.message.is_empty() {
            let label = if self.task.is_some() {
                "正在查找…"
            } else {
                &self.message
            };
            ui.row().w_fill().px(16).pb(6).children(|ui| {
                ui.text(label).muted();
            });
        } else if let Some(matches) = &self.matches {
            if let Some(hit) = matches
                .hits
                .get(self.current)
                .filter(|hit| hit.page == page)
            {
                let at = if utf16 {
                    byte_offset(text, hit.offset)
                } else {
                    hit.offset
                };
                let end =
                    text.floor_char_boundary(at.saturating_add(self.query.len()).min(text.len()));
                let from = text.ceil_char_boundary(at.saturating_sub(72));
                let to = text.floor_char_boundary((end + 72).min(text.len()));
                let line = first_line
                    + text.as_bytes()[..at]
                        .iter()
                        .filter(|&&b| b == b'\n')
                        .count() as u64;
                let suffix = if matches.capped { "+" } else { "" };
                ui.row().w_fill().px(16).pb(6).gap(8).children(|ui| {
                    ui.text(format!(
                        "{}/{}{suffix} · 第 {line} 行",
                        self.current + 1,
                        matches.hits.len()
                    ))
                    .muted();
                    ui.rich_text::<()>(|t| {
                        t.text(text[from..at].replace('\n', " ↵ "));
                        t.bold(text[at..end].replace('\n', " ↵ "));
                        t.text(text[end..to].replace('\n', " ↵ "));
                    })
                    .w_fill();
                });
            } else {
                let message = if matches.hits.is_empty() {
                    "未找到匹配项。"
                } else {
                    "可用上一处或下一处查看匹配项。"
                };
                ui.row().w_fill().px(16).pb(6).children(|ui| {
                    ui.text(message).muted();
                });
            }
        }
    }
}

fn byte_offset(text: &str, utf16: usize) -> usize {
    if text.is_ascii() {
        return utf16.min(text.len());
    }
    let mut units = 0;
    for (offset, ch) in text.char_indices() {
        if units >= utf16 {
            return offset;
        }
        units += ch.len_utf16();
    }
    text.len()
}
