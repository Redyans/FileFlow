use super::*;
use crate::virtual_drive::{self as drive, mapping, Mapping, Session};

/// Each background refresh owns the session until it finishes. If another save
/// arrives, reconcile the newest request before showing any result.
#[derive(Default)]
pub(super) struct Drives {
    session: Session,
    worker: Option<Work<(Session, Vec<String>)>>,
    pending: Option<Vec<Job>>,
    configured: bool,
    applied: Vec<(char, End)>,
    warnings: Vec<String>,
}

impl Drives {
    pub fn busy(&self) -> bool {
        self.worker.is_some()
    }
    pub fn open(&self, letter: char) -> Res<()> {
        self.session.open(letter)
    }
    pub fn refresh_changed(&mut self, jobs: &[Job]) {
        let wanted = jobs
            .iter()
            .filter_map(|j| mapping(j).map(|m| (m.letter(), m.end(j))));
        if self.worker.is_none()
            && self.warnings.is_empty()
            && wanted.eq(self.applied.iter().map(|(letter, end)| (*letter, end)))
        {
            return;
        }
        self.refresh(jobs);
    }
    pub fn connected(&self, letter: char) -> bool {
        self.session.is_ready(letter)
    }

    pub fn refresh(&mut self, jobs: &[Job]) {
        let any = jobs.iter().any(|j| mapping(j).is_some());
        if !any && !self.configured && self.worker.is_none() && self.session.is_empty() {
            return;
        }
        self.configured = any;
        if let Some(work) = &self.worker {
            work.ctrl.cancel();
            self.pending = Some(jobs.to_vec());
            return;
        }
        let mut session = std::mem::take(&mut self.session);
        self.applied = jobs
            .iter()
            .filter_map(|j| mapping(j).map(|m| (m.letter(), m.end(j).clone())))
            .collect();
        let jobs = jobs.to_vec();
        self.worker = Some(Work::spawn("正在更新虚拟盘", move |ctrl| {
            let warnings = session.reconcile(&jobs, ctrl);
            Ok((session, warnings))
        }));
    }

    pub fn shutdown(&mut self) {
        self.pending = None;
        self.worker.take();
        if let Some(warning) = self.session.clear().first() {
            platform::notice(warning);
        }
    }
}

impl App {
    pub(super) fn drive_tick(&mut self) {
        let drives = &mut self.virtual_drives;
        let Some(work) = &mut drives.worker else {
            return;
        };
        let Some(result) = work.poll() else { return };
        drives.worker = None;
        let warnings = match result {
            Ok((session, warnings)) => {
                drives.session = session;
                warnings
            }
            Err(e) => vec![format!("虚拟盘更新失败。{e}")],
        };
        if let Some(latest) = drives.pending.take() {
            drives.refresh(&latest);
            return;
        }
        drives.warnings = warnings;
        if let Some(first) = drives.warnings.first().cloned() {
            for w in &drives.warnings {
                if !self.issues.contains(w) {
                    self.issues.insert(0, w.clone());
                }
            }
            self.issues.truncate(500);
            self.bad(first);
        } else if self.work.is_none() && self.queue.empty() && self.wizard.is_none() && !self.error
        {
            if let Some(m) = mapping(self.job()) {
                let state = if self.job().armed() {
                    self.job().trigger.label()
                } else if self.job().trigger == Trigger::Manual {
                    "手动执行"
                } else {
                    "请先手动预览并执行一次，启用自动同步"
                };
                self.info(format!("此电脑  ·  {}: 已连接  ·  {state}", m.letter()));
            } else if !self.virtual_drives.configured {
                self.info("已解除虚拟盘映射，原文件保留");
            }
        }
    }

