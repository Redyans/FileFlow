use super::*;
use crate::{
    preview::{Details, EMPTY, LOCK, PROTECTED},
    Control,
};
use std::time::Instant;

const HEIGHT: f32 = 23.;

fn ink(action: &str) -> Color {
    if action.contains("冲突") || action == EMPTY {
        red()
    } else if action.contains("隔离") || action.contains("替换") || action == PROTECTED {
        amber()
    } else if matches!(action, "跳过" | "已过滤" | "仅目标端" | LOCK | "一致") {
        dim()
    } else if matches!(action, "待云端核对" | "待校验") {
        blue()
    } else if action.starts_with("初步·空文件") {
        red()
    } else if action.starts_with("初步·") {
        blue()
    } else if action.contains("扫描") || action.contains("下载") || action.contains("回源") {
        blue()
    } else {
        green()
    }
}

fn table_row(ui: &mut Ui, index: Option<usize>, status: &str, path: &str, bytes: &str, tag: &str) {
    let (r, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), HEIGHT),
        egui::Sense::hover(),
    );
    let pen = ui.painter();
    let head = index.is_none();
    let hover = !head && response.hovered();
    if head || hover || index.is_some_and(|i| i % 2 == 0) {
        pen.rect_filled(
            r,
            3.,
            if head {
                panel()
            } else if hover {
                sel()
            } else {
                title()
            },
        );
    }
    let font = egui::TextStyle::Body.resolve(ui.style());
    let draw = |x: f32, align: egui::Align2, s: &str, color: Color| {
        pen.text(
            egui::pos2(x, r.center().y),
            align,
            s,
            font.clone(),
            if head { dim() } else { color },
        );
    };
    let left = egui::Align2::LEFT_CENTER;
    let right = egui::Align2::RIGHT_CENTER;
    let start = r.left() + 122.;
    let end = r.right() - 204.;
    draw(r.left() + 9., left, status, ink(status));
    if end > start {
        pen.with_clip_rect(egui::Rect::from_min_max(
            egui::pos2(start, r.top()),
            egui::pos2(end, r.bottom()),
        ))
        .text(
            egui::pos2(start, r.center().y),
            left,
            path,
            font.clone(),
            if head { dim() } else { text() },
        );
    }
    draw(r.right() - 111., right, bytes, dim());
    draw(
        r.right() - 9.,
        right,
        tag,
        if tag == "待执行" { blue() } else { dim() },
    );
    if hover {
        response.on_hover_ui(|ui| {
            ui.set_max_width(510.);
            ui.label(path);
            match status {
                EMPTY => {
                    ui.weak("百度无法上传空文件。两端同路径的原件都会保留。");
                }
                LOCK => {
                    ui.weak("已排除 .lock_* 临时锁文件。可在文件过滤中关闭。");
                }
                PROTECTED => {
                    ui.weak("没有可同步的源文件，保留目标。");
                }
                _ => {}
            }
        });
    }
}
pub(super) fn scanning(ui: &mut Ui, c: &Control, elapsed: Duration, selected: &mut usize) {
    let Some(m) = c.preview.get() else {
        ui.spinner();
        return;
    };
    let (stage, hint, n, counts, omitted) = {
        let f = m.lock().unwrap_or_else(|e| e.into_inner());
        (
            f.stage,
            f.hint.clone(),
            f.details.counts,
            [
                f.tabs[0].len(),
                f.tabs[1].len(),
                f.tabs[2].len(),
                f.tabs[3].len(),
            ],
            [
                f.tabs[0].omitted(),
                f.tabs[1].omitted(),
                f.tabs[2].omitted(),
                f.tabs[3].omitted(),
            ],
        )
    };
    let (done, bytes, scanned, failures) = c.progress();
    let (expected, _) = *c.expected.lock().unwrap();
    let active = c.rows();
    let has_transfer = active.iter().any(|row| {
        row.action.starts_with("上传")
            || row.action.starts_with("下载")
            || row.action.starts_with("复制")
    });
    let phase = if c.cancelled() {
        "正在停止"
    } else if c.paused() {
        "已暂停"
    } else if has_transfer && (stage.contains("比较") || stage.contains("扫描")) {
        "边核对边传输"
    } else if has_transfer {
        "传输中"
    } else if !active.is_empty() {
        "比较中"
    } else if stage.contains("比较") {
        "比较中"
    } else if stage.contains("扫描") || stage == "核对账号" {
        "扫描中"
    } else if stage.is_empty() {
        "准备中"
    } else {
        stage
    };
    ui.horizontal_wrapped(|ui| {
        ui.spinner();
        heading(ui, phase);
        ui.weak(format!("耗时 {}", format_duration(elapsed.as_secs_f64())));
        ui.separator();
        ui.label(format!("已扫描 {scanned}"));
        ui.label(format!("已比较 {}", n.compared));
        ui.colored_label(amber(), format!("待传输 {}", counts[2]));
        ui.colored_label(green(), format!("已完成 {done}"));
        if expected > 0 {
            ui.weak(format!("已确认 {expected} 项"));
        }
        let speed = bytes as f64 / elapsed.as_secs_f64().max(0.1);
        ui.colored_label(blue(), format!("{} /s", format_bytes(speed as u64)));
        if failures > 0 {
            ui.colored_label(red(), format!("失败 {failures}"));
        }
        if n.conflicts > 0 {
            ui.colored_label(red(), format!("冲突 {}", n.conflicts));
        }
    });
    let wait = c.wait_message();
    let current = if !wait.is_empty() {
        wait
    } else if !hint.is_empty() {
        hint
    } else {
        "蓝色「初步·」为当前候选，完整核对后才可执行".to_string()
    };
    trim(ui, &current, dim());
    ui.horizontal_wrapped(|ui| {
        for (index, (label, count)) in [
            ("已扫描", counts[0]),
            ("已比较", n.compared),
            ("待传输", counts[2]),
            ("已完成", counts[3]),
        ]
        .into_iter()
        .enumerate()
        {
            if ui
                .selectable_label(*selected == index, format!("{label} {count}"))
                .clicked()
            {
                *selected = index;
            }
        }
    });
    *selected = (*selected).min(3);
    let len = counts[*selected];
    if *selected == 1 {
        ui.weak(format!(
            "已核对 {} 项，仅显示 {} 项不一致或需要处理的资源",
            n.compared, len
        ));
    }
    table_row(
        ui,
        None,
        "状态",
        "相对路径 · 可滚动查看全部资源",
        "大小",
        "阶段",
    );
    if len == 0 {
        if *selected == 1 && n.compared > 0 {
            ui.weak("目前已比较的文件没有差异。");
        } else {
            ui.weak("当前页还没有资源记录…");
        }
        return;
    }
    if omitted[*selected] > 0 {
        ui.weak(format!(
            "列表达到内存保护上限，另有 {} 项未显示。可先按路径过滤任务。",
            omitted[*selected]
        ));
    }
    ScrollArea::vertical()
        .id_salt(("live_preview", *selected))
        .show_rows(ui, HEIGHT, len, |ui, range| {
            let visible: Vec<_> = {
                let f = m.lock().unwrap_or_else(|e| e.into_inner());
                range
                    .clone()
                    .filter_map(|i| f.tabs[*selected].get(i).cloned())
                    .collect()
            };
            for (i, row) in range.zip(visible) {
                table_row(
                    ui,
                    Some(i),
                    row.action,
                    &row.name,
                    &format_bytes(row.bytes),
                    row.stage,
                );
            }
        });
}

