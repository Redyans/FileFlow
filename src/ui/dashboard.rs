//! 任务中心。表格只读，所有修改都经向导确认。
use super::*;
use egui::{pos2, vec2, Align2, Rect, StrokeKind, TextStyle};

#[derive(Clone, Copy, PartialEq)]
enum Tool {
    New,
    Edit,
    Copy,
    Delete,
    Preview,
    Start,
    Pause,
    Stop,
    Clock,
    Drive,
    Recover,
    Source,
    Target,
    Cloud,
    Up,
    Down,
}
impl Tool {
    fn title(self) -> &'static str {
        use Tool::*;
        match self {
            New => "新建任务",
            Edit => "修改任务",
            Copy => "复制任务",
            Delete => "删除任务",
            Preview => "预览变更",
            Start => "执行任务",
            Pause => "暂停",
            Stop => "停止",
            Clock => "定时自动",
            Drive => "虚拟盘",
            Recover => "文件恢复",
            Source => "源目录",
            Target => "目标目录",
            Cloud => "连接管理",
            Up => "云盘上传",
            Down => "云盘下载",
        }
    }
}
fn tool(ui: &mut Ui, id: Tool, enabled: bool, paused: bool, small: bool) -> bool {
    use Tool::*;
    let w = if small { 64. } else { 72. };
    let title = if id == Pause && paused {
        "继续"
    } else {
        id.title()
    };
    let primary = matches!(id, New | Start);
    let color = match id {
        Start | Up | Copy => green(),
        Stop | Delete => red(),
        Clock | Source | Target | Pause => amber(),
        _ => blue(),
    };
    let (r, res) = ui.allocate_exact_size(
        vec2(w, 44.),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    res.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, title));
    let p = ui.painter();
    let color = if enabled {
        color
    } else {
        Color::from_rgb(93, 101, 115)
    };
    if enabled && (res.hovered() || res.has_focus() || primary) {
        p.rect_filled(
            r,
            5.,
            if res.is_pointer_button_down_on() {
                sel()
            } else if res.hovered() || res.has_focus() {
                Color::from_rgb(44, 66, 85)
            } else {
                color.gamma_multiply(0.10)
            },
        );
    }
    let c = pos2(r.center().x, r.top() + 13.);
    let point = |x: f32, y: f32| c + vec2(x, y);
    let pen = Stroke::new(1.75_f32, color);
    let line = |a, b| {
        p.line_segment([a, b], pen);
    };
    let rect = |x, y, w, h| {
        p.rect_stroke(
            Rect::from_min_size(point(x, y), vec2(w, h)),
            2.,
            pen,
            StrokeKind::Inside,
        );
    };
    let fill = |x, y, w, h| {
        p.rect_filled(Rect::from_min_size(point(x, y), vec2(w, h)), 2., color);
    };
    match id {
        New => {
            rect(-9., -10., 18., 20.);
            line(point(-5., 0.), point(5., 0.));
            line(point(0., -5.), point(0., 5.));
        }
        Edit => {
            rect(-10., -7., 17., 17.);
            p.line_segment(
                [point(-3., 3.), point(9., -9.)],
                Stroke::new(3.5_f32, color),
            );
            p.circle_filled(point(-4., 4.), 1.2, color);
        }
        Copy => {
            rect(-10., -10., 15., 15.);
            p.rect_filled(
                Rect::from_min_size(point(-5., -5.), vec2(15., 15.)),
                2.,
                panel(),
            );
            rect(-5., -5., 15., 15.);
        }
        Delete => {
            rect(-7., -5., 14., 15.);
            line(point(-10., -7.), point(10., -7.));
            line(point(-3., -10.), point(3., -10.));
            for x in [-2., 2.] {
                line(point(x, -2.), point(x, 6.));
            }
        }
        Preview => {
            p.circle_stroke(point(-2., -2.), 7.5, pen);
            p.line_segment(
                [point(3., 3.), point(10., 10.)],
                Stroke::new(2.5_f32, color),
            );
        }
        Start | Pause if id == Start || paused => {
            p.add(egui::Shape::convex_polygon(
                vec![point(-6., -10.), point(11., 0.), point(-6., 10.)],
                color,
                Stroke::NONE,
            ));
        }
        Pause => {
            fill(-6., -8., 4., 16.);
            fill(3., -8., 4., 16.);
        }
        Stop => fill(-8., -8., 16., 16.),
        Drive => {
            rect(-11., -2., 22., 11.);
            line(point(-10., -2.), point(-7., -9.));
            line(point(-7., -9.), point(7., -9.));
            line(point(7., -9.), point(10., -2.));
            fill(-7., 2., 7., 2.);
            p.circle_filled(point(6., 3.), 1.6, color);
        }
        Clock => {
            p.circle_stroke(c, 9.5, pen);
            line(c, point(0., -6.));
            line(c, point(5., 3.));
        }
        Recover => {
            rect(-7., -10., 16., 20.);
            p.line_segment([point(-1., -4.), point(-9., 2.)], pen);
            line(point(-9., 2.), point(-1., 7.));
            line(point(-9., 2.), point(5., 2.));
        }
        Source | Target => {
            rect(-11., -6., 22., 15.);
            rect(-11., -9., 10., 6.);
            if id == Target {
                line(point(-5., 1.), point(5., 1.));
                line(point(1., -3.), point(5., 1.));
                line(point(1., 5.), point(5., 1.));
            }
        }
        Cloud => {
            p.circle_stroke(point(-5., 2.), 6., pen);
            p.circle_stroke(point(1., -2.), 7., pen);
            p.circle_stroke(point(6., 3.), 5., pen);
            fill(-5., -2., 12., 10.);
        }
        Up | Down => {
            let s = if id == Up { 1. } else { -1. };
            line(point(0., -10. * s), point(0., 5. * s));
            for x in [-6., 6.] {
                line(point(0., -10. * s), point(x, -4. * s));
            }
            line(point(-9., 9. * s), point(9., 9. * s));
        }
        _ => {}
    }
    p.text(
        pos2(c.x, r.bottom() - 8.),
        Align2::CENTER_CENTER,
        title,
        egui::FontId::proportional(if small { 12. } else { 13. }),
        if enabled { text() } else { color },
    );
    let hint = match id {
        New => "新建任务  Ctrl+N",
        Preview => "预览变更  F5",
        Start => "直接执行，替换或隔离前保留旧版。有预览时执行当前清单  Ctrl+Enter",
        Pause => "通用连接会在当前批次结束后暂停",
        Stop => "停止当前任务  Esc",
        Source => "浏览并更改源目录",
        Target => "浏览并更改目标目录",
        Drive => "为当前任务配置「此电脑」中的虚拟盘",
        _ => title,
    };
    res.on_hover_text(hint).clicked() && enabled
}
impl App {
    pub(super) fn can_start(&self) -> bool {
        let job = self.job();
        self.work.is_none()
            && self.queue.find(job).is_none()
            && !job.source.path.trim().is_empty()
            && !job.target.path.trim().is_empty()
    }
    pub(super) fn duplicate(&mut self) {
        let mut j = self.job().clone();
        j.name += " 副本";
        j.approved.clear();
        j.virtual_drive = None;
        self.fresh(j)
    }
    pub(super) fn ribbon(&mut self, ui: &mut Ui) {
        use Tool::*;
        let active = self.work.is_some();
        let current = self
            .work
            .as_ref()
            .map(|w| w.ctrl.as_ref())
            .or_else(|| self.queue.find(self.job()).and_then(|e| e.ctrl()));
        let paused = current.is_some_and(|c| c.paused());
        let small = ui.available_width() < 1170.;
        let mut click = None;
        let mut open = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.;
            // Keep routine actions visible. Low-frequency task maintenance is grouped below.
            let groups = [
                &[New, Edit][..],
                &[Preview, Start, Pause, Stop],
                &[Drive, Up, Down, Cloud],
            ];
            let mut more = Vec::new();
            for (i, g) in groups.into_iter().enumerate() {
                if i > 0 {
                    ui.add_space(4.);
                    ui.separator();
                    ui.add_space(4.);
                }
                for &id in g {
                    let enabled = match id {
                        Pause | Stop => current.is_some(),
                        Drive | Edit | Delete | Source | Target | Clock | Preview
                            if self.queue.find(self.job()).is_some() =>
                        {
                            false
                        }
                        Start => self.can_start(),
                        _ => !active,
                    };
                    if ui.available_width()
                        < if crate::virtual_drive::mapping(self.job()).is_some() {
                            168.
                        } else {
                            124.
                        }
                    {
                        more.push((id, enabled));
                        continue;
                    }
                    if tool(ui, id, enabled, paused, small) {
                        click = Some(id);
                    }
                }
            }
            more.extend(
                [Copy, Delete, Clock, Recover, Source, Target]
                    .into_iter()
                    .map(|id| {
                        let enabled = !active && self.queue.find(self.job()).is_none();
                        (id, enabled)
                    }),
            );
            if !more.is_empty() {
                ui.menu_button("更多", |ui| {
                    for (id, enabled) in more {
                        if ui.add_enabled(enabled, Button::new(id.title())).clicked() {
                            click = Some(id);
                            ui.close()
                        }
                    }
                });
            }
            open = self.drive_button(ui);
        });
        if let Some(id) = click {
            match id {
                New => self.new_job(),
                Edit => self.modify(0),
                Copy => self.duplicate(),
                Delete => self.dialog = Dialog::Remove,
                Preview => self.preview(),
                Start => self.confirm(),
                Pause => {
                    if let Some(c) = current {
                        c.pause(!paused)
                    }
                }
                Stop => {
                    if let Some(c) = current {
                        c.cancel()
                    }
                }
                Clock => self.modify(4),
                Drive => self.modify(wizard::DRIVE),
                Recover => self.open_picker(false, true),
                Source => self.modify(1),
                Target => self.modify(2),
                Up => self.quick(true),
                Down => self.quick(false),
                Cloud => self.connections(),
            }
        } else if open {
            self.open_drive();
        }
    }
    pub(super) fn inspector(&mut self, ui: &mut Ui) {
        ScrollArea::vertical().id_salt("inspector").show(ui, |ui| {
            ui.horizontal(|ui| {
                heading(ui, "任务属性");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("收起")
                        .on_hover_text("可在「视图」菜单重新打开")
                        .clicked()
                    {
                        self.properties = false
                    }
                });
            });
            ui.separator();
            let j = &self.settings.jobs[self.settings.chosen];
            let (record, armed) = self.history.status(j);
            trim(ui, &j.name, blue());
            for (title, e) in [("源", &j.source), ("目标", &j.target)] {
                ui.add_space(3.);
                ui.weak(format!("{title}  ·  {}", e.kind.label()));
                trim(
                    ui,
                    if e.path.is_empty() {
                        "待选择"
                    } else {
                        &e.path
                    },
                    text(),
                );
            }
            ui.add_space(5.);
            ui.separator();
            let mut prop = |name: &str, v: String, color: Color| {
                ui.horizontal(|ui| {
                    ui.weak(name);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        trim(ui, &v, color)
                    });
                });
            };
            prop("方式", j.mode.label().into(), text());
            prop(
                "并发文件",
                format!("{}{}", if j.adaptive { "动态 ≤ " } else { "" }, j.ceiling()),
                text(),
            );
            prop(
                "深度校验",
                if j.verify { "已开启" } else { "关闭" }.into(),
                if j.verify { green() } else { dim() },
            );
            prop("执行计划", j.trigger.label().into(), text());
            prop(
                "下一次",
                self.scheduled.next_text(j),
                if armed { green() } else { dim() },
            );
            prop("旧版保留", "始终开启".into(), green());
            prop(
                "文件过滤",
                if j.include.is_empty() && j.exclude.is_empty() && !j.root_only {
                    "全部"
                } else {
                    "已设置"
                }
                .into(),
                text(),
            );
            if let Some(r) = record {
                ui.separator();
                ui.weak("最近执行");
                ui.label(platform::display_time(r.timestamp_unix_ms));
                ui.label(format!("{}  ·  {} 项", r.result, r.completed_count));
            }
            ui.add_space(8.);
            if ui
                .add_enabled(
                    self.work.is_none() && self.queue.find(self.job()).is_none(),
                    Button::new("修改任务…").min_size(vec2(ui.available_width(), 29.)),
                )
                .clicked()
            {
                self.modify(0)
            }
            ui.separator();
            ui.weak("云盘与服务器");
            if self.accounts.loaded && self.accounts.count() > 0 {
                trim(
                    ui,
                    &format!("已保存 {} 个连接", self.accounts.count()),
                    green(),
                )
            } else {
                ui.weak("选择网盘、对象存储或网络服务");
            }
            if ui
                .add_enabled(
                    self.work.is_none(),
                    Button::new("连接管理…").min_size(vec2(ui.available_width(), 29.)),
                )
                .clicked()
            {
                self.connections()
            }
        });
    }
    pub(super) fn job_table(&mut self, ui: &mut Ui) {
        let w = ui.available_width() - 12.;
        let h = ui.available_height();
        let path_col = ((w - 550.) * 0.5).max(112.);
        let widths = [132., path_col, 94., path_col, 155., 84., 85.];
        let width = widths.iter().sum::<f32>();
        let titles = [
            "任务名称",
            "源目录",
            "方式",
            "目标目录",
            "上次执行结束时间",
            "执行结果",
            "下次执行",
        ];
        let mut select = None;
        let mut edit = false;
        let enabled = self.work.is_none();
        ScrollArea::horizontal()
            .id_salt("table-horizontal")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_min_width(width);
                let (r, _) = ui.allocate_exact_size(vec2(width, 31.), egui::Sense::hover());
                ui.painter().rect_filled(r, 0., title());
                let mut x = r.left();
                for (name, w) in titles.iter().zip(widths) {
                    ui.painter().text(
                        pos2(x + 11., r.center().y),
                        Align2::LEFT_CENTER,
                        *name,
                        TextStyle::Small.resolve(ui.style()),
                        dim(),
                    );
                    x += w;
                    ui.painter().line_segment(
                        [pos2(x, r.top() + 7.), pos2(x, r.bottom() - 7.)],
                        Stroke::new(1_f32, line()),
                    );
                }
                ui.spacing_mut().item_spacing.y = 0.;
                ScrollArea::vertical()
                    .id_salt("job-table")
                    .max_height((h - 44.).max(54.))
                    .show_rows(ui, 34., self.settings.jobs.len(), |ui, range| {
                        for i in range {
                            let j = &self.settings.jobs[i];
                            let (record, armed) = self.history.status(j);
                            let active = self.settings.chosen == i;
                            let (r, res) =
                                ui.allocate_exact_size(vec2(width, 34.), egui::Sense::click());
                            res.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::SelectableLabel,
                                    enabled,
                                    &j.name,
                                )
                            });
                            let p = ui.painter();
                            if active || res.hovered() || i % 2 == 1 {
                                p.rect_filled(
                                    r,
                                    0.,
                                    if active {
                                        sel()
                                    } else if res.hovered() {
                                        panel()
                                    } else {
                                        title()
                                    },
                                );
                            }
                            let item = self.queue.find(j);
                            let running = item.is_some();
                            let result = if let Some(entry) = item {
                                entry.state()
                            } else {
                                record.map(|r| r.result.as_str()).unwrap_or("未执行")
                            };
                            let last = record
                                .map(|r| platform::display_time(r.timestamp_unix_ms))
                                .unwrap_or("—".into());
                            let endpoint = |e: &End| match e.kind {
                                _ if e.path.is_empty() => "双击设置目录".to_string(),
                                Kind::Baidu => format!("百度网盘  {}", e.path),
                                Kind::AliPan | Kind::P115 => {
                                    format!("{}  {}", e.kind.label(), e.path)
                                }
                                _ => e.path.clone(),
                            };
                            let fields = [
                                crate::virtual_drive::mapping(j).map_or_else(
                                    || j.name.clone(),
                                    |m| format!("{}:  {}", m.letter(), j.name),
                                ),
                                endpoint(&j.source),
                                j.mode.label().into(),
                                endpoint(&j.target),
                                last,
                                result.into(),
                                self.scheduled.next_text(j),
                            ];
                            let mut x = r.left();
                            for (k, (value, col)) in fields.into_iter().zip(widths).enumerate() {
                                let color = match k {
                                    2 => {
                                        if j.mode == JobMode::Mirror {
                                            amber()
                                        } else {
                                            blue()
                                        }
                                    }
                                    5 => {
                                        if running {
                                            blue()
                                        } else if record.is_some_and(|r| r.level == "WARN") {
                                            amber()
                                        } else if record.is_some() {
                                            green()
                                        } else {
                                            dim()
                                        }
                                    }
                                    1 | 3 if value == "双击设置目录" => dim(),
                                    _ => text(),
                                };
                                let left = if k == 0 { 23. } else { 10. };
                                let mut job = egui::text::LayoutJob::simple_singleline(
                                    value,
                                    egui::FontId::proportional(if k == 4 { 12. } else { 13. }),
                                    color,
                                );
                                job.wrap =
                                    egui::text::TextWrapping::truncate_at_width(col - left - 4.);
                                let g = p.layout_job(job);
                                p.galley(pos2(x + left, r.center().y - g.size().y * 0.5), g, color);
                                x += col;
                            }
                            p.circle_filled(
                                pos2(r.left() + 12., r.center().y),
                                3.5,
                                if armed {
                                    green()
                                } else if active {
                                    blue()
                                } else {
                                    dim()
                                },
                            );
                            if res.clicked() && enabled {
                                select = Some(i);
                                edit = res.double_clicked();
                            }
                            if res.hovered() {
                                res.on_hover_text(format!(
                                    "{}\n源  {}\n目标  {}\n双击修改任务",
                                    j.name, j.source.path, j.target.path
                                ));
                            }
                        }
                    });
            });
        if let Some(i) = select {
            if self.settings.chosen != i {
                self.settings.chosen = i;
                self.clear();
                self.info("已切换任务")
            }
            if self.queue.find(self.job()).is_some() {
                self.page = Page::Transfers;
                return;
            }
            if edit {
                self.modify(0)
            }
        }
    }
}