    pub(super) fn drive_button(&self, ui: &mut Ui) -> bool {
        let Some(m) = mapping(&self.settings.jobs[self.settings.chosen]) else {
            return false;
        };
        let l = m.letter();
        let drives = &self.virtual_drives;
        let busy = drives.worker.is_some();
        let ready = drives.session.is_ready(l);
        let (action, color) = if busy {
            ("连接中", dim())
        } else if ready {
            ("打开", green())
        } else {
            ("重试", amber())
        };
        let label = if ui.available_width() >= 95. {
            format!("{action} {l}:")
        } else {
            format!("{l}:")
        };
        ui.add_enabled(!busy, Button::new(RichText::new(label).color(color)))
            .on_hover_text(if ready {
                format!(r"在资源管理器打开 {l}:\")
            } else {
                drives.warnings.join("\n") + "\n点击重新映射，或在「虚拟盘」更换盘符。"
            })
            .clicked()
    }

    pub(super) fn open_drive(&mut self) {
        let Some(m) = mapping(self.job()) else { return };
        let l = m.letter();
        if self.virtual_drives.session.is_ready(l) {
            if let Err(e) = self.virtual_drives.session.open(l) {
                self.bad(e);
                self.virtual_drives.refresh(&self.settings.jobs);
            }
        } else {
            self.info("正在重新映射虚拟盘");
            self.virtual_drives.refresh(&self.settings.jobs);
        }
    }

    pub(super) fn drive_editor(&mut self, ui: &mut Ui) {
        let mask = drive::occupied_mask(&self.settings.jobs);
        let j = self.edit();
        let src = drive::local_folder(&j.source);
        let dst = drive::local_folder(&j.target);
        let mut enabled = mapping(j).is_some();
        let suggested = drive::suggest(mask);
        let can_enable = (src || dst) && suggested.is_some();
        if ui
            .add_enabled(
                enabled || can_enable,
                egui::Checkbox::new(&mut enabled, "在「此电脑」显示为虚拟盘"),
            )
            .changed()
        {
            j.virtual_drive = enabled.then(|| Mapping {
                enabled: true,
                letter: suggested.unwrap_or('V'),
                source: src,
            });
        }
        if !enabled {
            if !src && !dst {
                ui.colored_label(amber(), "请先在「源目录」或「目标目录」选择本机文件夹。");
            } else if suggested.is_none() {
                ui.colored_label(amber(), "没有可用盘符，请先释放一个盘符。");
            }
            ui.weak("每个任务可选一个盘符。要从盘符同步到另一端，请映射本机源目录。");
            ui.weak("正常退出解除映射，下次启动恢复。登录时恢复请勾选「设置 → 开机启动」。");
            return;
        }
        let m = j.virtual_drive.as_mut().unwrap();
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("virtual_drive_letter")
                .selected_text(format!("{}:", m.letter()))
                .width(72.)
                .show_ui(ui, |ui| {
                    for letter in 'D'..='Z' {
                        let current = letter == m.letter();
                        let available = drive::free(mask, letter);
                        let suffix = if !current && !available {
                            "  已占用"
                        } else {
                            ""
                        };
                        if ui
                            .add_enabled(
                                current || available,
                                Button::selectable(current, format!("{letter}:{suffix}")),
                            )
                            .clicked()
                        {
                            m.letter = letter;
                            ui.close();
                        }
                    }
                });
            ui.add_enabled_ui(src, |ui| {
                ui.selectable_value(&mut m.source, true, "映射源目录");
            });
            ui.add_enabled_ui(dst, |ui| {
                ui.selectable_value(&mut m.source, false, "映射目标目录");
            });
        });
        let source = m.source;
        let path = if source {
            &j.source.path
        } else {
            &j.target.path
        };
        trim(ui, &format!(r"{}:\    →    {path}", m.letter()), blue());
        ui.colored_label(
            amber(),
            "盘符直通原目录，修改和删除会立即影响原文件。过滤规则只限制传输。",
        );
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            badge(ui, j.mode.label(), blue());
            badge(ui, j.trigger.label(), green());
            if ui.add_enabled(src && (j.mode != JobMode::Mirror || !source || j.trigger != Trigger::Watch),
                 Button::new("设为实时镜像")).on_hover_text("改为映射本机源目录，实时监控变更。保存前可取消，目标端多出的文件将移入版本区。").clicked() {
                m.source = true;
                j.mode = JobMode::Mirror;
                j.trigger = Trigger::Watch;
                j.vss = false;
                j.skip_empty = false;
                j.auto_replace = false;
            }
        });
        if !m.source {
            ui.colored_label(
                amber(),
                "修改目标不会触发反向上传。单向任务可能覆盖这些修改。",
            );
        } else if j.mode == JobMode::Mirror {
            ui.weak("以源为准，目标多出的文件移入版本区。源为空或全被过滤时会阻止清空目标。");
        } else {
            ui.weak(views::mode_tip(j.mode));
        }
        if j.trigger != Trigger::Manual {
            ui.checkbox(&mut j.auto_replace, "允许自动替换和镜像隔离")
                .on_hover_text("不勾选时，遇到覆盖或隔离会暂停自动传输，等待手动确认。");
        }
        ui.weak("定时请选「自动执行」。新计划需先预览并成功执行一次。");
        ui.weak("正常退出解除映射。登录时恢复请勾选「设置 → 开机启动」。");
    }
}
