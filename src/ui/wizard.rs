use super::*;
use egui::{vec2, Align, ComboBox, Layout};
pub(super) const DRIVE: usize = 7;
pub(super) const STEPS: [&str; 9] = [
    "名称与方式",
    "源目录",
    "目标目录",
    "文件过滤",
    "自动执行",
    "自动重试",
    "高级选项",
    "虚拟盘",
    "核对任务",
];
const DAYS: [&str; 7] = [
    "星期一",
    "星期二",
    "星期三",
    "星期四",
    "星期五",
    "星期六",
    "星期日",
];

pub(super) fn baidu_writable_path(path: &str, root: &str) -> bool {
    let path = path.trim_end_matches('/');
    root.starts_with("/apps/")
        && (path == root || path.strip_prefix(root).is_some_and(|s| s.starts_with('/')))
        && !path[1..].split('/').any(|p| {
            p.is_empty()
                || matches!(p, "." | "..")
                || p.contains('\\')
                || p.chars().any(char::is_control)
        })
}

impl App {
    // 修复预览只产生候选值，用户点击后才更改当前草稿。
    pub(super) fn baidu_repair(&self, path: &str) -> Option<String> {
        let root = self.baidu_path();
        if !self.accounts.connected || root == "/" || baidu_writable_path(path, &root) {
            return None;
        }
        let clean = path.trim_matches('/');
        if clean.contains('\\')
            || clean.chars().any(char::is_control)
            || (!clean.is_empty() && clean.split('/').any(|s| matches!(s, "" | "." | "..")))
        {
            return None;
        }
        let suffix = if matches!(clean, "" | "apps" | "我的应用数据") {
            ""
        } else if let Some(after) = clean
            .strip_prefix("apps/")
            .or_else(|| clean.strip_prefix("我的应用数据/"))
        {
            after.split_once('/').map_or("", |(_, suffix)| suffix)
        } else {
            clean
        };
        Some(if suffix.is_empty() {
            self.baidu_default_target().path
        } else {
            format!("{root}/{suffix}")
        })
    }