const KINDS: [&str; 9] = [
    "全部",
    "待执行",
    "上传",
    "下载",
    "替换",
    "隔离",
    "跳过",
    "空文件",
    "锁文件",
];
#[derive(Default)]
pub(super) struct PreviewView {
    details: Details,
    kind: usize,
    search: String,
    keyword: String,
    next: usize,
    index: Vec<usize>,
    actions: usize,
    reset_scroll: bool,
}
impl PreviewView {
    pub fn finish(&mut self, details: Details) {
        *self = Self {
            details,
            reset_scroll: true,
            ..Self::default()
        };
    }
    fn reset(&mut self) {
        self.index.clear();
        self.next = 0;
        self.keyword = self.search.trim().to_lowercase().replace('\\', "/");
        self.reset_scroll = true;
    }
    fn row<'a>(&'a self, p: &'a Plan, i: usize) -> (&'a str, &'a str, u64) {
        if i < self.actions {
            return p.row(i);
        }
        let r = &self.details.rows[i - self.actions];
        (r.action, &r.name, r.bytes)
    }
    fn accepts(&self, p: &Plan, i: usize, scratch: &mut String) -> bool {
        let (action, path, _) = self.row(p, i);
        let matches = match self.kind {
            1 => i < self.actions,
            2 => action.starts_with("上传"),
            3 => action.starts_with("下载"),
            4 => action.contains("替换"),
            5 => action.contains("隔离"),
            6 => i >= self.actions,
            7 => action == EMPTY,
            8 => action == LOCK,
            _ => true,
        };
        matches && keyword_matches(path, &self.keyword, scratch)
    }
    fn advance(&mut self, p: &Plan, total: usize) -> bool {
        let started = Instant::now();
        let mut scratch = String::new();
        while self.next < total {
            let i = self.next;
            if self.accepts(p, i, &mut scratch) {
                self.index.push(i);
            }
            self.next += 1;
            if self.next % 128 == 0 && started.elapsed() >= Duration::from_millis(2) {
                break;
            }
        }
        self.next < total
    }
    pub fn show(&mut self, ui: &mut Ui, p: &Plan, t: Totals) {
        let count = self.details.counts;
        let mut changed = self.actions != t.count;
        self.actions = t.count;
        let before = self.kind;
        ui.horizontal_wrapped(|ui| {
            badge(ui, &format!("待执行 {} 项", t.count), blue());
            ui.label(format_bytes(t.bytes));
            if count.compared > 0 {
                ui.weak(format!(
                    "已比较 {} 项，已隐藏一致项 {}",
                    count.compared, count.same
                ));
            }
            ui.separator();
            for (kind, label, n, color) in [
                (4, "替换", t.replaced, amber()),
                (5, "隔离", t.isolated, amber()),
                (7, "空文件", count.empty, red()),
                (8, "锁文件", count.locks, amber()),
                (6, "过滤/保护", count.skipped, dim()),
            ] {
                if n > 0
                    && ui
                        .selectable_label(
                            self.kind == kind,
                            RichText::new(format!("{label} {n}")).color(color),
                        )
                        .clicked()
                {
                    self.kind = if self.kind == kind { 0 } else { kind };
                }
            }
            if t.conflicts > 0 {
                ui.colored_label(red(), format!("冲突 {} 项待处理", t.conflicts));
            }
        });
        if p.is_retry() {
            ui.colored_label(
                amber(),
                "仅核对上次失败的文件。执行任务只处理下列差异，按 F5 可重新核对整个任务。",
            );
        }
        if self.details.omitted > 0 {
            ui.colored_label(
                amber(),
                format!(
                    "为限制内存，省略 {} 条非执行明细。所有待执行项均可查看。",
                    self.details.omitted
                ),
            );
        }
        if t.count == 0 && self.details.rows.is_empty() {
            ui.weak(if t.conflicts > 0 {
                "请在「冲突」中选择要保留的文件。"
            } else {
                "两端没有待传输的变更。"
            });
            return;
        }
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("preview_kind")
                .width(97.)
                .selected_text(KINDS[self.kind])
                .show_ui(ui, |ui| {
                    for (i, kind) in KINDS.iter().enumerate() {
                        ui.selectable_value(&mut self.kind, i, *kind);
                    }
                });
            changed |= ui
                .add_sized(
                    [220., 25.],
                    TextEdit::singleline(&mut self.search).hint_text("搜索文件名或相对路径"),
                )
                .changed();
            if !self.search.is_empty() || self.kind != 0 {
                if ui.button("清除筛选").clicked() {
                    self.search.clear();
                    self.kind = 0;
                    changed = true;
                }
                ui.weak("筛选仅改变显示，执行包含全部待执行项");
            } else {
                let info = p.scan_summary();
                if !info.is_empty() {
                    trim(ui, &info, dim());
                }
            }
        });
        if changed || before != self.kind {
            self.reset();
        }
        let total = self.actions + self.details.rows.len();
        // These categories already form contiguous ranges in the plan.
        let range = match (self.keyword.is_empty(), self.kind) {
            (true, 0) => Some(0..total),
            (true, 1) => Some(0..self.actions),
            (true, 6) => Some(self.actions..total),
            _ => None,
        };
        let partial = range.is_none() && self.advance(p, total);
        if partial {
            ui.ctx().request_repaint();
        }
        let n = range.as_ref().map_or(self.index.len(), |r| r.len());
        let suffix = if partial { " · 筛选中" } else { "" };
        table_row(
            ui,
            None,
            "操作",
            &format!("相对路径  ·  {n} 项{suffix}"),
            "大小",
            "状态",
        );
        if n == 0 && !partial {
            ui.weak("没有符合当前筛选条件的文件。");
        }
        let mut scroll = ScrollArea::vertical().id_salt("preview_result");
        if std::mem::take(&mut self.reset_scroll) {
            scroll = scroll.vertical_scroll_offset(0.);
        }
        scroll.show_rows(ui, HEIGHT, n, |ui, visible| {
            for i in visible {
                let id = range
                    .as_ref()
                    .map_or_else(|| self.index[i], |r| r.start + i);
                let (action, path, bytes) = self.row(p, id);
                let state = if id < self.actions {
                    "待执行"
                } else {
                    "已跳过"
                };
                table_row(ui, Some(i), action, path, &format_bytes(bytes), state);
            }
        });
    }
}

