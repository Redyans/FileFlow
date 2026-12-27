use super::*;
impl App {
    pub(super) fn update_retry_files(&mut self, job: &Job, paths: Option<Vec<String>>) {
        if !engine::can_retry(job) {
            return;
        }
        let saved = match paths {
            Some(paths) if paths.is_empty() => {
                if self.pending.get(job).is_none() {
                    return;
                }
                self.pending.set(job, paths)
            }
            Some(paths) if job.has(Kind::Baidu) => {
                Vault::load(&self.dir).is_ok_and(|v| self.pending.set_cloud(job, v.account, paths))
            }
            Some(paths) => self.pending.set(job, paths),
            None => false,
        };
        if !saved {
            self.pending.set(job, Vec::new());
            self.issues.insert(
                0,
                format!(
                    "{} · 失败清单超限、路径无效或账号无法确认，请完整预览后执行",
                    job.name
                ),
            );
        }
        if self.pending.save(&self.dir).is_err() {
            self.issues.insert(
                0,
                format!(
                    "{} · 未能保存失败清单，请检查数据目录权限，重启后请完整预览",
                    job.name
                ),
            );
        }
    }

    pub(super) fn queue_tick(&mut self) {
        if self.queue.empty() {
            return;
        }
        let finished = self.queue.tick(&self.dir, &self.settings.jobs);
        if finished.is_empty() {
            return;
        }
        self.history.refresh(&self.dir);
        for f in finished {
            let selected = &f.original == self.job();
            if !f.cancelled {
                if f.result.is_ok() {
                    self.update_retry_files(&f.original, Some(Vec::new()));
                } else if !f.failed_paths_complete || !f.failed_paths.is_empty() {
                    // Failures before the first transfer (e.g. a stale plan)
                    // cannot replace an existing list with an empty subset.
                    self.update_retry_files(
                        &f.original,
                        f.failed_paths_complete.then_some(f.failed_paths),
                    );
                }
            }
            for row in f.activity.into_iter().rev() {
                if self.recent_transfer.len() == crate::control::RECENT_ACTIVITY {
                    self.recent_transfer.pop_front();
                }
                self.recent_transfer
                    .push_back((f.original.name.clone(), row));
            }
            // A download may have just created the mapped local target.
            let retry_drive = f.result.is_ok()
                && crate::virtual_drive::mapping(&f.original)
                    .is_some_and(|m| !m.source && !self.virtual_drives.connected(m.letter()));
            if let Some(armed) = f.approved {
                if let Some(slot) = self.settings.jobs.iter_mut().find(|j| **j == f.original) {
                    *slot = armed;
                    self.save();
                }
            } else if retry_drive && self.capture.is_none() {
                self.virtual_drives.refresh(&self.settings.jobs);
            }
            let show = self.work.is_none()
                && self.dialog == Dialog::None
                && self.wizard.is_none()
                && self.plan.is_none();
            match f.result {
                Ok(msg) => {
                    let text = if f.retry {
                        format!("{} · 失败项重试 · {msg}", f.original.name)
                    } else {
                        format!("{} · {msg}", f.original.name)
                    };
                    if selected || self.queue.empty() {
                        self.last_run = Some(text.clone())
                    }
                    if show {
                        self.info(text)
                    }
                }
                Err(e) => {
                    let msg = if f.retry {
                        format!("{} · 失败项重试 · {e}", f.original.name)
                    } else {
                        format!("{} · {e}", f.original.name)
                    };
                    self.issues.splice(
                        0..0,
                        f.issues
                            .into_iter()
                            .map(|s| format!("{} · {s}", f.original.name)),
                    );
                    self.issues.insert(0, msg.clone());
                    self.issues.truncate(500);
                    if show {
                        self.bad(msg);
                        if self.queue.empty() && self.page == Page::Transfers {
                            self.page = Page::Issues
                        }
                    }
                }
            }
        }
    }
    pub(super) fn transfer_queue(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            heading(ui, "传输队列");
            let active = self
                .queue
                .entries
                .iter()
                .filter(|e| e.work.is_some())
                .count();
            ui.weak(format!(
                "并行任务  {active} / {}   ·   等待  {}",
                self.queue.options.policy.parallel_jobs(),
                self.queue.entries.len() - active
            ));
            if !self.queue.empty() || self.queue.held() {
                if self.queue.held() {
                    badge(ui, "队列已暂停", amber());
                }
                for (pause, title) in [(true, "全部暂停"), (false, "全部继续")] {
                    if ui
                        .small_button(title)
                        .on_hover_text("控制当前任务和后续排队的任务")
                        .clicked()
                    {
                        self.pause_all(pause);
                    }
                }
            }
        });
        if self.queue.empty() {
            ui.add_space(18.);
            ui.vertical_centered(|ui| {
                ui.label("当前没有正在传输的文件");
                ui.weak("依次预览并执行任务，可同时上传、下载和备份。写入目录有重叠时会自动等待。");
                if let Some(s) = &self.last_run {
                    ui.colored_label(green(), s);
                }
            });
            if !self.recent_transfer.is_empty() {
                ui.separator();
                ui.horizontal(|ui| {
                    heading(ui, "最近完成的文件");
                    ui.weak(format!(
                        "最多保留 {} 条记录",
                        crate::control::RECENT_ACTIVITY
                    ));
                });
                let row_count = self.recent_transfer.len();
                ScrollArea::vertical()
                    .id_salt("finished_transfer_activity")
                    .max_height(360.)
                    .show_rows(ui, 22., row_count, |ui, range| {
                        for (job, row) in self
                            .recent_transfer
                            .iter()
                            .rev()
                            .skip(range.start)
                            .take(range.len())
                        {
                            let tint = if row.status.contains("失败") || row.status.contains("校验")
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
            return;
        }
        let mut stop = None;
        ScrollArea::vertical().id_salt("transfers").show(ui, |ui| {
            for (i, e) in self.queue.entries.iter().enumerate() {
                ui.push_id(i, |ui| {
                    ui.add_space(4.);
                    egui::Frame::new()
                        .fill(title())
                        .inner_margin(10.)
                        .corner_radius(5.)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            let c = e.ctrl();
                            ui.horizontal(|ui| {
                                badge(
                                    ui,
                                    e.state(),
                                    if c.is_some_and(|x| x.paused() || x.pending() > 0) {
                                        amber()
                                    } else {
                                        blue()
                                    },
                                );
                                ui.weak(if e.manual { "手动" } else { "计划" });
                                ui.allocate_ui_with_layout(
                                    egui::vec2((ui.available_width() - 126.).max(60.), 23.),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| trim(ui, &e.job.name, text()),
                                );
                                if let Some(c) = c {
                                    if ui
                                        .small_button(if c.paused() { "继续" } else { "暂停" })
                                        .clicked()
                                    {
                                        c.pause(!c.paused())
                                    }
                                }
                                if ui
                                    .small_button(if c.is_some() { "停止" } else { "移除" })
                                    .clicked()
                                {
                                    stop = Some(i)
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.weak(e.job.mode.label());
                                trim(
                                    ui,
                                    &format!(
                                        "{}  →  {}",
                                        self.accounts.description(&e.job.source),
                                        self.accounts.description(&e.job.target)
                                    ),
                                    dim(),
                                );
                            });
                            let Some(c) = c else { return };
                            let (n, bytes, scan, bad) = c.progress();
                            let (total, size) = *c.expected.lock().unwrap();
                            let wait = c.wait_message();
                            if !wait.is_empty() {
                                ui.colored_label(amber(), wait);
                                return;
                            }
                            let speed = bytes as f64
                                / e.work
                                    .as_ref()
                                    .unwrap()
                                    .start
                                    .elapsed()
                                    .as_secs_f64()
                                    .max(0.1);
                            let percent = if size == 0 {
                                n as f32 / total.max(1) as f32
                            } else {
                                bytes as f32 / size as f32
                            };
                            ui.add(
                                egui::ProgressBar::new(percent.min(1.))
                                    .desired_height(6.)
                                    .fill(blue()),
                            );
                            ui.horizontal_wrapped(|ui| {
                                if total > 0 {
                                    ui.label(format!(
                                        "{n} / {total} 项    {} / {}",
                                        format_bytes(bytes),
                                        format_bytes(size)
                                    ));
                                    if bytes == 0 && n == 0 && e.job.has(Kind::Baidu) {
                                        ui.colored_label(
                                            blue(),
                                            if c.inflight().is_empty() {
                                                "正在核对百度账号与任务路径"
                                            } else {
                                                "正在准备文件和传输请求"
                                            },
                                        );
                                    } else {
                                        ui.colored_label(
                                            green(),
                                            format!("平均 {}/s", format_bytes(speed as u64)),
                                        );
                                    }
                                    ui.weak(format!(
                                        "耗时 {}",
                                        format_duration(
                                            e.work.as_ref().unwrap().start.elapsed().as_secs_f64()
                                        )
                                    ));
                                    if speed > 0. && size > bytes && !c.paused() {
                                        ui.weak(format!(
                                            "约剩 {}",
                                            format_duration((size - bytes) as f64 / speed)
                                        ));
                                    }
                                    let ceiling = e.job.ceiling();
                                    ui.weak(format!("并发 {} / {ceiling}", c.limit(ceiling)));
                                } else {
                                    ui.weak(format!("正在核对目录   已扫描 {scan}"));
                                }
                                if c.pending() > 0 {
                                    ui.colored_label(
                                        amber(),
                                        format!("占用待补传 {}", c.pending()),
                                    );
                                }
                                if bad > 0 {
                                    ui.colored_label(red(), format!("失败 {bad}"));
                                }
                            });
                            for f in c.rows() {
                                let w = ui.available_width();
                                ui.horizontal(|ui| {
                                    ui.allocate_ui_with_layout(
                                        egui::vec2((w - 396.).max(72.), 23.),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| trim(ui, &f.name, text()),
                                    );
                                    trim(ui, &f.action, blue());
                                    if f.size == 0 {
                                        trim(ui, &f.status, dim());
                                        return;
                                    }
                                    ui.add(
                                        egui::ProgressBar::new(
                                            (f.transferred as f32 / f.size as f32).clamp(0., 1.),
                                        )
                                        .desired_width(85.)
                                        .show_percentage(),
                                    );
                                    let eta = if f.speed > 0. && f.transferred < f.size {
                                        format_duration((f.size - f.transferred) as f64 / f.speed)
                                    } else {
                                        "—".into()
                                    };
                                    trim(
                                        ui,
                                        &format!(
                                            "{}   ·   {}/s   ·   剩余 {eta}",
                                            format_bytes(f.size),
                                            format_bytes(f.speed as u64)
                                        ),
                                        dim(),
                                    );
                                });
                            }
                            let recent = c.recent(48);
                            if !recent.is_empty() {
                                ui.separator();
                                ui.horizontal(|ui| {
                                    ui.weak("最近文件活动");
                                    ui.weak(format!(
                                        "{} 条，最多保留 {} 条",
                                        recent.len(),
                                        crate::control::RECENT_ACTIVITY
                                    ));
                                });
                                ScrollArea::vertical()
                                    .id_salt(("transfer_activity", i))
                                    .max_height(132.)
                                    .show_rows(ui, 22., recent.len(), |ui, range| {
                                        for row in recent.iter().skip(range.start).take(range.len())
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
                                                    egui::vec2(
                                                        (ui.available_width() - 220.).max(72.),
                                                        20.,
                                                    ),
                                                    egui::Layout::left_to_right(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| trim(ui, &row.name, text()),
                                                );
                                                trim(ui, &row.action, blue());
                                                trim(ui, &row.status, tint);
                                            });
                                        }
                                    });
                            }
                        });
                });
            }
        });
        if let Some(i) = stop {
            self.queue.stop(i)
        }
    }
}