    fn baidu_location_help(&self, ui: &mut Ui, e: &mut End, source: bool) {
        if !self.accounts.connected || self.accounts.app.is_empty() {
            ui.colored_label(amber(), "请先选择或授权百度网盘连接。");
            return;
        }
        let root = self.baidu_path();
        trim(ui, &format!("当前应用目录  {root}"), dim());
        if source && self.job().mode != JobMode::TwoWay {
            ui.weak("下载可选其他有读取权限的目录。");
            return;
        }
        if let Some(path) = self.baidu_repair(&e.path) {
            ui.colored_label(
                amber(),
                "路径与当前应用不匹配。修复只修改任务草稿，不会移动网盘文件。",
            );
            ui.horizontal(|ui| {
                if ui.button("修复为当前应用路径").clicked() {
                    e.path = path.clone();
                    e.file = false;
                }
                trim(ui, &path, blue());
            });
        } else if !baidu_writable_path(&e.path, &root) {
            ui.colored_label(amber(), "请检查可写路径，避免空目录名、反斜杠、. 或 ..。");
        } else if !source
            && self.job().mode == JobMode::Mirror
            && e.path.trim_end_matches('/') == root
        {
            ui.colored_label(
                amber(),
                "正在镜像到整个应用目录。其他任务存放在这里的文件也可能被隔离。",
            );
            if ui.button("改用独立子目录").clicked() {
                *e = self.baidu_default_target();
            }
        }
    }
}
impl App {
    pub(super) fn modify(&mut self, step: usize) {
        self.wizard = Some(Wizard {
            draft: self.job().clone(),
            create: false,
            step,
        });
        self.info("正在编辑任务");
    }
    pub(super) fn cancel_wizard(&mut self) {
        self.wizard = None;
        self.info("已取消编辑，原任务未修改");
    }
    fn invalid_step(&self, step: usize) -> Option<String> {
        let j = self.job();
        match step {
            4 if j.trigger == Trigger::Watch
                && (j.mode == JobMode::TwoWay || j.source.kind != Kind::Local) =>
            {
                Some("实时监控需要单向任务和本机源。双向同步或云盘下载请选择定时计划。".into())
            }
            6 if j.vss && !j.supports_vss() => {
                Some("本机源备份或百度双向上传可使用 VSS。请关闭快照或调整任务。".into())
            }
            0 if j.name.trim().is_empty() => Some("请填写任务名称".into()),
            1 if j.source.path.trim().is_empty() => Some("请选择源文件或文件夹".into()),
            2 if j.target.path.trim().is_empty() => Some("请选择目标文件夹".into()),
            2 if j.has(Kind::Baidu) && !j.has(Kind::Local) => {
                Some("百度网盘的另一端请选择本机、移动硬盘或 NAS".into())
            }
            2 if j.target.kind == j.source.kind
                && j.target.path.eq_ignore_ascii_case(&j.source.path) =>
            {
                Some("源和目标不能相同".into())
            }
            2 if j.target.kind == Kind::Baidu && j.target.path.trim_end_matches('/').is_empty() => {
                Some("请选择百度网盘应用目录或其子目录".into())
            }
            1 | 2
                if self.accounts.connected && (step == 2 || j.mode == JobMode::TwoWay) && {
                    let e = if step == 1 { &j.source } else { &j.target };
                    e.kind == Kind::Baidu && !baidu_writable_path(&e.path, &self.baidu_path())
                } =>
            {
                Some("百度网盘路径不在当前应用目录内，请核对后修复。".into())
            }
            1 if j.source.file && matches!(j.mode, JobMode::Mirror | JobMode::TwoWay) => {
                Some("单文件使用增量或完整备份。双向或镜像请选择目录。".into())
            }
            _ => None,
        }
    }
    pub(super) fn finish_wizard(&mut self, preview: bool) {
        for step in [0, 1, 2, 4, 6] {
            if let Some(e) = self.invalid_step(step) {
                self.wizard.as_mut().unwrap().step = step;
                self.bad(e);
                return;
            }
        }
        let Some(Wizard {
            mut draft, create, ..
        }) = self.wizard.take()
        else {
            return;
        };
        draft.name = draft.name.trim().to_string();
        if !draft.armed() {
            draft.approved.clear();
        }
        let old = self.settings.clone();
        if create && !(self.settings.jobs.len() == 1 && self.settings.jobs[0] == Job::default()) {
            self.settings.chosen = self.settings.jobs.len();
            self.settings.jobs.push(draft.clone());
        } else {
            *self.edit() = draft.clone();
        }
        if !self.save() {
            self.settings = old;
            self.wizard = Some(Wizard {
                draft,
                create,
                step: DRIVE,
            });
            return;
        }
        self.clear();
        self.info("任务已保存，请预览后执行");
        if preview {
            self.preview()
        }
    }
    pub(super) fn calendar(ui: &mut Ui, j: &mut Job) {
        if j.trigger == Trigger::Weekly {
            ComboBox::from_id_salt("weekday")
                .selected_text(DAYS[j.weekday.clamp(1, 7) as usize - 1])
                .show_ui(ui, |ui| {
                    for (i, day) in DAYS.iter().enumerate() {
                        ui.selectable_value(&mut j.weekday, (i + 1) as u16, *day);
                    }
                });
        } else if j.trigger == Trigger::Monthly {
            ui.add(
                egui::DragValue::new(&mut j.month_day)
                    .range(1..=31)
                    .suffix(" 日"),
            )
            .on_hover_text("当月没有该日时按月末执行");
        }
    }
    fn modes(&mut self, ui: &mut Ui) {
        let j = self.edit();
        ui.label("任务名称");
        ui.add_sized(
            [ui.available_width(), 30.],
            TextEdit::singleline(&mut j.name).hint_text("输入名称，例如 工作资料备份"),
        );
        ui.add_space(8.);
        ui.label("执行方式");
        ui.columns(2, |cols| {
            for (i, (mode, title, note)) in [
                (JobMode::Backup, "增量备份", "单向复制有变化的文件"),
                (JobMode::TwoWay, "双向同步", "按修改时间保留较新文件"),
                (JobMode::Mirror, "镜像同步", "隔离目标端多出的文件"),
                (JobMode::Full, "完整备份", "每次重新复制全部文件"),
            ]
            .into_iter()
            .enumerate()
            {
                let col = &mut cols[i % 2];
                let selected = j.mode == mode;
                let response = col.add_sized(
                    [col.available_width(), 66.],
                    Button::new(
                        RichText::new(format!("{title}\n{note}"))
                            .size(14.)
                            .color(if selected { blue() } else { text() }),
                    )
                    .fill(if selected { sel() } else { panel() })
                    .stroke(Stroke::new(1_f32, if selected { blue() } else { line() })),
                );
                if response.clicked() {
                    j.mode = mode
                }
            }
        });
        ui.add_space(8.);
        ui.colored_label(
            if j.mode == JobMode::Mirror {
                amber()
            } else {
                dim()
            },
            views::mode_tip(j.mode),
        );
    }
    fn location(&mut self, ui: &mut Ui, source: bool) {
        let mut e = if source {
            self.job().source.clone()
        } else {
            self.job().target.clone()
        };
        let mut browse = false;
        let mut file = false;
        let mut choose_cloud = false;
        let mut choose_many = false;
        ui.label(if source {
            "要传输的文件在哪里？"
        } else {
            "将文件保存到哪里？"
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(e.kind == Kind::Local, "本机 / 移动盘 / NAS")
                .clicked()
                && e.kind != Kind::Local
            {
                e = End::default();
            }
            if ui
                .selectable_label(e.kind != Kind::Local, "云盘 / 服务器…")
                .on_hover_text("选择已保存连接，或添加网盘、对象存储、服务器、加密和压缩目录")
                .clicked()
            {
                choose_cloud = true;
            }
        });
        ui.add_space(7.);
        if e.kind != Kind::Local {
            ui.horizontal(|ui| {
                if ui.button("更换连接…").clicked() {
                    choose_cloud = true
                }
                if e.kind == Kind::Baidu
                    && self.accounts.connected
                    && source
                    && ui.button("应用目录").clicked()
                {
                    e.path = self.baidu_path();
                    e.file = false;
                }
                trim(ui, &self.accounts.description(&e), blue());
            });
            if e.kind != Kind::Baidu {
                ui.weak("使用「连接名:目录」指定远端路径。对象存储请填写「连接名:桶名/目录」。");
            }
        }
        ui.add_space(5.);
        ui.label(if source {
            "源路径"
        } else {
            "目标文件夹"
        });
        ui.horizontal(|ui| {
            let hint = match e.kind {
                Kind::Local => r"D:\资料 或 \\服务器\共享\目录",
                Kind::Baidu => "/apps/应用名称/文件夹",
                Kind::AliPan | Kind::P115 => "/文件夹",
                Kind::Remote => "连接名:目录",
            };
            let extra = if source && e.kind == Kind::Local {
                126.
            } else {
                68.
            };
            if ui
                .add_sized(
                    [(ui.available_width() - extra).max(100.), 30.],
                    TextEdit::singleline(&mut e.path).hint_text(hint),
                )
                .changed()
            {
                e.file = false;
            }
            browse = ui.button("浏览").clicked();
            if source && e.kind == Kind::Local {
                file = ui.button("文件").clicked();
            }
        });
        if e.kind == Kind::Baidu {
            self.baidu_location_help(ui, &mut e, source);
        }
        if source {
            if e.kind != Kind::Local {
                ui.checkbox(&mut e.file, "路径指向单个文件");
            }
            if !e.file
                && ui
                    .add_enabled(!e.path.is_empty(), Button::new("选择部分子目录和文件…"))
                    .on_hover_text("在当前目录勾选要传输的项目，替换任务的包含规则")
                    .clicked()
            {
                choose_many = true;
            }
            let n = self.job().include.lines().count();
            ui.weak(if n == 0 {
                "按过滤规则包含所有文件".to_string()
            } else {
                format!("已设置 {n} 条包含规则，可在「文件过滤」调整")
            });
        } else if e.kind == Kind::Baidu {
            ui.colored_label(
                amber(),
                "单文件上限按账号等级为 4、10 或 20 GB。百度无法上传空文件，预览会单列并跳过。",
            );
        } else if e.kind == Kind::Local {
            ui.weak("可输入新目录，执行时创建。目标和源不能相同或互相包含。");
        }
        if source {
            self.edit().source = e.clone()
        } else {
            self.edit().target = e.clone()
        }
        if choose_many {
            self.restore = false;
            self.source_side = true;
            self.browse(e);
        } else if file {
            self.pick_local(true, true)
        } else if browse {
            self.open_picker(source, false)
        } else if choose_cloud {
            self.pick_connection(source)
        }
    }
    fn filter_editor(&mut self, ui: &mut Ui) {
        let j = self.edit();
        ui.checkbox(&mut j.root_only, "只传当前目录的文件，不进入子目录");
        if j.has(Kind::Baidu) {
            ui.checkbox(
                &mut j.ignore_locks,
                "排除 .lock_* 和 PureRef 临时锁、自动保存文件",
            );
            ui.weak("百度无法上传空文件。预览会单列并跳过，保留两端原件。");
        }
        ui.label("包含文件");
        ui.add(
            TextEdit::multiline(&mut j.include)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text("留空表示全部文件"),
        );
        ui.label("排除文件");
        ui.add(
            TextEdit::multiline(&mut j.exclude)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text("*.tmp\n缓存/**"),
        );
        ui.weak("每行一条，排除优先。* 匹配名称，** 跨目录，? 匹配一个字符。空目录不传输。");
    }
    fn trigger_editor(&mut self, ui: &mut Ui) {
        let j = self.edit();
        ui.horizontal_wrapped(|ui| {
            for t in [
                Trigger::Manual,
                Trigger::Daily,
                Trigger::Weekly,
                Trigger::Monthly,
                Trigger::Minutes,
                Trigger::Startup,
                Trigger::Watch,
                Trigger::Usb,
            ] {
                ui.selectable_value(&mut j.trigger, t, t.label());
            }
        });
        ui.add_space(8.);
        match j.trigger {
            Trigger::Daily | Trigger::Weekly | Trigger::Monthly => {
                ui.horizontal_wrapped(|ui| {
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
                });
            }
            Trigger::Minutes => {
                ui.add(
                    egui::DragValue::new(&mut j.minutes)
                        .range(1..=43200)
                        .suffix(" 分钟"),
                );
            }
            Trigger::Watch => {
                ui.weak("监测本地源，静默约 0.7 秒后触发。仅适用单向任务。");
            }
            Trigger::Usb => {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut j.device_target, false, "监控源盘");
                    ui.selectable_value(&mut j.device_target, true, "监控目标盘");
                });
                ui.weak("先接好磁盘完成首次执行。以后将同时核对盘符和卷序列号。");
            }
            Trigger::Manual => {
                ui.weak("仅在主窗口手动预览和执行。");
            }
            Trigger::Startup => {
                ui.weak(
                    "在下次启动软件时运行。需要登录 Windows 时启动，请勾选「设置 → 开机启动」。",
                );
            }
        }
        if j.trigger != Trigger::Manual {
            ui.separator();
            ui.checkbox(&mut j.auto_replace, "允许自动替换和镜像隔离");
            ui.colored_label(
                amber(),
                "需手动执行成功一次才启用。程序或服务需要保持运行。冲突始终停下等待手动处理。",
            );
        }
    }
    fn wizard_content(&mut self, ui: &mut Ui, step: usize) {
        match step {
            0 => self.modes(ui),
            1 | 2 => self.location(ui, step == 1),
            3 => self.filter_editor(ui),
            4 => self.trigger_editor(ui),
            5 => {
                let j = self.edit();
                ui.label("临时网络错误和文件占用的额外尝试次数");
                ui.checkbox(&mut j.delay_locked, "占用时先传其他文件，再延迟补传");
                ui.weak("前三轮分别等待 2、5、10 秒。文件有变化时请重新预览。");
                ui.add(egui::Slider::new(&mut j.retries, 0..=8).suffix(" 次"));
                ui.weak("0 表示不自动重试。创建、移动等不能安全重复的请求不会自动重放。其他连接采用各自的重试规则。");
                ui.separator();
                ui.label("任务未完成时，打开「失败明细」检查原因，重新预览并执行。增量任务会跳过已完成的文件。");
            }
            6 => {
                let j = self.edit();
                ui.label("并发文件上限");
                ui.add(
                    egui::Slider::new(&mut j.workers, 0..=32).custom_formatter(|n, _| {
                        if n == 0. {
                            "自动".to_string()
                        } else {
                            format!("{}", n as usize)
                        }
                    }),
                );
                ui.weak("0 为自动。百度文件与分片共享上限 8，单文件最多 4 分片并行。机械硬盘可从 2–4 测起。");
                Self::advanced(ui, j);
                ui.checkbox(&mut j.verify, "深度校验文件内容");
                ui.weak(views::verify_tip(j.mode));
                ui.separator();
                ui.label("替换和隔离始终保留旧版本。可从「文件恢复」选取要恢复的批次。");
                if ui.button("设置加密或压缩连接…").clicked() {
                    self.connections();
                    self.select_provider("crypt")
                }
            }
            DRIVE => self.drive_editor(ui),
            _ => {
                let j = self.job();
                for (k, v) in [
                    ("任务", &j.name),
                    ("源", &j.source.path),
                    ("目标", &j.target.path),
                ] {
                    ui.weak(k);
                    trim(ui, v, text());
                }
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    badge(ui, j.mode.label(), blue());
                    badge(ui, j.trigger.label(), green());
                    ui.label(format!("并发 {}  ·  重试 {} 次", j.ceiling(), j.retries));
                });
                ui.label(views::mode_tip(j.mode));
                if j.target.kind == Kind::Baidu
                    && j.mode == JobMode::Mirror
                    && j.target.path.trim_end_matches('/') == self.baidu_path()
                {
                    ui.colored_label(
                        amber(),
                        "目标是整个百度应用目录。请核对其他任务的文件是否也在该目录内。",
                    );
                }
                if let Some(m) = crate::virtual_drive::mapping(j) {
                    ui.colored_label(
                        blue(),
                        format!(
                            "此电脑  ·  {}:    映射{}目录",
                            m.letter(),
                            if m.source { "源" } else { "目标" }
                        ),
                    );
                    ui.weak("在盘符中编辑和删除会直接修改原目录。");
                }
            }
        }
    }
    pub(super) fn wizard_ui(&mut self, ctx: &Context) {
        let w = self.wizard.as_ref().unwrap();
        let step = w.step;
        let create = w.create;
        let mut next = step;
        let mut cancel = false;
        let mut finish = None;
        let modal = egui::Modal::new("job-editor".into()).show(ctx, |ui| {
            ui.set_width(733_f32.min(ctx.content_rect().width() - 52.));
            ui.horizontal(|ui| {
                logo(ui);
                heading(
                    ui,
                    if create {
                        "新建任务"
                    } else {
                        "任务设置"
                    },
                );
                ui.weak(format!("{:02}  /  {:02}", step + 1, STEPS.len()));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled(self.work.is_none(), Button::new("取消"))
                        .clicked()
                    {
                        cancel = true;
                    }
                });
            });
            ui.separator();
            let height = (ctx.content_rect().height() - 196.).clamp(266., 380.);
            ui.add_enabled_ui(self.work.is_none(), |ui| {
                ui.allocate_ui_with_layout(
                    vec2(ui.available_width(), height),
                    Layout::left_to_right(Align::Min),
                    |ui| {
                        ui.set_height(height);
                        ui.allocate_ui_with_layout(
                            vec2(139., height),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 4.;
                                for (i, name) in STEPS.iter().enumerate() {
                                    if ui
                                        .add_sized(
                                            [134., 28.],
                                            Button::selectable(
                                                step == i,
                                                format!("{:02}    {name}", i + 1),
                                            ),
                                        )
                                        .clicked()
                                    {
                                        next = i
                                    }
                                }
                            },
                        );
                        ui.separator();
                        ui.add_space(4.);
                        ui.vertical(|ui| {
                            ui.set_width(ui.available_width() - 9.);
                            ui.set_min_height(height);
                            ScrollArea::vertical()
                                .id_salt(("wizard", step))
                                .max_height(height)
                                .show(ui, |ui| {
                                    heading(ui, STEPS[step]);
                                    ui.add_space(7.);
                                    self.wizard_content(ui, step);
                                });
                        });
                    },
                );
            });
            ui.separator();
            if let Some(work) = &self.work {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(&work.label);
                    if ui.button("停止").clicked() {
                        work.ctrl.cancel()
                    }
                });
            } else {
                if self.error {
                    trim(ui, &self.status, red())
                } else {
                    ui.weak("保存任务不会立即传输。执行前可检查每一项变更。");
                }
                ui.horizontal(|ui| {
                    if ui.add_enabled(step > 0, Button::new("上一步")).clicked() {
                        next = step.saturating_sub(1);
                    }
                    if ui
                        .add_enabled(step < STEPS.len() - 1, Button::new("下一步"))
                        .clicked()
                    {
                        if let Some(e) = self.invalid_step(step) {
                            self.bad(e)
                        } else {
                            next = step + 1
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(main_button("保存并预览")).clicked() {
                            finish = Some(true)
                        }
                        if ui
                            .button("完成")
                            .on_hover_text("只保存任务  Ctrl+S")
                            .clicked()
                        {
                            finish = Some(false)
                        }
                    });
                });
            }
        });
        if cancel || modal.should_close() && self.work.is_none() && self.dialog == Dialog::None {
            self.cancel_wizard()
        } else if let Some(preview) = finish {
            self.finish_wizard(preview)
        } else if next != step {
            self.wizard.as_mut().unwrap().step = next;
            self.info(STEPS[next])
        }
    }
}
