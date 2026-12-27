use crate::{
    bridge, cloud,
    core::{self, paths, FilterRules, JobMode},
    store::*,
    Control,
};
use std::{path::Path, sync::Arc, thread, time::Instant};
pub enum Plan {
    Snapshot(crate::snapshot::Snapshot, Box<Plan>),
    Local(core::Plan),
    Cloud(cloud::Plan),
    Remote(bridge::Plan),
}
#[derive(Clone, Copy, Default)]
pub struct Totals {
    pub count: usize,
    pub bytes: u64,
    pub replaced: usize,
    pub isolated: usize,
    pub conflicts: usize,
}
impl Plan {
    pub fn is_retry(&self) -> bool {
        match self {
            Self::Local(p) => p.retry,
            Self::Cloud(p) => p.is_retry(),
            _ => false,
        }
    }
    pub fn totals(&self) -> Totals {
        let (count, bytes, replaced, isolated, conflicts) = match self {
            Self::Snapshot(_, p) => return p.totals(),
            Self::Local(p) => (
                p.operations.len(),
                p.total_bytes,
                p.overwrite_count(),
                p.quarantine_count(),
                p.conflicts.len(),
            ),
            Self::Cloud(p) => (
                p.len(),
                p.bytes,
                p.overwrites,
                p.isolates,
                p.conflicts.len(),
            ),
            Self::Remote(p) => (
                p.items.len(),
                p.total_bytes,
                p.overwrites,
                p.quarantines,
                p.conflicts.len(),
            ),
        };
        Totals {
            count,
            bytes,
            replaced,
            isolated,
            conflicts,
        }
    }
    pub fn row(&self, i: usize) -> (&str, &str, u64) {
        match self {
            Self::Snapshot(_, p) => p.row(i),
            Self::Local(p) => {
                let o = &p.operations[i];
                (
                    p.operation_label(i),
                    o.relative().to_str().unwrap_or_default(),
                    o.size(),
                )
            }
            Self::Cloud(p) => p.row(i),
            Self::Remote(p) => {
                let (label, name, size) = &p.items[i];
                (label, name, *size)
            }
        }
    }
    pub fn conflict(&self, i: usize) -> &str {
        match self {
            Self::Snapshot(_, p) => p.conflict(i),
            Self::Local(p) => p.conflicts[i].to_str().unwrap_or_default(),
            Self::Cloud(p) => &p.conflicts[i],
            Self::Remote(p) => &p.conflicts[i],
        }
    }
    pub fn resolve(&mut self, i: usize, forward: bool) {
        match self {
            Self::Snapshot(_, p) => p.resolve(i, forward),
            Self::Local(p) => p.resolve(i, forward),
            Self::Cloud(p) => p.resolve(i, forward),
            Self::Remote(p) => p.resolve(i, forward),
        }
    }
    pub fn scan_summary(&self) -> String {
        match self {
            Self::Snapshot(_, p) => format!("VSS 快照  ·  {}", p.scan_summary()),
            Self::Local(p) => format!(
                "源 {}  ·  目标 {}  ·  一致 {}  ·  改名或移动 {}",
                p.source_files,
                p.target_files,
                p.skipped_files,
                p.rename_count()
            ),
            Self::Cloud(p) => p.summary(),
            _ => String::new(),
        }
    }
    pub fn bulk_isolation(&self, limit: usize) -> bool {
        let n = self.totals().isolated;
        if n >= limit.max(1) {
            return true;
        }
        match self {
            Self::Snapshot(_, p) => p.bulk_isolation(limit),
            Self::Local(p) => n >= 5 && n.saturating_mul(2) >= p.target_files,
            _ => false,
        }
    }
    fn execute(self, dir: &Path, j: &Job, c: &Control) -> Res<()> {
        if self.totals().conflicts != 0 {
            return Err("请先处理冲突".into());
        }
        match self {
            Self::Snapshot(snapshot, p) => {
                let mut frozen = j.clone();
                frozen.source.path = snapshot.source().to_string();
                let res = p.execute(dir, &frozen, c);
                drop(snapshot);
                res
            }
            Self::Local(p) => core::execute_plan(&p, c.worker_cap(j.ceiling()), c),
            Self::Cloud(p) => p.execute(dir, j, c),
            Self::Remote(p) => Vault::bridge(dir)?.execute(&p, c),
        }
    }
}
pub fn validate(dir: &Path, j: &Job) -> Res<()> {
    if j.source.path.trim().is_empty() || j.target.path.trim().is_empty() {
        return Err("请选择源和目标".into());
    }
    if j.target.file {
        return Err("目标必须是文件夹".into());
    }
    if j.copy_acl && (j.source.kind != Kind::Local || j.target.kind != Kind::Local) {
        return Err(
            "复制 Windows 权限需要两端都是本机或支持权限的共享目录，请关闭复制权限或更换连接"
                .into(),
        );
    }
    if j.fxp && (j.source.kind != Kind::Remote || j.target.kind != Kind::Remote) {
        return Err("FXP 直传需要两端都是普通 FTP 连接".into());
    }
    if j.vss && !j.supports_vss() {
        return Err("卷快照只支持本机源单向备份或百度双向任务的本地上传".into());
    }
    let data = paths::key(&paths::root(dir).map_err(err)?).map_err(err)?;
    for (i, e) in [&j.source, &j.target].into_iter().enumerate() {
        if e.path.contains(['\0', '\n', '\r']) {
            return Err("路径包含无效字符".into());
        }
        let parts = e.path.split(['\\', '/']).collect::<Vec<_>>();
        let has = |s: &str| parts.iter().any(|a| a.eq_ignore_ascii_case(s));
        if has(".FileFlowParts")
            || has(".FileFlowTrash")
                && (i != 0 || !matches!(j.mode, JobMode::Backup | JobMode::Full))
        {
            return Err("保留目录只能作为单向恢复的来源".into());
        }
        match e.kind {
            Kind::Local => {
                if matches!(Path::new(&e.path).components().next(), Some(std::path::Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Verbatim(_) | std::path::Prefix::DeviceNS(_)))
                {
                    return Err("请选择普通磁盘或共享文件夹".into());
                }
                if !Path::new(&e.path).is_absolute() {
                    return Err("请填写完整本地路径或网络共享路径".into());
                }
                let root = paths::root(Path::new(&e.path)).map_err(err)?;
                let key = paths::key(&root).map_err(err)?;
                if Path::new(&key).starts_with(&data) || Path::new(&data).starts_with(&key) {
                    return Err("路径包含 FileFlow 自己的数据目录，请选择独立文件夹".into());
                }
                if j.mode == JobMode::Mirror && i == 1 && root.parent().is_none() {
                    return Err("为保护资料，不能镜像到整个磁盘".into());
                }
            }
            Kind::Remote => {
                if Path::new(&e.path).is_absolute()
                    || e.path.contains("://")
                    || !e.path.contains(':')
                    || e.path.contains(['?', '@'])
                {
                    return Err("请通过「连接管理」添加连接，并填写 名称:目录".into());
                }
            }
            _ => {
                if !e.kind.native() {
                    return Err("未知的连接类型".into());
                }
                if !e.path.starts_with('/') || e.path.contains(['\\', '?']) {
                    return Err(format!("{}路径请以 / 开头，或使用浏览按钮", e.kind.label()));
                }
            }
        }
    }
    if (j.source.kind.native() || j.target.kind.native())
        && j.source.kind != Kind::Local
        && j.target.kind != Kind::Local
    {
        return Err("原生网盘连接目前支持与本机或 NAS 互传，跨云任务请先保存到本地".into());
    }
    Ok(())
}
pub(crate) fn can_retry(j: &Job) -> bool {
    (!j.vss || j.hot_upload())
        && !j.source.file
        && !j.target.file
        && j.mode != JobMode::Mirror
        && matches!(
            (j.source.kind, j.target.kind),
            (Kind::Local, Kind::Local | Kind::Baidu) | (Kind::Baidu, Kind::Local)
        )
}

