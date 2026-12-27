use super::*;
use egui::{Modifiers, ViewportCommand};

#[derive(Default)]
pub(super) struct Prompt {
    remember: bool,
    error: Option<String>,
}

impl CloseAction {
    pub(super) const ALL: [Self; 4] = [Self::Ask, Self::Tray, Self::Taskbar, Self::Exit];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Ask => "每次询问",
            Self::Tray => "最小化到系统托盘",
            Self::Taskbar => "最小化到任务栏",
            Self::Exit => "关闭并退出",
        }
    }

    pub(super) fn caption(self) -> &'static str {
        if self == Self::Ask {
            "选择关闭方式"
        } else {
            self.label()
        }
    }
}

impl App {
    // A Close command sent by the menus or after a choice can arrive as a
    // second close request. Only user-initiated requests open the prompt.
    pub(super) fn request_close(&mut self, ctx: &Context) {
        if self.background {
            return;
        }
        if !self.closing {
            match self.settings.runtime.close_action {
                CloseAction::Ask => {
                    self.close_prompt.get_or_insert_with(Default::default);
                    if ctx.input(|i| i.viewport().minimized == Some(true)) {
                        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                        ctx.send_viewport_cmd(ViewportCommand::Focus);
                    }
                }
                CloseAction::Tray => {
                    if self.prepare_tray() {
                        return;
                    }
                }
                CloseAction::Taskbar => ctx.send_viewport_cmd(ViewportCommand::Minimized(true)),
                CloseAction::Exit => self.begin_exit(),
            }
        }
        if !self.closing || self.work.is_some() || !self.queue.empty() {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        }
    }

    pub(super) fn save_close_action(&mut self, action: CloseAction) -> bool {
        let old = self.settings.runtime.close_action;
        self.settings.runtime.close_action = action;
        if !self.save() {
            self.settings.runtime.close_action = old;
            return false;
        }
        self.preferences.close_action = action;
        true
    }

    pub(super) fn close_ui(&mut self, ctx: &Context) {
        let Some(mut prompt) = self.close_prompt.take() else {
            return;
        };
        let key = |k| ctx.input_mut(|i| i.consume_key(Modifiers::NONE, k));
        if key(Key::Escape) {
            ctx.request_repaint();
            return;
        }
        if key(Key::R) {
            prompt.remember = !prompt.remember;
        }
        let mut choice = None;
        let mut cancel = false;
        let modal = egui::Modal::new("close-main-window".into())
            .frame(egui::Frame::popup(&ctx.style()).inner_margin(16))
            .show(ctx, |ui| {
                ui.set_width(434_f32.min(ctx.content_rect().width() - 56.));
                ui.horizontal(|ui| {
                    logo(ui);
                    heading(ui, CloseAction::Ask.caption());
                });
                ui.add_space(4.);
                ui.label("要关闭并退出，还是最小化后继续运行？");
                ui.weak("最小化后同步继续，双击系统托盘图标或点击任务栏按钮可恢复窗口。");
                if self.work.is_some() || !self.queue.empty() {
                    ui.colored_label(amber(), "退出会停止当前操作并取消排队任务。");
                }
                if self.wizard.is_some() || self.dialog == Dialog::Preferences {
                    ui.colored_label(amber(), "退出会丢弃尚未保存的设置。");
                }
                if self.settings.jobs.iter().any(|j| j.virtual_drive.is_some()) {
                    ui.weak("退出时会解除本次创建的虚拟盘映射。");
                }
                ui.add_space(4.);
                ui.horizontal_wrapped(|ui| {
                    for (action, shortcut, tip) in [
                        (CloseAction::Tray, Key::T, "仅保留右下角通知区图标 (T)"),
                        (CloseAction::Taskbar, Key::M, "保留任务栏按钮 (M)"),
                        (CloseAction::Exit, Key::X, "停止同步并退出 FileFlow (X)"),
                    ] {
                        let button = if action == CloseAction::Tray {
                            main_button(action.label())
                        } else {
                            Button::new(action.label())
                        };
                        if ui.add(button).on_hover_text(tip).clicked() || key(shortcut) {
                            choice = Some(action);
                        }
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.checkbox(&mut prompt.remember, "记住我的选择")
                        .on_hover_text("可在「设置 → 启动与常驻」恢复每次询问 (R)");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        cancel = ui.button("取消").on_hover_text("返回窗口 (Esc)").clicked();
                    });
                });
                if let Some(message) = &prompt.error {
                    ui.colored_label(red(), message);
                }
            });
        if cancel || modal.should_close() {
            ctx.request_repaint();
            return;
        }
        let Some(action) = choice else {
            self.close_prompt = Some(prompt);
            return;
        };
        ctx.request_repaint();
        if (prompt.remember && !self.save_close_action(action))
            || (!prompt.remember && action == CloseAction::Tray && !self.prepare_tray())
        {
            prompt.error = Some(self.status.clone());
            self.close_prompt = Some(prompt);
            return;
        }
        match action {
            CloseAction::Tray => {
                self.background = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            CloseAction::Taskbar => ctx.send_viewport_cmd(ViewportCommand::Minimized(true)),
            CloseAction::Exit => self.begin_exit(),
            CloseAction::Ask => unreachable!(),
        }
    }
}
