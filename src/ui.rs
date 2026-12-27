use crate::{
    baidu, bridge,
    core::{format_bytes, format_duration, JobMode},
    engine::{self, Folder, Plan, Totals, Work},
    platform::{self, Startup},
    schedule::Schedule,
    store::*,
};
use egui::{
    self, Button, Color32 as Color, Context, Key, Label, RichText, ScrollArea, Stroke, TextEdit,
    Ui, Vec2,
};
use std::{path::PathBuf, time::Duration};
mod style;
use style::*;
mod close;
mod connections;
mod dashboard;
mod dialogs;
mod drive;
mod preferences;
mod preview;
mod resident;
#[cfg(test)]
mod tests;
mod transfers;
mod views;
mod wizard;
#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Changes,
    Transfers,
    Conflicts,
    Options,
    Records,
    Issues,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialog {
    None,
    Connections,
    Browse,
    About,
    Preferences,
    Remove,
    Forget,
}
enum Reply {
    Preview(Job, Plan),

    Selection(bool, End),
    Browse(Folder),
    Connected(String),
    Remotes(Vec<(String, &'static str)>),
    RemoteAdded(String, &'static str),
    RemoteRemoved(String),
    Tested(usize),
    NativeQr(crate::native::Qr),
    NativeConnected(Kind),
}
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Purpose {
    #[default]
    Manage,
    Quick {
        upload: bool,
    },
    Wizard {
        source: bool,
    },
}
#[derive(Default)]
struct Accounts {
    baidu_saved_key: Option<String>,
    cloud: baidu::Credentials,
    code: String,
    token: bool,
    other: bridge::Form,
    names: Vec<(String, &'static str)>,
    loaded: bool,
    purpose: Purpose,
    provider: Option<&'static str>,
    selected: Option<String>,
    selected_kind: Option<Kind>,
    connected: bool,
    app: String,
    ali_connected: bool,
    p115_connected: bool,
    ali_auth: crate::native::Auth,
    p115_auth: crate::native::Auth,
    oauth_state: String,
    qr: Option<crate::native::Qr>,
}
struct Wizard {
    draft: Job,
    create: bool,
    step: usize,
}
struct App {
    preview_view: preview::PreviewView,
    wizard: Option<Wizard>,
    properties: bool,
    marks: std::collections::BTreeSet<String>,
    dir: PathBuf,
    settings: Settings,
    scheduled: Schedule,
    status: String,
    error: bool,
    plan: Option<(Job, Plan)>,
    execute_after_preview: bool,
    preview_tab: usize,
    page: Page,
    dialog: Dialog,
    queue: crate::queue::Queue,
    work: Option<Work<Reply>>,
    total: Totals,
    issues: Vec<String>,
    pending: crate::retry::Pending,
    recent_transfer: std::collections::VecDeque<(String, crate::transfer_stats::FileProgress)>,
    history: History,
    startup: Res<Startup>,
    accounts: Accounts,
    folder: Folder,
    source_side: bool,
    restore: bool,
    search: String,
    // Cached browser rows. Directory dialogs can contain tens of thousands of
    // entries, so do not rebuild and lowercase every row on every egui frame.
    browser_filter_search: Option<String>,
    browser_filter_restore: bool,
    browser_filter_source_side: bool,
    browser_rows: Vec<usize>,
    close_prompt: Option<close::Prompt>,
    closing: bool,
    background: bool,
    wake: resident::WakeTarget,
    preferences: RuntimeOptions,
    capture: Option<PathBuf>,
    #[cfg(feature = "validation")]
    frame: u32,
    last_run: Option<String>,
    virtual_drives: drive::Drives,
}

fn browser_filter_cache_stale(
    cached_search: Option<&str>,
    search: &str,
    cached_restore: bool,
    restore: bool,
    cached_source_side: bool,
    source_side: bool,
    cached_rows: usize,
    items: usize,
) -> bool {
    cached_search != Some(search)
        || cached_restore != restore
        || cached_source_side != source_side
        || cached_rows > items
}

impl App {
    #[cfg(test)]
    fn new(ctx: &Context, dir: PathBuf, launch: Vec<PathBuf>, capture: Option<PathBuf>) -> Self {
        let mut app = Self::load(dir, launch, capture);
        app.attach(ctx);
        app
    }
    fn attach(&mut self, ctx: &Context) {
        style::configure(
            ctx,
            style::desired_theme(ctx, self.settings.light, self.settings.follow_system),
        );
        let ctx = ctx.clone();
        self.wake.set(Some(std::sync::Arc::new(move |delay| {
            ctx.request_repaint_after(delay)
        })));
        self.startup = platform::startup(None);
    }
    fn load(dir: PathBuf, launch: Vec<PathBuf>, capture: Option<PathBuf>) -> Self {
        let (mut settings, warning) = load(&dir);
        #[cfg(feature = "validation")]
        if capture.is_some() && std::env::args_os().any(|a| a == "--light") {
            settings.light = true;
        }
        if !launch.is_empty() {
            Self::import(&mut settings, launch);
        }
        let mut virtual_drives = drive::Drives::default();
        if capture.is_none() {
            virtual_drives.refresh(&settings.jobs);
        }
        let wake = resident::WakeTarget::default();
        let scheduled = Schedule::with_wake(
            if capture.is_none() {
                settings.jobs.clone()
            } else {
                vec![]
            },
            Some(wake.callback()),
        );
        let mut status = if warning.is_empty()
            && std::env::current_exe().is_ok_and(|p| p.with_file_name("data") != dir)
        {
            format!("程序目录只读，数据保存在 {}", dir.display())
        } else if warning.is_empty() {
            "就绪  ·  选择源和目标，然后预览变更".to_string()
        } else {
            warning.clone()
        };
        let mut accounts = Accounts::default();
        match Vault::load(&dir) {
            Ok(v) => {
                if let Some(token) = v.baidu {
                    if !token.client_secret.is_empty() && !token.client_id.is_empty() {
                        accounts.baidu_saved_key = Some(token.client_id.clone());
                    }
                    accounts.connected = true;
                    accounts.app = token.app_name.clone();
                    accounts.cloud.app_name = token.app_name;
                    accounts.cloud.client_id = token.client_id
                }
                if let Some(auth) = v.ali {
                    accounts.ali_connected = true;
                    accounts.ali_auth = auth;
                }
                if let Some(auth) = v.p115 {
                    accounts.p115_connected = true;
                    accounts.p115_auth = auth;
                }
            }
            Err(e) => status = e,
        }
        let history = History::load(&dir);
        let pending = crate::retry::Pending::load(&dir);
        let mut queue = crate::queue::Queue::default();
        queue.options = settings.runtime;
        Self {
            preview_view: Default::default(),
            wake,
            preferences: settings.runtime,
            background: false,
            wizard: None,
            properties: false,
            marks: Default::default(),
            dir,
            settings,
            scheduled,
            status,
            error: !warning.is_empty(),
            page: Page::Changes,
            plan: None,
            execute_after_preview: false,
            preview_tab: 0,
            queue,
            work: None,
            dialog: Dialog::None,
            total: Totals::default(),
            issues: vec![],
            pending,
            recent_transfer: Default::default(),
            history,
            startup: platform::startup(None),
            accounts,
            folder: Folder::default(),
            source_side: false,
            restore: false,
            search: String::new(),
            browser_filter_search: None,
            browser_filter_restore: false,
            browser_filter_source_side: false,
            browser_rows: Vec::new(),
            close_prompt: None,
            closing: false,
            capture,
            #[cfg(feature = "validation")]
            frame: 0,
            last_run: None,
            virtual_drives,
        }
    }
    fn job(&self) -> &Job {
        if let Some(w) = &self.wizard {
            &w.draft
        } else {
            &self.settings.jobs[self.settings.chosen]
        }
    }
    fn edit(&mut self) -> &mut Job {
        if let Some(w) = &mut self.wizard {
            &mut w.draft
        } else {
            &mut self.settings.jobs[self.settings.chosen]
        }
    }
    fn import(settings: &mut Settings, paths: Vec<PathBuf>) {
        let Some(p) = paths.first() else { return };
        let j = Job {
            source: End::local(p.display().to_string()),
            target: paths
                .get(1)
                .map(|p| End::local(p.display().to_string()))
                .unwrap_or_default(),
            name: p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
            ..Default::default()
        };
        if settings.jobs.len() == 1 && settings.jobs[0] == Job::default() {
            settings.jobs[0] = j;
        } else {
            settings.chosen = settings.jobs.len();
            settings.jobs.push(j);
        }
    }
    fn save(&mut self) -> bool {
        if self.capture.is_some() {
            return true;
        }
        if let Err(e) = crate::virtual_drive::validate_paths(&self.settings.jobs) {
            self.bad(e);
            return false;
        }
        match save(&self.dir, &self.settings) {
            Ok(()) => {
                self.queue.options = self.settings.runtime;
                self.scheduled.update(self.settings.jobs.clone());
                if !self.closing {
                    self.virtual_drives.refresh_changed(&self.settings.jobs);
                }
                true
            }
            Err(e) => {
                self.bad(format!("保存失败，请检查数据目录权限。{e}"));
                false
            }
        }
    }
    fn info(&mut self, text: impl Into<String>) {
        self.status = text.into();
        self.error = false;
    }
    fn bad(&mut self, text: impl Into<String>) {
        self.status = text.into();
        self.error = true;
    }
    fn clear(&mut self) {
        self.execute_after_preview = false;
        self.preview_view = Default::default();
        self.plan = None;
        self.page = Page::Changes;
        self.total = Totals::default();
        // Keep all failed tasks visible until the user clears the list.
        self.last_run = None;
    }
    fn retry_failed(&mut self) {
        if !self.can_start() {
            self.bad("请先等待当前任务结束，再重新核对失败项");
            return;
        }
        let Some(paths) = self.pending.get(self.job()).map(|p| p.to_vec()) else {
            self.bad("当前任务没有可重试的失败文件，请先重新预览");
            return;
        };
        if paths.is_empty() || !engine::can_retry(self.job()) {
            self.bad("当前任务不支持按失败文件重试，请重新预览");
            return;
        }
        let account = self.pending.account(self.job());
        let dir = self.dir.clone();
        let job = self.job().clone();
        let policy = self.settings.runtime.policy;
        self.clear();
        self.info(format!("正在重新核对 {} 个失败文件", paths.len()));
        self.work = Some(self.preview_worker("重试失败文件预览", move |c| {
            c.enable_preview();
            c.configure(&policy, &job);
            c.tune_worker();
            if let Some(expected) = account {
                if Vault::load(&dir)?.account != expected {
                    return Err("百度账号已变化，请完整预览后执行".into());
                }
            }
            engine::preview_retry(&dir, &job, &paths, c).map(|p| Reply::Preview(job, p))
        }));
    }
    fn assign(&mut self, source: bool, e: End) {
        self.clear();
        if source {
            self.edit().source = e
        } else {
            self.edit().target = e
        }
        self.dialog = Dialog::None;
    }
    fn fresh(&mut self, j: Job) {
        self.wizard = Some(Wizard {
            draft: j,
            create: true,
            step: 0,
        });
        self.info("新建任务，完成后才保存");
    }
    fn new_job(&mut self) {
        self.fresh(Job {
            name: format!(
                "备份任务 {}",
                if self.settings.jobs.len() == 1 && self.job() == &Job::default() {
                    1
                } else {
                    self.settings.jobs.len() + 1
                }
            ),
            ..Default::default()
        })
    }
    fn baidu_path(&self) -> String {
        if self.accounts.app.is_empty() {
            "/".into()
        } else {
            format!("/apps/{}", self.accounts.app)
        }
    }
    fn open_picker(&mut self, source: bool, restore: bool) {
        let mut e = if source {
            self.job().source.clone()
        } else {
            self.job().target.clone()
        };
        if restore {
            if e.path.is_empty() || e.file {
                self.bad("请先填写需要恢复的文件夹");
                return;
            }
            e = e.child(".FileFlowTrash");
        }
        self.restore = restore;
        self.source_side = source;
        if e.kind == Kind::Local && !restore {
            self.pick_local(source, false);
            return;
        }
        if e.kind != Kind::Local && e.file {
            e.path = e
                .path
                .rsplit_once('/')
                .map(|x| x.0)
                .or_else(|| e.path.split_once(':').map(|(n, _)| &e.path[..n.len() + 1]))
                .unwrap_or_default()
                .to_owned();
            e.file = false;
        }
        if e.kind == Kind::Baidu {
            if !self.accounts.connected {
                self.pick_connection(source);
                self.select_provider("baidu");
                return;
            }

            if e.path.is_empty() {
                e.path = "/".into();
            } else if e.path != "/" {
                e.path = e.path.trim_end_matches('/').to_owned();
            }
        }
        if e.kind == Kind::Remote && !e.path.contains(':') {
            self.pick_connection(source);
            return;
        }
        self.folder = Folder::default();
        self.browse(e)
    }
    fn browse(&mut self, e: End) {
        let dir = self.dir.clone();
        self.search.clear();
        self.browser_rows.clear();
        self.browser_filter_search = None;
        self.work = Some(Work::spawn("正在读取目录", move |c| {
            engine::browse(&dir, e, c).map(Reply::Browse)
        }))
    }
    fn pick_local(&mut self, source: bool, file: bool) {
        self.work = Some(Work::spawn("选择路径", move |_| {
            let path = platform::pick(file).ok_or("已取消选择")?;
            Ok(Reply::Selection(
                source,
                End::local(path.display().to_string()),
            ))
        }))
    }
    fn preview_worker(
        &self,
        label: &str,
        run: impl FnOnce(&crate::Control) -> Res<Reply> + Send + 'static,
    ) -> Work<Reply> {
        let wake = self.wake.callback();
        Work::spawn(label, move |c| {
            let result = run(c);
            // Wake the active window or tray after the join handle settles.
            // Periodic progress updates remain the fallback.
            wake(Duration::from_millis(2));
            result
        })
    }
    fn preview(&mut self) {
        if self.work.is_some() {
            return;
        }
        if self.queue.find(self.job()).is_some() {
            self.page = Page::Transfers;
            self.info("当前任务已在队列中");
            return;
        }
        self.clear();
        if !self.save() {
            return;
        }
        let dir = self.dir.clone();
        let j = self.job().clone();
        self.info("正在比较两端的文件");
        let policy = self.settings.runtime.policy;
        self.work = Some(self.preview_worker("预览变更", move |c| {
            c.enable_preview();
            c.configure(&policy, &j);
            c.tune_worker();
            engine::preview(&dir, &j, c).map(|p| Reply::Preview(j, p))
        }))
    }
    fn execute_direct(&mut self) {
        if self.work.is_some() || self.queue.find(self.job()).is_some() {
            return;
        }
        self.clear();
        if !self.save() {
            return;
        }
        let dir = self.dir.clone();
        let j = self.job().clone();
        let policy = self.settings.runtime.policy;
        let allow_streaming = self.queue.empty()
            && (j.source.kind.native() || j.target.kind.native())
            && matches!(j.mode, JobMode::Backup | JobMode::TwoWay)
            && !j.verify
            && !j.source.file
            && !j.target.file;
        self.info(if allow_streaming {
            "正在边核对边传输，替换前保留旧版，冲突请在任务页处理"
        } else {
            "正在后台核对文件，检查完成后会开始传输"
        });
        self.execute_after_preview = true;
        self.work = Some(self.preview_worker(
            if allow_streaming {
                "边核对边传输"
            } else {
                "检查差异并执行"
            },
            move |c| {
                c.enable_preview();
                c.configure(&policy, &j);
                c.tune_worker();
                c.start_transfer(&j);
                engine::preview_for_direct_execution(&dir, &j, c, allow_streaming)
                    .map(|p| Reply::Preview(j, p))
            },
        ));
    }
    fn confirm(&mut self) {
        if self.work.is_some() {
            return;
        }
        if self.plan.as_ref().map_or(true, |(j, _)| j != self.job()) {
            self.execute_direct();
            return;
        }
        let (_, p) = self.plan.as_ref().unwrap();
        let t = p.totals();
        if t.conflicts > 0 {
            self.page = Page::Conflicts;
            self.bad("请选择要保留的文件，再开始执行");
            return;
        }
        self.start(None);
    }
    fn start(&mut self, auto: Option<(Job, Option<crate::schedule::Batch>)>) {
        self.dialog = Dialog::None;
        let (job, plan, batch) = match auto {
            None => {
                let Some((j, p)) = self.plan.take() else {
                    return;
                };
                self.preview_view = Default::default();
                if &j != self.job() {
                    self.bad("任务有修改，请重新预览");
                    return;
                }
                self.total = Totals::default();
                (j, Some(p), None)
            }
            Some((j, batch)) => {
                self.total = Totals::default();
                (j, None, batch)
            }
        };
        let manual = plan.is_some();
        let name = job.name.clone();
        let result = if batch.is_none() {
            self.queue.push(job, plan)
        } else {
            self.queue.push_with_batch(job, plan, batch)
        };
        match result {
            Err(e) => self.bad(e),
            Ok(()) => {
                if manual {
                    self.page = Page::Transfers;
                    self.last_run = None
                }
                self.info(format!("已加入传输队列 · {name}"));
                if manual {
                    self.queue_tick();
                }
            }
        }
    }
    // Direct runs hand off to the transfer queue even when there is no window.
    fn tick_tasks(&mut self) {
        self.drive_tick();
        self.queue_tick();
        if let Some(work) = self.work.as_mut() {
            if let Some(result) = work.poll() {
                let work = self.work.take().unwrap();
                let stop = work.ctrl.cancelled();
                let execute_after_preview = std::mem::take(&mut self.execute_after_preview);
                self.issues.splice(0..0, work.ctrl.errors());
                self.issues.truncate(500);
                if execute_after_preview && !stop && result.is_err() && work.ctrl.progress().3 > 0 {
                    let job = self.job().clone();
                    self.update_retry_files(&job, work.ctrl.take_failed_paths());
                    self.issues.insert(0, "任务在核对期间中断，重新核对失败项只处理已记录的文件。请再完整核对其余目录。".into());
                }
                for row in work.ctrl.activity_snapshot().into_iter().rev() {
                    if self.recent_transfer.len() == crate::control::RECENT_ACTIVITY {
                        self.recent_transfer.pop_front();
                    }
                    self.recent_transfer
                        .push_back((self.job().name.clone(), row));
                }
                match result {
                    Ok(Reply::Preview(j, p)) if !stop && &j == self.job() => {
                        let t = p.totals();
                        self.preview_view.finish(work.ctrl.take_details());
                        if t.conflicts > 0 {
                            self.page = Page::Conflicts;
                        }
                        self.info(format!(
                            "{}  ·  共 {} 项  ·  {}  {}",
                            if p.is_retry() {
                                "失败项核对完成"
                            } else {
                                "预览完成"
                            },
                            t.count,
                            format_bytes(t.bytes),
                            p.scan_summary()
                        ));
                        self.plan = Some((j, p));
                        if execute_after_preview {
                            self.confirm();
                        }
                    }
                    Ok(Reply::Browse(dir)) if !stop => {
                        self.marks.clear();
                        self.folder = dir;
                        self.browser_rows.clear();
                        self.browser_filter_search = None;
                        self.dialog = Dialog::Browse;
                        self.info("已读取目录")
                    }
                    Ok(Reply::Selection(side, e)) if !stop => self.assign(side, e),
                    Ok(Reply::Connected(app)) => self.baidu_connected(app),
                    Ok(Reply::Remotes(names)) if !stop => {
                        self.accounts.names = names;
                        self.accounts.loaded = true;
                        self.info("选择已保存的连接，或添加新的云盘和服务器");
                    }
                    Ok(Reply::RemoteAdded(name, label)) => self.remote_added(name, label),
                    Ok(Reply::RemoteRemoved(name)) => self.remote_removed(name),
                    Ok(Reply::NativeQr(qr)) => {
                        self.accounts.qr = Some(qr);
                        self.info("请用 115 客户端扫码，确认后再点击完成授权");
                    }
                    Ok(Reply::NativeConnected(kind)) => self.native_connected(kind),
                    Ok(Reply::Tested(items)) if !stop => {
                        self.info(format!("已连接，当前目录共有 {items} 项"))
                    }
                    _ if stop => self.info("已停止。重新预览后可继续传输"),
                    Err(e) if e == "已取消选择" => self.info(e),
                    Err(e) => {
                        self.bad(&e);
                        self.issues.insert(0, e);
                        if self.dialog == Dialog::None {
                            self.page = Page::Issues
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    fn tick(&mut self, ctx: &Context) {
        style::refresh_theme(ctx, self.settings.light, self.settings.follow_system);
        self.tick_tasks();
        if self.virtual_drives.busy() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if self.closing {
            if self.work.is_none() && self.queue.empty() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }
        if let Some(msg) = self.scheduled.warning() {
            self.bad(msg)
        }
        if self.capture.is_none() {
            self.dispatch_ready();
            let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
            if let Some(delay) = self.scheduled.next_wake(minimized) {
                ctx.request_repaint_after(delay);
            }
        }
    }
}
impl App {
    fn draw(&mut self, ctx: &Context) {
        if ctx.input(|i| i.viewport().close_requested()) && self.capture.is_none() {
            self.request_close(ctx);
        }
        self.tick(ctx);
        #[cfg(feature = "validation")]
        if self.frame == 0 && self.capture.is_some() {
            if std::env::args_os().any(|a| a == "--show-close") {
                self.close_prompt = Some(Default::default());
            }
            if std::env::args_os().any(|a| a == "--show-connection") {
                self.connections()
            }
            if std::env::args_os().any(|a| a == "--show-queue") {
                self.page = Page::Transfers
            }
            if std::env::args_os().any(|a| a == "--show-options") {
                self.page = Page::Options
            }
            if std::env::args_os().any(|a| a == "--show-performance") {
                self.open_preferences()
            }
            if std::env::args_os().any(|a| a == "--show-wizard") {
                self.new_job()
            }
            if std::env::args_os().any(|a| a == "--show-drive") {
                self.modify(wizard::DRIVE);
            }
            if std::env::args_os().any(|a| a == "--show-advanced") {
                self.new_job();
                self.wizard.as_mut().unwrap().step = 6;
            }
            if std::env::args_os().any(|a| a == "--show-target") {
                self.fresh(Job {
                    target: End {
                        kind: Kind::Baidu,
                        path: "/apps/应用名称/备份".into(),
                        file: false,
                    },
                    ..Default::default()
                });
                self.wizard.as_mut().unwrap().step = 2;
            }
            if std::env::args_os().any(|a| a == "--show-preview")
                && self.job().source.kind == Kind::Local
                && self.job().target.kind == Kind::Local
                && !self.job().source.path.starts_with(r"\\")
                && !self.job().target.path.starts_with(r"\\")
            {
                self.preview()
            }
        }
        if !self.closing && self.close_prompt.is_none() && self.capture.is_none() {
            self.inputs(ctx);
        }
        let old = self.settings.jobs[self.settings.chosen].clone();
        self.chrome(ctx);
        if self.wizard.is_none()
            && &old != self.job()
            && self.plan.as_ref().is_some_and(|(j, _)| j != self.job())
        {
            self.plan = None;
            self.preview_view = Default::default();
            self.info("配置已变化，请重新预览")
        }
        if self.close_prompt.is_some() {
            self.close_ui(ctx);
        } else if self.dialog == Dialog::None && self.wizard.is_some() {
            self.wizard_ui(ctx)
        } else {
            self.dialogs(ctx);
        }
        if self.work.is_some() || !self.queue.empty() {
            let paused = !self.closing && self.work.is_none() && self.queue.held();
            let delay = if paused { 1000 } else { 90 };
            ctx.request_repaint_after(Duration::from_millis(delay))
        }
        #[cfg(feature = "validation")]
        if self.capture.is_some() {
            self.capture_frame(ctx)
        }
    }
    fn shutdown(&mut self) {
        self.wake.set(None);
        self.closing = true;
        self.queue.cancel_all();
        self.work.take();
        self.plan = None;
        if self.capture.is_none() {
            if !self.save() {
                platform::notice(&self.status);
            }
        }
        self.virtual_drives.shutdown();
    }
}
pub use resident::launch;