pub(crate) fn preview_retry(dir: &Path, j: &Job, names: &[String], c: &Control) -> Res<Plan> {
    c.set_retries(j.retries);
    validate(dir, j)?;
    if !can_retry(j) || names.is_empty() {
        return Err("没有可单独重试的文件，请重新预览当前任务".into());
    }
    if j.armed() {
        crate::schedule::check_device(j)?;
    }
    if j.has(Kind::Baidu) {
        return cloud::preview_retry(dir, j, names, c).map(Plan::Cloud);
    }
    core::build_retry_plan(
        Path::new(&j.source.path),
        Path::new(&j.target.path),
        j.mode,
        &FilterRules::from_text(&j.include, &j.excludes()),
        j.verify,
        names,
        c,
    )
    .map(Plan::Local)
    .map_err(err)
}

pub fn preview(dir: &Path, j: &Job, c: &Control) -> Res<Plan> {
    c.set_retries(j.retries);
    validate(dir, j)?;
    if j.vss && !j.hot_upload() {
        c.current("正在建立 Windows 卷快照…");
        let snapshot = crate::snapshot::Snapshot::create(j, c)?;
        let mut frozen = j.clone();
        frozen.source.path = snapshot.source().to_owned();
        let plan = scan_plan(dir, &frozen, c)?;
        return Ok(Plan::Snapshot(snapshot, Box::new(plan)));
    }
    scan_plan(dir, j, c)
}

