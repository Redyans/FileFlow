use super::*;
use egui::{Align, ComboBox, Frame, Layout, Margin};
fn bar(color: Color, x: i8, y: i8) -> Frame {
    Frame::new()
        .fill(color)
        .inner_margin(Margin::symmetric(x, y))
}
pub(super) fn verify_tip(mode: JobMode) -> &'static str {
    if mode == JobMode::TwoWay {
        "开启后可发现同时间的内容差异，需手动处理冲突。云端校验会消耗下载流量。"
    } else {
        "本地采用 BLAKE3，云端会额外回读并消耗下载流量。"
    }
}
pub(super) fn mode_tip(mode: JobMode) -> &'static str {
    match mode {
        JobMode::Backup => "仅复制新增或变化的文件，保留目标端的其他文件。",
        JobMode::Full => "重新复制全部匹配文件。旧文件会保留在版本区，占用额外空间。",
        JobMode::TwoWay => {
            "补齐两端缺失文件，不传播删除。同路径只按修改时间选较新版本，默认同时间跳过，时间缺失时手动选择。"
        }
        JobMode::Mirror => "以源为准，目标端多出的文件将移入版本区。请仔细核对方向。",
    }
}
impl App {
    pub(super) fn inputs(&mut self, ctx: &Context) {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            if let Some(w) = &self.work {
                w.ctrl.cancel();
            } else if self.dialog != Dialog::None {
                self.close_dialog();
            } else if self.wizard.is_some() {
                self.cancel_wizard();
                return;
            } else if self.plan.is_some() {
                self.clear();
                self.info("已关闭预览");
            } else if let Some(c) = self.queue.find(self.job()).and_then(|e| e.ctrl()) {
                c.cancel()
            }
        }
        if self.work.is_some() || self.dialog != Dialog::None {
            return;
        }
        if self.wizard.is_some() {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, Key::S)) {
                self.finish_wizard(false);
                return;
            }
            let first = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone()));
            if let Some(p) = first {
                let source = self.wizard.as_ref().unwrap().step != 2;
                self.assign(source, End::local(p.display().to_string()));
            }
            return;
        }
        let dropped = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .take(2)
                .collect::<Vec<_>>()
        });
        if !dropped.is_empty() {
            if dropped.len() == 1 && self.queue.find(self.job()).is_none() {
                let use_source =
                    self.job().source.path.is_empty() || !self.job().target.path.is_empty();
                self.assign(use_source, End::local(dropped[0].display().to_string()))
            } else {
                Self::import(&mut self.settings, dropped);
                self.clear();
            }
            self.info("已接收拖放路径，请先确认源和目标");
        }
        let ctrl = |k| ctx.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, k));
        if ctrl(Key::S) && self.save() {
            self.info("任务已保存")
        }
        if ctrl(Key::O) {
            if self.queue.find(self.job()).is_some() {
                self.info("任务正在运行，请先新建任务")
            } else {
                self.pick_local(true, false)
            }
        } else if ctrl(Key::N) {
            self.new_job()
        } else if ctrl(Key::W) {
            self.clear();
            self.info("已关闭预览")
        } else if ctrl(Key::Enter) {
            self.confirm()
        } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::F5)) {
            self.preview()
        }
    }
    fn menu(&mut self, ui: &mut Ui) {
        let enabled = self.work.is_none();
        let unlocked = enabled && self.queue.find(self.job()).is_none();
        egui::MenuBar::new().ui(ui, |ui| {
            logo(ui);
            ui.label(RichText::new("FileFlow").size(17.).strong());
            ui.add_space(10.);
            ui.menu_button("文件", |ui| {
                ui.add_enabled_ui(enabled, |ui| {
                    if ui.button("新建任务       Ctrl+N").clicked() {
                        self.new_job();
                        ui.close()
                    }
                    if ui
                        .add_enabled(unlocked, Button::new("打开源目录    Ctrl+O"))
                        .clicked()
                    {
                        self.pick_local(true, false);
                        ui.close()
                    }
                    if ui
                        .add_enabled(unlocked, Button::new("打开源文件"))
                        .clicked()
                    {
                        self.pick_local(true, true);
                        ui.close()
                    }
                    if ui.button("保存任务       Ctrl+S").clicked() {
                        if self.save() {
                            self.info("任务已保存")
                        }
                        ui.close()
                    }
                });
                if ui
                    .add_enabled(!self.closing, Button::new("最小化到系统托盘"))
                    .on_hover_text("释放窗口资源，继续传输和监控。双击托盘图标恢复。")
                    .clicked()
                {
                    if self.prepare_tray() {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    ui.close()
                }
                if ui.button("退出").clicked() {
                    self.begin_exit();
                    ui.ctx().request_repaint();
                    ui.close()
                }
            });
            ui.menu_button("编辑", |ui| {
                ui.add_enabled_ui(unlocked, |ui| {
                    if ui.button("修改任务").clicked() {
                        self.modify(0);
                        ui.close()
                    }
                    if ui.button("交换源和目标").clicked() {
                        self.swap();
                        ui.close()
                    }
                    if ui.button("复制任务").clicked() {
                        self.duplicate();
                        ui.close()
                    }
                    if ui.button("移除任务…").clicked() {
                        self.dialog = Dialog::Remove;
                        ui.close()
                    }
                });
            });
            ui.menu_button("视图", |ui| {
                ui.checkbox(&mut self.properties, "显示任务属性");
                if ui.button("传输队列").clicked() {
                    self.page = Page::Transfers;
                    ui.close()
                }
                if ui.button("运行历史").clicked() {
                    self.page = Page::Records;
                    ui.close()
                }
                if ui.button("失败明细").clicked() {
                    self.page = Page::Issues;
                    ui.close()
                }
                if ui.button("恢复默认缩放").clicked() {
                    ui.ctx().set_zoom_factor(1.);
                    ui.close()
                }
            });
            ui.menu_button("传输", |ui| {
                ui.add_enabled_ui(enabled, |ui| {
                    if ui.button("预览变更    F5").clicked() {
                        self.preview();
                        ui.close()
                    }
                    if ui.button("开始执行    Ctrl+Enter").clicked() {
                        self.confirm();
                        ui.close()
                    }
                    if ui.button("从目标版本区恢复…").clicked() {
                        self.open_picker(false, true);
                        ui.close()
                    }
                    if ui.button("从源版本区恢复…").clicked() {
                        self.open_picker(true, true);
                        ui.close()
                    }
                });
            });
            ui.menu_button("设置", |ui| {
                ui.menu_button("启动与常驻", |ui| {
                    ui.label("关闭主窗口时");
                    for action in CloseAction::ALL {
                        if ui
                            .radio(self.settings.runtime.close_action == action, action.label())
                            .clicked()
                        {
                            if self.save_close_action(action) {
                                self.info(format!("关闭主窗口时 · {}", action.label()));
                            }
                            ui.close();
                        }
                    }
                });
                if ui
                    .add_enabled(enabled, Button::new("性能与常驻…"))
                    .clicked()
                {
                    self.open_preferences();
                    ui.close();
                }
                if ui
                    .add_enabled(unlocked, Button::new("虚拟盘设置…"))
                    .clicked()
                {
                    self.modify(wizard::DRIVE);
                    ui.close()
                }
                if ui.add_enabled(enabled, Button::new("连接管理")).clicked() {
                    self.connections();
                    ui.close()
                }
                if ui
                    .add_enabled(enabled, Button::new("并发、过滤与计划"))
                    .clicked()
                {
                    self.page = Page::Options;
                    ui.close()
                }
                ui.separator();
                let follow_changed = ui
                    .checkbox(&mut self.settings.follow_system, "跟随 Windows 外观")
                    .changed();
                if follow_changed {
                    style::refresh_theme(
                        ui.ctx(),
                        self.settings.light,
                        self.settings.follow_system,
                    );
                    self.save();
                    ui.close();
                }
                let mut startup = matches!(self.startup, Ok(Startup::On));
                if ui
                    .checkbox(&mut startup, "开机启动")
                    .on_hover_text("登录 Windows 后启动 FileFlow，恢复虚拟盘和已启用的计划")
                    .changed()
                {
                    self.startup = platform::startup(Some(startup));
                    match self.startup.clone() {
                        Ok(Startup::On) => {
                            self.info("已启用开机启动，登录 Windows 后自动恢复虚拟盘")
                        }
                        Ok(Startup::Off) => self.info("已关闭开机启动"),
                        Err(e) => self.bad(format!("无法更改开机启动，请检查当前用户权限。{e}")),
                        _ => {}
                    }
                }
                match &self.startup {
                    Ok(Startup::Moved) => {
                        ui.colored_label(amber(), "启动项指向旧位置");
                        if ui.button("修复启动路径").clicked() {
                            self.startup = platform::startup(Some(true))
                        }
                        if ui.button("移除旧启动项").clicked() {
                            self.startup = platform::startup(Some(false))
                        }
                    }
                    Err(e) => {
                        ui.colored_label(red(), e);
                    }
                    _ => {}
                }
            });
            ui.menu_button("帮助", |ui| {
                if ui.button("关于 FileFlow 与使用说明").clicked() {
                    self.dialog = Dialog::About;
                    ui.close()
                }
                if ui
                    .add_enabled(enabled, Button::new("选择云盘与授权…"))
                    .clicked()
                {
                    self.connections();
                    ui.close()
                }
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let current_light = style::is_light();
                let response = ui
                    .add_sized(egui::vec2(30., 28.), Button::new(""))
                    .on_hover_text(if self.settings.follow_system {
                        "跟随 Windows 外观，可在设置中改为手动切换"
                    } else if current_light {
                        "切换到暗色模式"
                    } else {
                        "切换到日间模式"
                    });
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        if current_light {
                            "切换到暗色模式"
                        } else {
                            "切换到日间模式"
                        },
                    )
                });
                let rect = response.rect;
                let center = rect.center();
                let painter = ui.painter();
                let tint = blue();
                if current_light {
                    painter.circle_filled(center + egui::vec2(-1., 0.), 7., tint);
                    painter.circle_filled(center + egui::vec2(3.5, -3.5), 6.2, title());
                } else {
                    painter.circle_filled(center, 5., tint);
                    for i in 0..8 {
                        let a = i as f32 * std::f32::consts::TAU / 8.;
                        let direction = egui::vec2(a.cos(), a.sin());
                        painter.line_segment(
                            [center + direction * 8., center + direction * 10.5],
                            Stroke::new(1.6_f32, tint),
                        );
                    }
                }
                if response.clicked() && !self.settings.follow_system {
                    self.settings.light = !current_light;
                    style::apply(ui.ctx(), self.settings.light);
                    if self.save() {
                        self.info(if self.settings.light {
                            "已切换到日间模式"
                        } else {
                            "已切换到暗色模式"
                        });
                    }
                }
                ui.label(
                    RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                        .small()
                        .color(dim()),
                );
                if self.queue.held() && ui.button("继续全部").clicked() {
                    self.pause_all(false);
                    self.info("已恢复传输与自动调度");
                }
                if ui.available_width() > 152.
                    && ui
                        .add_enabled(
                            enabled,
                            Button::new(self.settings.runtime.policy.preset.label()),
                        )
                        .on_hover_text("设置性能模式、限速和托盘")
                        .clicked()
                {
                    self.open_preferences();
                }
                if self.accounts.loaded && self.accounts.count() > 0 {
                    badge(
                        ui,
                        &format!("已保存 {} 个连接", self.accounts.count()),
                        green(),
                    )
                }
            });
        });
    }
    fn swap(&mut self) {
        if self.job().source.file {
            self.bad("目标必须为目录，请先把源改为目录");
            return;
        }
        let j = self.edit();
        std::mem::swap(&mut j.source, &mut j.target);
        if let Some(m) = j.virtual_drive.as_mut() {
            m.source = !m.source;
        }
        self.clear();
        self.info("方向已交换，请重新预览")
    }
    fn options(&mut self, ui: &mut Ui) {
        let j = self.edit();
        ScrollArea::vertical().id_salt("options").show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("传输并发");
                ui.add(
                    egui::Slider::new(&mut j.workers, 0..=32).custom_formatter(|n, _| {
                        if n == 0. {
                            "自动".to_string()
                        } else {
                            format!("{}", n as usize)
                        }
                    }),
                );
                ui.weak("机械盘建议 2–4，SSD 可提高。百度最多 8 个文件并行。");
            });
            Self::advanced(ui, j);
            ui.checkbox(&mut j.delay_locked, "文件被占用时先传其他文件，再延迟补传");
            ui.horizontal_wrapped(|ui| {
                ui.label("执行计划");
                ComboBox::from_id_salt("trigger")
                    .selected_text(j.trigger.label())
                    .show_ui(ui, |ui| {
                        for trigger in [
                            Trigger::Manual,
                            Trigger::Startup,
                            Trigger::Daily,
                            Trigger::Weekly,
                            Trigger::Monthly,
                            Trigger::Minutes,
                            Trigger::Watch,
                            Trigger::Usb,
                        ] {
                            ui.selectable_value(&mut j.trigger, trigger, trigger.label());
                        }
                    });
                match j.trigger {
                    Trigger::Minutes => {
                        ui.add(
                            egui::DragValue::new(&mut j.minutes)
                                .range(1..=43200)
                                .suffix(" 分钟"),
                        );
                    }
                    Trigger::Daily | Trigger::Weekly | Trigger::Monthly => {
                        Self::calendar(ui, j);
                        ui.add(
                            egui::DragValue::new(&mut j.hour)
                                .range(0..=23)
                                .suffix(" 时"),
                        );
                        ui.add(
                            egui::DragValue::new(&mut j.minute)
                                .range(0..=59)
                                .suffix(" 分"),
                        );
                    }
                    Trigger::Usb => {
                        ui.selectable_value(&mut j.device_target, false, "监控源盘");
                        ui.selectable_value(&mut j.device_target, true, "监控目标盘");
                    }
                    Trigger::Watch => {
                        ui.weak("监控本地源文件变化，适用于单向任务。");
                    }
                    _ => {}
                }
                if j.armed() {
                    badge(ui, "已启用", green())
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut j.root_only, "不进入子目录");
                ui.checkbox(&mut j.verify, "深度校验")
                    .on_hover_text(verify_tip(j.mode));
                ui.label("自动重试");
                ui.add(
                    egui::DragValue::new(&mut j.retries)
                        .range(0..=8)
                        .suffix(" 次"),
                );
            });
            if j.has(Kind::Baidu) {
                ui.checkbox(
                    &mut j.ignore_locks,
                    "排除 .lock_* 和 PureRef 临时锁、自动保存文件",
                );
                ui.weak("百度无法上传空文件。预览会单列并跳过，保留两端原件。");
            }
            if j.trigger != Trigger::Manual {
                ui.checkbox(
                    &mut j.auto_replace,
                    "允许自动替换和镜像隔离，旧文件保留在版本区",
                );
                ui.colored_label(
                    amber(),
                    "首次或修改后需手动预览并成功执行一次。自动任务需保持程序或服务运行。",
                );
            }
            ui.separator();
            ui.columns(2, |cols| {
                {
                    let u = &mut cols[0];
                    u.label("仅包含");
                    u.add(
                        TextEdit::multiline(&mut j.include)
                            .desired_width(f32::INFINITY)
                            .desired_rows(4)
                            .hint_text("留空包含全部\n*.png\n*.zip"),
                    );
                }
                let u = &mut cols[1];
                u.label("排除");
                u.add(
                    TextEdit::multiline(&mut j.exclude)
                        .desired_width(f32::INFINITY)
                        .desired_rows(4)
                        .hint_text("*.tmp\n缓存/**"),
                );
            });
            ui.weak("每行一条，排除优先。* 匹配名称，** 跨目录，? 匹配一个字符。");
        });
    }
    fn progress(&mut self, ui: &mut Ui) {
        let w = self.work.as_ref().unwrap();
        if matches!(
            w.label.as_str(),
            "预览变更" | "检查差异并执行" | "边核对边传输"
        ) {
            preview::scanning(ui, &w.ctrl, w.start.elapsed(), &mut self.preview_tab);
            return;
        }
        let (n, bytes, scan, bad) = w.ctrl.progress();
        let elapsed = w.start.elapsed().as_secs_f64().max(0.01);
        let speed = bytes as f64 / elapsed;
        let total = self.total;
        let f = if total.bytes > 0 {
            bytes as f32 / total.bytes as f32
        } else {
            n as f32 / total.count.max(1) as f32
        };
        ui.horizontal(|ui| {
            ui.spinner();
            heading(ui, &w.label);
            if w.ctrl.paused() {
                badge(ui, "暂停中", amber())
            }
            if w.ctrl.cancelled() {
                badge(ui, "停止中", amber())
            }
        });
        ui.add(
            egui::ProgressBar::new(f.min(1.))
                .show_percentage()
                .desired_height(12.),
        );
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("已扫描 {scan}"));
            ui.label(format!(
                "完成 {n} / {}",
                if total.count == 0 {
                    "—".to_string()
                } else {
                    total.count.to_string()
                }
            ));
            ui.label(format_bytes(bytes));
            ui.colored_label(blue(), format!("{}/s", format_bytes(speed as u64)));
            if speed > 0. && total.bytes > bytes {
                ui.label(format!(
                    "剩余约 {}",
                    format_duration((total.bytes - bytes) as f64 / speed)
                ));
            }
            if bad > 0 {
                ui.colored_label(red(), format!("失败 {bad}"));
            }
        });
        if w.ctrl.paused() {
            ui.weak("通用远端等待在途批次完成后暂停。百度分片和本地文件在检查点暂停。");
        }
        let files = w.ctrl.inflight();
        if !files.is_empty() {
            ui.separator();
            ScrollArea::vertical().id_salt("active").show(ui, |ui| {
                for name in files {
                    ui.horizontal(|ui| {
                        ui.colored_label(blue(), "●");
                        trim(ui, &name, text());
                    });
                }
            });
        }
    }
    fn detail(&mut self, ui: &mut Ui) {
        if self.work.is_some() {
            self.progress(ui);
            return;
        }
        let totals = self
            .plan
            .as_ref()
            .map(|(_, p)| p.totals())
            .unwrap_or_default();
        let retry_count = self.pending.get(self.job()).map_or(0, <[String]>::len);
        let issue_label = if retry_count > 0 {
            format!("失败明细  {retry_count} 文件")
        } else if self.issues.is_empty() {
            "失败明细".to_owned()
        } else {
            "失败明细 · 历史".to_owned()
        };
        ui.horizontal_wrapped(|ui| {
            for (tab, label) in [
                (Page::Changes, "任务进度 / 预览".to_owned()),
                (
                    Page::Transfers,
                    format!("传输队列  {}", self.queue.entries.len()),
                ),
                (Page::Conflicts, format!("冲突  {}", totals.conflicts)),
                (Page::Options, "设置与计划".into()),
                (Page::Records, "任务日志".into()),
                (Page::Issues, issue_label),
            ] {
                ui.selectable_value(&mut self.page, tab, label);
            }
        });
        ui.separator();
        match self.page {
            Page::Transfers => self.transfer_queue(ui),
            Page::Options => {
                ui.add_enabled_ui(self.queue.find(self.job()).is_none(), |ui| self.options(ui));
            }
            Page::Issues => {
                if self.issues.is_empty() && retry_count == 0 {
                    ui.weak("当前没有失败记录。");
                    return;
                }
                ui.horizontal_wrapped(|ui| {
                    if retry_count > 0 {
                        ui.colored_label(amber(), format!("当前任务 · {retry_count} 个文件待复核"));
                        if ui
                            .add_enabled(self.can_start(), main_button("重新核对失败项"))
                            .clicked()
                        {
                            self.retry_failed();
                        }
                    }
                    if ui
                        .add_enabled(self.can_start(), Button::new("完整预览当前任务"))
                        .clicked()
                    {
                        self.preview();
                    }
                    if !self.issues.is_empty() && ui.button("清空历史明细").clicked() {
                        self.issues.clear();
                    }
                });
                if retry_count > 0 {
                    ui.weak("重新核对只生成预览。确认差异后，点「执行任务」只传这些文件。");
                    if let Some(paths) = self.pending.get(self.job()) {
                        ui.collapsing("查看待复核的文件", |ui| {
                            ScrollArea::vertical()
                                .id_salt("retry_paths")
                                .max_height(136.)
                                .show_rows(ui, 21., paths.len(), |ui, range| {
                                    for name in &paths[range] {
                                        trim(ui, name, text());
                                    }
                                });
                        });
                    }
                }
                if !self.issues.is_empty() {
                    ui.weak("本次打开后的错误记录（含任务汇总，最新在前）");
                }
                // Keep the historical list bounded and virtualized. Rendering
                // all 500 records on every progress repaint is unnecessary when
                // only a small viewport is visible.
                let issue_count = self.issues.len();
                ScrollArea::vertical().id_salt("issue_history").show_rows(
                    ui,
                    21.,
                    issue_count,
                    |ui, range| {
                        for i in range {
                            ui.add(
                                Label::new(RichText::new(&self.issues[i]).color(red())).truncate(),
                            )
                            .on_hover_text(&self.issues[i]);
                        }
                    },
                );
                if !self.recent_transfer.is_empty() {
                    ui.separator();
                    ui.horizontal(|ui| {
                        heading(ui, "最近文件活动");
                        ui.weak(format!("最多保留 {} 条", crate::control::RECENT_ACTIVITY));
                    });
                    let row_count = self.recent_transfer.len();
                    ScrollArea::vertical()
                        .id_salt("failed_page_file_activity")
                        .max_height(280.)
                        .show_rows(ui, 22., row_count, |ui, range| {
                            for (job, row) in self
                                .recent_transfer
                                .iter()
                                .rev()
                                .skip(range.start)
                                .take(range.len())
                            {
                                let tint = if row.status.contains("失败")
                                    || row.status.contains("校验")
                                {
                                    red()
                                } else if row.status.contains("复核") {
                                    amber()
                                } else {
                                    green()
                                };
                                ui.horizontal(|ui| {
                                    ui.allocate_ui_with_layout(
                                        egui::vec2((ui.available_width() - 300.).max(72.), 20.),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| trim(ui, &format!("{job}  ·  {}", row.name), text()),
                                    );
                                    trim(ui, &row.action, blue());
                                    trim(ui, &row.status, tint);
                                });
                            }
                        });
                }
            }
            Page::Records => {
                if self.history.is_empty() {
                    ui.weak("任务执行完成后，这里会显示最近 500 条记录。");
                }
                ScrollArea::vertical().show_rows(ui, 25., self.history.len(), |ui, range| {
                    for i in range {
                        let r = &self.history[i];
                        ui.horizontal(|ui| {
                            ui.weak(platform::display_time(r.timestamp_unix_ms));
                            ui.label(&r.mode);
                            badge(
                                ui,
                                &r.result,
                                if r.level == "WARN" { amber() } else { green() },
                            );
                            trim(
                                ui,
                                &format!(
                                    "{} / {} 项    {}    {:.2} 秒    {}",
                                    r.completed_count,
                                    r.operation_count,
                                    format_bytes(r.copied_bytes),
                                    r.elapsed_ms as f64 / 1000.,
                                    r.job
                                ),
                                dim(),
                            );
                        });
                    }
                });
            }
            Page::Conflicts => {
                if totals.conflicts == 0 {
                    ui.weak("没有待处理的冲突。");
                    return;
                }
                ui.colored_label(amber(), "修改时间不可用，或同一时间的文件未通过深度校验。请选择保留哪一侧，另一侧移入版本区。");
                let p = &mut self.plan.as_mut().unwrap().1;
                let mut choice = None;
                ScrollArea::vertical().show_rows(ui, 28., totals.conflicts, |ui, range| {
                    for i in range {
                        ui.horizontal(|ui| {
                            if ui.button("保留源").clicked() {
                                choice = Some((i, true))
                            }
                            if ui.button("保留目标").clicked() {
                                choice = Some((i, false))
                            }
                            trim(ui, p.conflict(i), text())
                        });
                    }
                });
                if let Some((i, d)) = choice {
                    p.resolve(i, d);
                    if p.totals().conflicts == 0 {
                        self.page = Page::Changes;
                        self.info("冲突已处理，请检查变更列表")
                    }
                }
            }
            Page::Changes => self.changes(ui, totals),
        }
    }
    fn changes(&mut self, ui: &mut Ui, t: Totals) {
        let Some((_, p)) = &self.plan else {
            ui.add_space((ui.available_height() * 0.10).min(46.));
            ui.vertical_centered(|ui| {
                if let Some(s) = &self.last_run {
                    ui.colored_label(green(), s);
                    if ui.button("查看运行历史").clicked() {
                        self.page = Page::Records
                    }
                } else {
                    if ui.available_height() > 205. {
                        empty_art(ui);
                        ui.add_space(6.);
                    }
                    ui.label(RichText::new("可直接执行，也可先预览").size(18.).strong());
                    ui.weak("双击任务修改设置，或拖入本地文件夹。");
                    ui.add_space(7.);
                    ui.horizontal(|ui| {
                        ui.add_space((ui.available_width() / 2. - 129.).max(0.));
                        if ui.button("新建同步任务").clicked() {
                            self.new_job()
                        }
                        if ui.button("选择云盘与授权").clicked() {
                            self.connections()
                        }
                    });
                }
            });
            return;
        };
        self.preview_view.show(ui, p, t);
    }
    pub(super) fn chrome(&mut self, ctx: &Context) {
        let available = ctx.content_rect().width();
        egui::TopBottomPanel::top("menu")
            .frame(bar(title(), 12, 4))
            .show(ctx, |ui| self.menu(ui));
        egui::TopBottomPanel::top("bar")
            .frame(bar(panel(), 12, 6))
            .show(ctx, |ui| self.ribbon(ui));
        egui::TopBottomPanel::bottom("status")
            .frame(bar(title(), 12, 5))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let color = if self.error {
                        red()
                    } else if self.work.is_some() {
                        blue()
                    } else {
                        green()
                    };
                    ui.colored_label(color, "●");
                    trim(ui, &self.status, if self.error { red() } else { text() });
                });
            });
        if available >= 1040. && self.properties {
            egui::SidePanel::right("inspector")
                .exact_width(224.)
                .resizable(false)
                .frame(bar(title(), 12, 12))
                .show(ctx, |ui| self.inspector(ui));
        }
        // A remembered split from a larger window or a different DPI must
        // leave room for the preview toolbar, header and several file rows.
        let height = ctx.content_rect().height();
        let max_list = (height * 0.52)
            .min(ctx.available_rect().height() - 260.)
            .max(98.);
        let h = (height * 0.27).clamp(122., 300.).min(max_list);
        egui::TopBottomPanel::top("list")
            .default_height(h)
            .height_range(98.0..=max_list)
            .resizable(true)
            .frame(bar(bg(), 0, 0))
            .show(ctx, |ui| self.job_table(ui));
        egui::CentralPanel::default()
            .frame(bar(bg(), 13, 10))
            .show(ctx, |ui| self.detail(ui));
    }
}