fn keyword_matches(path: &str, keyword: &str, scratch: &mut String) -> bool {
    if keyword.is_empty() {
        return true;
    }
    // Unicode final sigma is context-sensitive. Preserve str::to_lowercase
    // for that case, and reuse one buffer per frame for the usual paths.
    if path.contains('Σ') {
        return path.to_lowercase().replace('\\', "/").contains(keyword);
    }
    scratch.clear();
    for ch in path.chars() {
        match ch {
            '\\' => scratch.push('/'),
            c if c.is_ascii() => scratch.push(c.to_ascii_lowercase()),
            c => scratch.extend(c.to_lowercase()),
        }
    }
    scratch.contains(keyword)
}

#[test]
fn normalized_keywords_match_mixed_separators_and_unicode_lowercase() {
    let mut scratch = String::new();
    for path in [
        r"第 001 组\资源 A.BIN",
        r"FOLDER\子目录/a.txt",
        "ΠΟΣ",
        "İ/ǅ.txt",
        "",
    ] {
        let reference = path.to_lowercase().replace('\\', "/");
        for key in [
            "/资源 a.",
            "folder/子目录/a",
            "πος",
            "i\u{307}/ǆ",
            "xyz",
            "",
            "目录",
        ] {
            assert_eq!(
                keyword_matches(path, key, &mut scratch),
                reference.contains(key)
            );
        }
    }
}