/// Direct execution may overlap safe native-cloud transfers with directory
/// enumeration. Explicit preview remains read-only and keeps the regular plan.
pub fn preview_for_direct_execution(
    dir: &Path,
    j: &Job,
    c: &Control,
    allow_streaming: bool,
) -> Res<Plan> {
    c.set_retries(j.retries);
    validate(dir, j)?;
    if allow_streaming
        && (!j.vss || j.hot_upload())
        && (j.source.kind.native() || j.target.kind.native())
    {
        crate::cloud::preview_and_stream_new_files(dir, j, c).map(Plan::Cloud)
    } else {
        preview(dir, j, c)
    }
}
fn scan_plan(dir: &Path, j: &Job, c: &Control) -> Res<Plan> {
    if j.source.kind.native() || j.target.kind.native() {
        cloud::preview(dir, j, c).map(Plan::Cloud)
    } else if j.has(Kind::Remote) {
        Vault::bridge(dir)?
            .preview(
                &bridge::Job {
                    file: j.source.file,
                    source: j.source.path.clone(),
                    target: j.target.path.clone(),
                    mode: j.mode,
                    workers: j.ceiling(),
                    verify: j.verify,
                    include: j.include.clone(),
                    exclude: j.excludes(),
                },
                c,
            )
            .map(Plan::Remote)
    } else {
        core::build_plan_cancelable(
            Path::new(&j.source.path),
            Path::new(&j.target.path),
            j.mode,
            &FilterRules::from_text(&j.include, &j.excludes()),
            j.verify,
            c,
        )
        .map(Plan::Local)
        .map_err(err)
    }
}
#[cfg(test)]
pub fn run(dir: &Path, j: &Job, plan: Option<Plan>, c: &Control) -> Res<String> {
    run_with_changes(dir, j, plan, c, None)
}
fn changed_preview(
    dir: &Path,
    j: &Job,
    c: &Control,
    paths: &[std::path::PathBuf],
) -> Res<Option<Plan>> {
    if j.trigger != Trigger::Watch
        || j.vss
        || j.source.file
        || j.source.kind != Kind::Local
        || j.target.kind != Kind::Local
        || !matches!(j.mode, JobMode::Backup | JobMode::Mirror)
    {
        return Ok(None);
    }
    validate(dir, j)?;
    core::build_changed_plan(
        Path::new(&j.source.path),
        Path::new(&j.target.path),
        j.mode,
        &FilterRules::from_text(&j.include, &j.excludes()),
        j.verify,
        c,
        paths,
    )
    .map(|p| p.map(Plan::Local))
    .map_err(err)
}
#[cfg(test)]
pub fn run_with_changes(
    dir: &Path,
    j: &Job,
    plan: Option<Plan>,
    c: &Control,
    changes: Option<&[std::path::PathBuf]>,
) -> Res<String> {
    execute_checked(
        dir,
        j,
        plan,
        c,
        changes,
        changes.unwrap_or_default(),
        RuntimeOptions::default().isolation_limit,
    )
}

