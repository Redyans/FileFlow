//! Windows 和托盘共用同一个 App。窗口销毁后不持有 egui 上下文，传输、盘符和监控保持原状。
use super::*;
use crate::{
    schedule::Wake,
    tray::{Action, Tray},
    virtual_drive::mapping,
};
use std::sync::{Arc, Mutex};

#[derive(Default, Clone)]
pub(super) struct WakeTarget(Arc<Mutex<Option<Wake>>>);
impl WakeTarget {
    pub fn set(&self, next: Option<Wake>) {
        *self.0.lock().unwrap() = next;
    }
    pub fn callback(&self) -> Wake {
        let target = self.clone();
        Arc::new(move |delay| {
            let handler = target.0.lock().unwrap().clone();
            if let Some(handler) = handler {
                handler(delay)
            }
        })
    }
}

struct Window<'a>(&'a mut App, crate::caption::Caption);
impl eframe::App for Window<'_> {
    fn update(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.0.draw(ctx);
        self.1
            .set_label(self.0.settings.runtime.close_action.caption());
    }
    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.0.wake.set(None);
    }
}

impl App {
    fn has_pending_interaction(&self) -> bool {
        self.work.is_some()
            || self.wizard.is_some()
            || self.dialog != Dialog::None
            || self.plan.is_some()
    }

    pub(super) fn dispatch_ready(&mut self) {
        if self.has_pending_interaction() || self.closing {
            return;
        }
        if let Some((job, batch)) = self.scheduled.pop_batch_for(&self.queue) {
            if self.settings.jobs.contains(&job) && job.armed() {
                self.start(Some((job, batch)));
            }
        }
    }

    pub(super) fn prepare_tray(&mut self) -> bool {
        if self.closing || !self.save() {
            return false;
        }
        self.background = true;
        true
    }

    pub(super) fn begin_exit(&mut self) {
        self.close_prompt = None;
        self.background = false;
        self.closing = true;
        if let Some(work) = &self.work {
            work.ctrl.cancel();
        }
        self.queue.cancel_all();
        self.info("正在安全停止，请稍候");
    }

    pub(super) fn pause_all(&mut self, pause: bool) {
        self.queue.pause_all(pause);
        if let Some(work) = &self.work {
            work.ctrl.pause(pause);
        }
    }

    fn sync_now(&mut self) {
        if self.queue.held() {
            return;
        }
        if self.has_pending_interaction() {
            self.bad("请双击托盘图标，完成当前操作后再运行已批准的任务");
            return;
        }
        let mut count = 0;
        for job in &self.settings.jobs {
            if !job.armed()
                || self
                    .queue
                    .entries
                    .iter()
                    .any(|e| e.job.approved == job.approved)
            {
                continue;
            }
            if let Err(e) = self.queue.push(job.clone(), None) {
                self.bad(e);
                return;
            }
            count += 1;
        }
        if count == 0 {
            self.info("没有可加入队列的已批准计划");
        } else {
            self.info(format!("已加入 {count} 个自动任务"));
        }
    }

    fn background_loop(&mut self) {
        let tray = match Tray::new() {
            Ok(tray) => tray,
            Err(e) => {
                self.bad(e);
                return;
            }
        };
        let wake = tray.waker();
        self.wake.set(Some(Arc::new(move |_| wake())));
        loop {
            self.tick_tasks();
            if let Some(warning) = self.scheduled.warning() {
                self.bad(warning);
            }
            self.dispatch_ready();
            let letters = self
                .settings
                .jobs
                .iter()
                .filter_map(mapping)
                .map(|m| m.letter())
                .filter(|&l| self.virtual_drives.connected(l))
                .collect();
            let status = if self.queue.held() {
                "已暂停传输和自动调度".to_string()
            } else if let Some(work) = &self.work {
                format!("{} · 双击查看进度", work.label)
            } else if self.has_pending_interaction() {
                "双击返回未完成的操作，完成后恢复自动调度".to_string()
            } else if !self.queue.empty() {
                format!(
                    "{} · 当前队列 {} 项",
                    self.settings.runtime.policy.preset.label(),
                    self.queue.entries.len()
                )
            } else if self.error || !self.issues.is_empty() {
                "有任务需要检查，双击查看失败明细".to_string()
            } else {
                self.status.clone()
            };
            tray.update(self.queue.held(), letters, &status);
            let delay = if self.virtual_drives.busy()
                || self.work.is_some()
                || (!self.queue.empty() && !self.queue.held())
            {
                Duration::from_millis(100)
            } else if self.queue.held() {
                Duration::from_secs(30)
            } else {
                self.scheduled
                    .next_wake(true)
                    .unwrap_or(Duration::from_secs(3600))
            };
            match tray.recv_timeout(delay) {
                None | Some(Action::Wake) => (),
                Some(Action::Pause) => self.pause_all(true),
                Some(Action::Resume) => {
                    self.pause_all(false);
                    self.info("已恢复传输与自动调度");
                }
                Some(Action::Sync) => self.sync_now(),
                Some(Action::Open(l)) => {
                    if let Err(e) = self.virtual_drives.open(l) {
                        self.bad(e);
                        self.virtual_drives.refresh(&self.settings.jobs);
                    }
                }
                Some(Action::Show) => {
                    if self.has_pending_interaction() {
                        break;
                    } else if self.queue.held() || !self.queue.empty() {
                        self.page = Page::Transfers;
                    } else if !self.issues.is_empty() {
                        self.page = Page::Issues;
                    }
                    break;
                }
                Some(Action::Exit) => {
                    self.begin_exit();
                    break;
                }
            }
        }
        self.wake.set(None);
    }

    fn window(&mut self, dimensions: [f32; 2], scale: f32) -> Res<()> {
        let font = std::thread::Builder::new()
            .name("FileFlow-font".into())
            .spawn(style::font_bytes)
            .ok();
        let options = eframe::NativeOptions {
            run_and_return: true,
            viewport: egui::ViewportBuilder::default()
                .with_inner_size(dimensions)
                .with_min_inner_size([800., 550.])
                .with_icon(style::icon()),
            ..Default::default()
        };
        eframe::run_native(
            "FileFlow  ·  文件同步与备份",
            options,
            Box::new(move |cc| {
                if let Some(worker) = font {
                    let _ = worker.join();
                }
                if scale > 0. {
                    cc.egui_ctx.set_zoom_factor(
                        scale / cc.egui_ctx.native_pixels_per_point().unwrap_or(1.),
                    );
                }
                self.attach(&cc.egui_ctx);
                let mut caption = crate::caption::Caption::new(cc);
                caption.set_label(self.settings.runtime.close_action.caption());
                Ok(Box::new(Window(self, caption)))
            }),
        )
        .map_err(err)
    }
}

pub fn launch(
    dir: PathBuf,
    paths: Vec<PathBuf>,
    capture: Option<PathBuf>,
    dimensions: [f32; 2],
    scale: f32,
    autostart: bool,
    tray: bool,
) -> Res<()> {
    let quiet_allowed = capture.is_none() && paths.is_empty();
    let mut app = App::load(dir, paths, capture);
    app.background =
        quiet_allowed && !app.error && (tray || (autostart && app.settings.runtime.quiet_login));
    let result = loop {
        if app.background {
            app.background_loop();
            app.background = false;
            if app.closing {
                break Ok(());
            }
        }
        if let Err(e) = app.window(dimensions, scale) {
            break Err(e);
        }
        if !app.background {
            break Ok(());
        }
    };
    app.shutdown();
    result
}