impl App {
    pub(super) fn advanced(ui: &mut Ui, j: &mut Job) {
        ui.horizontal_wrapped(|ui| {
            let mut parallel = j.workers != 1;
            if ui.checkbox(&mut parallel, "同时传输多个文件").changed() {
                j.workers = if parallel { 0 } else { 1 };
            }
            ui.add_enabled(
                parallel,
                egui::Checkbox::new(&mut j.adaptive, "动态调节并发"),
            )
            .on_hover_text("按实际处理速度及服务限流情况调整，手动指定的数值是上限。");
            ui.weak(format!(
                "启动 {} 路  ·  上限 {} 路",
                j.workers().min(j.ceiling()),
                j.ceiling()
            ));
        });
        let allowed = j.supports_vss();
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled(allowed || j.vss, egui::Checkbox::new(&mut j.vss, "占用文件热备份（VSS）"))
                .on_disabled_hover_text("适用于本机源单向备份和百度双向同步的本地上传")
                .on_hover_text("本机固定磁盘需要快照权限。百度双向同步仅在上传遇到独占文件时尝试快照。");
            let local_read = j.has(Kind::Local) && !j.has(Kind::Remote) && (j.source.kind == Kind::Local || j.mode == JobMode::TwoWay);
            ui.add_enabled(local_read || !j.deny_write, egui::Checkbox::new(&mut j.deny_write, "读取时禁止其他程序写入"))
                .on_hover_text("关闭后允许共享读取。传输中检测到修改会停止发布。独占文件仍需关闭编辑器或使用快照。");
        });
        ui.horizontal_wrapped(|ui| {
            let local = j.source.kind == Kind::Local && j.target.kind == Kind::Local;
            ui.add_enabled(
                local || j.copy_acl,
                egui::Checkbox::new(&mut j.copy_acl, "复制文件和新建目录的权限"),
            )
            .on_disabled_hover_text("仅支持本机和兼容 Windows 权限的共享目录之间复制")
            .on_hover_text("复制 Windows 访问控制列表（DACL），不修改已有目录权限。");
            let remote = j.source.kind == Kind::Remote && j.target.kind == Kind::Remote;
            ui.add_enabled(
                remote || j.fxp,
                egui::Checkbox::new(&mut j.fxp, "FTP 服务器间直传（FXP）"),
            )
            .on_disabled_hover_text("仅用于两个普通 FTP 连接之间")
            .on_hover_text("两端都需在连接管理中允许 FXP，且服务器必须支持直传。");
        });
        if j.vss {
            ui.colored_label(
                amber(),
                if allowed {
                    "需快照权限。快照只包含已写入磁盘的内容，不能解除下载目标的占用。"
                } else {
                    "当前模式或源位置不支持 VSS，请关闭快照。"
                },
            );
        }
    }
}