pub fn run_queued(
    dir: &Path,
    j: &Job,
    plan: Option<Plan>,
    c: &Control,
    batch: Option<&crate::schedule::Batch>,
    limit: usize,
) -> Res<String> {
    execute_checked(
        dir,
        j,
        plan,
        c,
        batch.and_then(|b| b.paths()),
        batch.map_or(&[], |b| b.observed()),
        limit,
    )
}
mod stability;
fn execute_checked(
    dir: &Path,
    j: &Job,
    plan: Option<Plan>,
    c: &Control,
    changes: Option<&[std::path::PathBuf]>,
    observed: &[std::path::PathBuf],
    limit: usize,
) -> Res<String> {
    c.set_retries(j.retries);
    let start = Instant::now();
    let scheduled = plan.is_none();
    let mut partial = false;
    let mut protected = false;
    let mut skipped = String::new();
    let mut total = 0;
    let result = (|| -> Res<()> {
        let p = match plan {
            Some(p) => p,
            None => {
                if !j.armed() {
                    return Err("自动任务需首次手动预览并完成一次执行".into());
                }
                crate::schedule::check_device(j)?;
                if j.trigger == Trigger::Watch && j.source.kind == Kind::Local && !j.vss {
                    stability::wait(j, observed, c)?;
                }
                let quick = changes
                    .map(|list| changed_preview(dir, j, c, list))
                    .transpose()?
                    .flatten();
                partial = quick.is_some();
                let p = match quick {
                    Some(p) => p,
                    None => preview(dir, j, c)?,
                };
                let t = p.totals();
                total = t.count;
                if p.bulk_isolation(limit) {
                    protected = true;
                    return Err(format!("批量隔离保护已拦截本次自动任务。预计隔离 {} 项，未开始传输。请按 F5 核对目标，再手动确认执行。", t.isolated));
                }
                if t.conflicts > 0 || (!j.auto_replace && (t.isolated > 0 || t.replaced > 0)) {
                    return Err("自动执行已保护文件，请手动预览并确认替换、隔离或冲突".into());
                }
                p
            }
        };
        if scheduled {
            crate::schedule::check_device(j)?;
        }
        total = p.totals().count;
        if let Plan::Cloud(cloud) = &p {
            if cloud.streamed_count() > 0 && c.progress().0 == 0 {
                c.set(cloud.streamed_count() as u64, cloud.streamed_bytes);
            }
            if cloud.empty_skipped + cloud.locks_skipped + cloud.protected > 0 {
                skipped = format!("  ·  {}", cloud.summary());
            }
        }
        *c.expected.lock().unwrap() = (total, p.totals().bytes);
        c.clear_current();
        c.delay_locks(j.delay_locked);
        c.start_transfer(j);
        c.check().map_err(err)?;
        p.execute(dir, j, c)?;
        c.check().map_err(err)?;
        if c.progress().3 > 0 {
            return Err("有文件未完成".into());
        }
        Ok(())
    })();
    let status = if c.cancelled() {
        "已取消"
    } else if protected {
        "批量隔离保护"
    } else if result.is_err() {
        if scheduled {
            "自动未完成"
        } else {
            "失败"
        }
    } else if scheduled {
        "自动完成"
    } else {
        "成功"
    };
    let log = Record::new(j, c, total, start, status, result.is_ok()).log(dir);
    result?;
    Ok(format!(
        "{}完成  ·  {} 项  ·  {}  ·  {:.2} 秒{skipped}{}",
        if partial {
            "实时增量"
        } else if scheduled {
            "自动任务"
        } else {
            "执行"
        },
        total,
        core::format_bytes(c.progress().1),
        start.elapsed().as_secs_f32(),
        if log.is_err() {
            "  ·  日志写入失败"
        } else {
            ""
        }
    ))
}
#[derive(Default)]
pub struct Folder {
    pub base: End,
    pub items: Vec<(String, bool, u64)>,
}
pub fn browse(dir: &Path, e: End, c: &Control) -> Res<Folder> {
    let mut items = match e.kind {
        Kind::Remote => Vault::bridge(dir)?.list(&e.path, c)?,
        Kind::Local => {
            let mut rows = Vec::new();
            for entry in
                std::fs::read_dir(paths::root(Path::new(&e.path)).map_err(err)?).map_err(err)?
            {
                c.check().map_err(err)?;
                let entry = entry.map_err(err)?;
                let m = entry.metadata().map_err(err)?;
                if !paths::is_link(&m) {
                    rows.push((
                        entry.file_name().to_string_lossy().to_string(),
                        m.is_dir(),
                        m.len(),
                    ))
                }
            }
            rows
        }
        _ => {
            if !e.kind.native() {
                return Err("未知的连接类型".into());
            }
            Vault::with_drive(dir, e.kind, c, |client| client.list(&e.path, c))?
                .into_iter()
                .map(|r| {
                    (
                        r.path.rsplit('/').next().unwrap_or_default().to_string(),
                        r.is_dir,
                        r.size,
                    )
                })
                .collect::<Vec<_>>()
        }
    };
    items.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(Folder { base: e, items })
}
pub struct Work<T> {
    pub ctrl: Arc<Control>,
    pub handle: Option<thread::JoinHandle<Res<T>>>,
    pub start: Instant,
    pub label: String,
}
impl<T: Send + 'static> Work<T> {
    pub fn spawn(label: &str, work: impl FnOnce(&Control) -> Res<T> + Send + 'static) -> Self {
        let ctrl = Arc::new(Control::default());
        let c = ctrl.clone();
        let handle = thread::spawn(move || work(&c));
        Self {
            ctrl,
            handle: Some(handle),
            start: Instant::now(),
            label: label.into(),
        }
    }
    pub fn poll(&mut self) -> Option<Res<T>> {
        if !self.handle.as_ref()?.is_finished() {
            return None;
        }
        Some(
            self.handle
                .take()?
                .join()
                .unwrap_or_else(|_| Err("任务异常退出，请检查目标状态并重新预览".into())),
        )
    }
}
impl<T> Drop for Work<T> {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            self.ctrl.cancel();
            let _ = h.join();
        }
    }
}
