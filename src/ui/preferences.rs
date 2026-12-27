use super::*;
use crate::performance::Preset;

impl App {
    pub(super) fn open_preferences(&mut self) {
        self.preferences = self.settings.runtime;
        self.dialog = Dialog::Preferences;
    }
    pub(super) fn save_preferences(&mut self) {
        let old = self.settings.runtime;
        self.preferences.normalize();
        self.settings.runtime = self.preferences;
        if self.save() {
            self.close_dialog();
            self.info("性能和常驻设置已保存。正在执行的任务保留原速度设置。");
        } else {
            self.settings.runtime = old;
        }
    }
    pub(super) fn preferences_panel(&mut self, ui: &mut Ui) {
        let job = self.job().clone();
        let opts = &mut self.preferences;
        let p = &mut opts.policy;
        ScrollArea::vertical()
            .id_salt("performance")
            .max_height((ui.ctx().content_rect().height() - 162.).max(230.))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong("性能模式");
                    for v in Preset::ALL {
                        ui.selectable_value(&mut p.preset, v, v.label());
                    }
                });
                ui.weak(match p.preset {
                    Preset::Smart => "开启动态并发时，根据传输速度、CPU 和内存负载调节并发。",
                    Preset::Fast => "从允许的最高并发开始传输，仍遵守任务和平台的上限。",
                    Preset::Low => "最多同时运行两个任务，每个任务最多两路传输。",
                    Preset::Game => {
                        "单任务、单路传输，降低工作线程优先级，适合游戏或渲染期间使用。"
                    }
                });
                ui.add_space(4.);
                ui.horizontal_wrapped(|ui| {
                    ui.label("每任务并发上限");
                    ui.add(egui::DragValue::new(&mut p.max_workers).range(0..=32));
                    ui.weak("0 跟随任务");
                    ui.separator();
                    ui.colored_label(
                        blue(),
                        format!(
                            "最多 {} 个任务  ·  当前任务最多 {} 路",
                            p.parallel_jobs(),
                            p.workers(&job)
                        ),
                    );
                });
                ui.separator();
                ui.strong("每任务传输限速");
                ui.horizontal_wrapped(|ui| {
                    for (title, value) in [
                        ("上传", &mut p.upload_mib),
                        ("下载", &mut p.download_mib),
                        ("本地复制", &mut p.local_mib),
                    ] {
                        ui.label(title);
                        ui.add(
                            egui::DragValue::new(value)
                                .range(0..=10240)
                                .suffix(" MiB/s"),
                        );
                        ui.add_space(8.);
                    }
                });
                ui.weak("0 表示不限速。同一任务的文件共享额度，设置从下一次执行生效。");
                ui.separator();
                ui.strong("自动镜像保护");
                ui.horizontal_wrapped(|ui| {
                    ui.label("单次预计隔离达到");
                    ui.add(
                        egui::DragValue::new(&mut opts.isolation_limit)
                            .range(1..=10000)
                            .suffix(" 项"),
                    );
                    ui.label("时停止本次自动执行，等待手动预览确认。");
                });
                ui.weak("本机目标另有比例保护，隔离至少 5 项且达到目标文件数的一半时同样拦截。");
                ui.separator();
                ui.strong("启动与常驻");
                ui.checkbox(&mut opts.quiet_login, "开机启动时直接进入托盘")
                    .on_hover_text("开机启动开关位于「设置」菜单，手动双击仍打开主窗口。");
                ui.horizontal_wrapped(|ui| {
                    ui.label("关闭主窗口时");
                    for action in CloseAction::ALL {
                        ui.selectable_value(&mut opts.close_action, action, action.label());
                    }
                });
                ui.weak("双击系统托盘图标恢复窗口。彻底退出请用「文件 → 退出」或托盘右键菜单。");
                if !matches!(self.startup, Ok(Startup::On)) && opts.quiet_login {
                    ui.colored_label(
                        amber(),
                        "请在「设置」菜单启用或修复开机启动，静默登录选项才会生效。",
                    );
                }
            });
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("重置").clicked() {
                self.preferences = RuntimeOptions::default();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add(main_button("保存")).clicked() {
                    self.save_preferences();
                }
                if ui.button("取消").clicked() {
                    self.close_dialog();
                }
            });
        });
        if self.error {
            trim(ui, &self.status, red());
        }
    }
}