#[cfg(test)]
mod large_tree_tests {
    use super::*;
    use crate::{core, engine};
    use std::{fs, path::PathBuf, time::SystemTime};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "FileFlow preview 65000 {} {}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    #[ignore = "large synthetic tree; run alone with --release --ignored --nocapture"]
    fn scans_and_filters_65000_file_preview() {
        const COUNT: usize = 65_000;
        let scratch = Scratch::new();
        let source = scratch.0.join("源");
        let target = scratch.0.join("目标");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&target).unwrap();
        let started = Instant::now();
        for group in 0..100 {
            let dir = source.join(format!("第 {group:03} 组"));
            fs::create_dir_all(&dir).unwrap();
            for item in 0..650 {
                fs::File::create(dir.join(format!("资源 {item:04}.bin"))).unwrap();
            }
        }
        let generated = started.elapsed();
        let ctrl = Control::default();
        ctrl.enable_preview();
        let started = Instant::now();
        let local = core::build_plan_cancelable(
            &source,
            &target,
            core::JobMode::Backup,
            &core::FilterRules::default(),
            false,
            &ctrl,
        )
        .unwrap();
        let scanned = started.elapsed();
        assert_eq!(local.operations.len(), COUNT);
        let plan = engine::Plan::Local(local);
        let totals = plan.totals();
        let mut view = PreviewView::default();
        view.finish(ctrl.take_details());
        view.actions = totals.count;
        view.search = "第 099 组/资源 0649.bin".into();
        view.reset();
        let total = totals.count + view.details.rows.len();
        let started = Instant::now();
        while view.advance(&plan, total) {}
        let filtered = started.elapsed();
        assert_eq!(view.index.len(), 1);
        assert_eq!(view.row(&plan, view.index[0]).1, r"第 099 组\资源 0649.bin");
        println!(
            "65,000 local files: create={generated:?}, scan-and-live-preview={scanned:?}, search-filter={filtered:?}, rows={}, recent={}, omitted={}",
            totals.count,
            ctrl.preview_rows().len(),
            view.details.omitted
        );
    }
}
