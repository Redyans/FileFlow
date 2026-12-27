//! 调度器只产生已批准的任务。文件预览、安全复查和传输均由执行层完成。
use crate::{
    core::{paths, JobMode},
    platform,
    queue::Queue,
    store::{End, Job, Kind, Res, Trigger},
};
use notify::{
    event::{CreateKind, ModifyKind},
    EventKind, RecommendedWatcher, RecursiveMode, Watcher,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Component, Path, PathBuf, Prefix},
    ptr::null_mut,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};

const QUIET: Duration = Duration::from_millis(700);
const MAX_WAIT: Duration = Duration::from_secs(5);
const CHECK_INTERVAL: Duration = Duration::from_secs(300);
const MAX_PATHS: usize = 256;
const MAX_PATH_BYTES: usize = 64 * 1024;
const RETRY: Duration = Duration::from_secs(15);
const NOT_BOUND: &str = "磁盘任务尚未绑定卷。请接入原磁盘并手动预览、执行一次";
const OTHER_VOLUME: &str = "该盘符上的卷与已绑定磁盘不一致，已阻止自动执行";

fn drive(end: &End) -> Res<u8> {
    let path = Path::new(&end.path);
    if end.kind == Kind::Local && path.is_absolute() {
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            if let Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) = prefix.kind() {
                if letter.is_ascii_alphabetic() {
                    return Ok(letter.to_ascii_uppercase());
                }
            }
        }
    }
    Err("请选择带盘符的本地路径，网络共享和云端路径不支持此触发方式".into())
}

fn bound_side(job: &Job) -> &End {
    if job.device_target {
        &job.target
    } else {
        &job.source
    }
}

fn volume_root(letter: u8) -> Res<[u16; 4]> {
    let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: root 为以 NUL 结尾的盘符根目录。允许移动盘和报告为固定盘的外置硬盘。
    if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3) {
        return Err("磁盘尚未就绪或不是本地磁盘，请确认盘符".into());
    }
    Ok(root)
}

fn serial(letter: u8) -> Res<u32> {
    let root = volume_root(letter)?;
    let mut id = 0;
    // SAFETY: 只请求卷序列号，其余可选输出均为空指针。
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            null_mut(),
            0,
            &mut id,
            null_mut(),
            null_mut(),
            null_mut(),
            0,
        )
    };
    if ok == 0 || id == 0 {
        return Err("无法读取有效的卷序列号，请检查磁盘是否就绪".into());
    }
    Ok(id)
}

fn watch_path(job: &Job) -> Res<PathBuf> {
    if job.mode == JobMode::TwoWay {
        return Err("实时监控只支持单向任务。双向同步请使用定时触发".into());
    }
    volume_root(drive(&job.source)?)?;
    let path = paths::root(Path::new(&job.source.path))
        .map_err(|_| "无法访问实时监控源路径，请检查权限及目录联接")?;
    let meta = paths::metadata(&path)
        .map_err(|_| "实时监控源路径不可读")?
        .ok_or("实时监控源已离线，请检查路径")?;
    if !meta.is_file() && !meta.is_dir() {
        return Err("实时监控需要普通文件或目录".into());
    }
    Ok(path)
}

/// 在完成首次手动任务的工作线程调用，最后再计算 approved 签名。
pub fn bind(job: &mut Job) -> Res<()> {
    job.device_serial = None;
    match job.trigger {
        Trigger::Usb => job.device_serial = Some(serial(drive(bound_side(job))?)?),
        Trigger::Watch => {
            watch_path(job)?;
        }
        _ => (),
    }
    Ok(())
}

/// 触发后到真正执行之间可能换盘。执行线程需再次核对，不依赖排队时的状态。
pub fn check_device(job: &Job) -> Res<()> {
    if job.trigger == Trigger::Usb {
        let expected = job.device_serial.filter(|n| *n != 0).ok_or(NOT_BOUND)?;
        if serial(drive(bound_side(job))?)? != expected {
            return Err(OTHER_VOLUME.into());
        }
    }
    Ok(())
}

pub(crate) type Wake = Arc<dyn Fn(Duration) + Send + Sync>;
#[derive(Default)]
struct Pending {
    ready: Option<Instant>,
    deadline: Option<Instant>,
    paths: HashSet<PathBuf>,
    bytes: usize,
    full: bool,
    baseline: Option<Instant>,
    generation: u64,
}
#[derive(Default)]
struct Signal {
    pending: Mutex<Pending>,
    wake: Option<Wake>,
    fault: AtomicBool,
    blocked: AtomicBool,
}
/// 路径只对本次自动执行有效，绝不写入任务配置或替代首次手动批准。
pub(crate) struct Batch {
    signal: Arc<Signal>,
    generation: u64,
    baseline: Option<Instant>,
    observed: Vec<PathBuf>,
}
impl Batch {
    pub fn paths(&self) -> Option<&[PathBuf]> {
        self.baseline.map(|_| self.observed.as_slice())
    }
    pub fn observed(&self) -> &[PathBuf] {
        &self.observed
    }
    pub fn complete(self) {
        let mut p = self.signal.pending.lock().unwrap();
        if p.generation == self.generation {
            p.baseline = Some(self.baseline.unwrap_or_else(Instant::now));
        }
    }
}
impl Signal {
    fn mark(&self, now: Instant) {
        self.add(now, None)
    }
    fn add(&self, now: Instant, path: Option<&Path>) {
        let mut p = self.pending.lock().unwrap();
        let first = p.ready.is_none();
        let deadline = *p.deadline.get_or_insert(now + MAX_WAIT);
        p.ready = p.ready.max(Some((now + QUIET).min(deadline)));
        if let Some(path) = path {
            if !p.paths.contains(path) && p.bytes <= MAX_PATH_BYTES {
                p.bytes += path.as_os_str().len();
                if p.paths.len() >= MAX_PATHS || p.bytes > MAX_PATH_BYTES {
                    p.full = true;
                } else {
                    p.paths.insert(path.to_owned());
                }
            }
        } else {
            p.full = true;
        }
        drop(p);
        if first {
            if let Some(wake) = &self.wake {
                wake(QUIET);
            }
        }
    }
    fn notify(&self, root: &Path, event: notify::Event) {
        let now = Instant::now();
        if event.need_rescan() {
            return self.mark(now);
        }
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        if event.paths.is_empty() {
            return self.mark(now);
        }
        let regular = matches!(
            event.kind,
            EventKind::Create(CreateKind::Any | CreateKind::File)
                | EventKind::Modify(
                    ModifyKind::Any | ModifyKind::Data(_) | ModifyKind::Metadata(_)
                )
        );
        for path in event.paths {
            let Ok(relative) = path.strip_prefix(root) else {
                return self.mark(now);
            };
            if relative.components().any(|c| {
                c.as_os_str().eq_ignore_ascii_case(".FileFlowTrash")
                    || c.as_os_str().eq_ignore_ascii_case(".FileFlowParts")
            }) {
                continue;
            }
            if relative.as_os_str().is_empty()
                || !relative
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
            {
                return self.mark(now);
            }
            if !regular {
                self.mark(now);
            }
            if regular || matches!(event.kind, EventKind::Modify(ModifyKind::Name(_))) {
                self.add(now, Some(relative));
            }
        }
    }
    fn reset(&self) {
        let mut p = self.pending.lock().unwrap();
        *p = Pending {
            generation: p.generation.wrapping_add(1),
            ..Pending::default()
        };
    }
    fn ready(&self) -> Option<Instant> {
        if self.blocked.load(Ordering::Acquire) || self.fault.load(Ordering::Acquire) {
            return None;
        }
        self.pending.lock().unwrap().ready
    }
    fn take_batch(self: &Arc<Self>, now: Instant) -> Option<Batch> {
        let mut p = self.pending.lock().unwrap();
        if self.blocked.load(Ordering::Acquire)
            || self.fault.load(Ordering::Acquire)
            || p.ready.is_none_or(|t| t > now)
        {
            return None;
        }
        // 出队即失效，只有同一轮成功完成才恢复基线；失败、取消及重连后均需全量复查。
        let generation = p.generation.wrapping_add(1);
        let old = std::mem::replace(
            &mut *p,
            Pending {
                generation,
                ..Pending::default()
            },
        );
        let baseline = old.baseline.filter(|t| {
            !old.full && !old.paths.is_empty() && now.saturating_duration_since(*t) < CHECK_INTERVAL
        });
        Some(Batch {
            signal: self.clone(),
            generation,
            baseline,
            observed: old.paths.into_iter().collect(),
        })
    }
    #[cfg(test)]
    fn take(self: &Arc<Self>, now: Instant) -> bool {
        self.take_batch(now).is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Date {
    year: u16,
    month: u16,
    day: u16,
    weekday: u16,
}
impl Date {
    fn days(self) -> u16 {
        match self.month {
            2 if self.year % 400 == 0 || (self.year % 4 == 0 && self.year % 100 != 0) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        }
    }
    fn next(mut self) -> Self {
        self.weekday = self.weekday % 7 + 1;
        if self.day < self.days() {
            self.day += 1;
        } else {
            self.day = 1;
            if self.month < 12 {
                self.month += 1;
            } else {
                self.month = 1;
                self.year += 1;
            }
        }
        self
    }
    fn matches(self, job: &Job) -> bool {
        match job.trigger {
            Trigger::Weekly => self.weekday == job.weekday.clamp(1, 7),
            Trigger::Monthly => self.day == job.month_day.clamp(1, self.days()),
            _ => true,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct LocalTime {
    date: Date,
    minute: u16,
}
fn clock() -> LocalTime {
    let t = platform::now();
    LocalTime {
        date: Date {
            year: t.wYear,
            month: t.wMonth,
            day: t.wDay,
            weekday: if t.wDayOfWeek == 0 { 7 } else { t.wDayOfWeek },
        },
        minute: t.wHour * 60 + t.wMinute,
    }
}
fn minute(job: &Job) -> u16 {
    job.hour.min(23) * 60 + job.minute.min(59)
}
// 用本地日历逐日推进，避免夏令时切换使执行时间漂移一小时。每月最多推进 31 次。
fn next_calendar(job: &Job, after: LocalTime, include_now: bool) -> LocalTime {
    let minute = minute(job);
    let mut date = after.date;
    if after.minute > minute || (!include_now && after.minute == minute) {
        date = date.next();
    }
    while !date.matches(job) {
        date = date.next();
    }
    LocalTime { date, minute }
}
fn interval(job: &Job) -> Duration {
    Duration::from_secs(job.minutes.clamp(1, 43200) as u64 * 60)
}

enum Due {
    Startup(bool),
    After(Instant),
    Calendar(LocalTime),
    Event(Arc<Signal>),
}
struct Active {
    job: Job,
    due: Due,
}
impl Active {
    fn new(job: Job, first: bool, now: Instant, at: LocalTime) -> Self {
        let due = match job.trigger {
            Trigger::Startup => Due::Startup(first),
            Trigger::Minutes => Due::After(now + interval(&job)),
            // 应用启动时不补跑早已错过的当日任务。睡眠唤醒后只补一次。
            Trigger::Daily | Trigger::Weekly | Trigger::Monthly => {
                Due::Calendar(next_calendar(&job, at, first))
            }
            Trigger::Usb | Trigger::Watch => Due::Event(Arc::default()),
            Trigger::Manual => Due::Startup(false),
        };
        Self { job, due }
    }
    fn take_timer(&mut self, now: Instant, at: LocalTime) -> bool {
        match &mut self.due {
            Due::Startup(pending) => std::mem::take(pending),
            Due::After(t) if now >= *t => {
                *t = now + interval(&self.job);
                true
            }
            Due::Calendar(next) if at >= *next => {
                *next = next_calendar(&self.job, at, false);
                true
            }
            _ => false,
        }
    }
    #[cfg(test)]
    fn take(&mut self, now: Instant, at: LocalTime) -> bool {
        self.take_timer(now, at)
    }
}

type Warnings = Arc<Mutex<VecDeque<String>>>;
fn warn(warnings: &Warnings, job: &Job, reason: &str) {
    let mut q = warnings.lock().unwrap();
    let text = format!("{} · {reason}", job.name);
    if !q.contains(&text) && q.len() < 32 {
        q.push_back(text);
    }
}

pub struct Schedule {
    active: Vec<Active>,
    wake: Option<Wake>,
    cursor: usize,
    worker: Option<Worker>,
    warnings: Warnings,
}
impl Schedule {
    pub fn new(jobs: Vec<Job>) -> Self {
        Self::with_wake(jobs, None)
    }
    pub fn with_wake(jobs: Vec<Job>, wake: Option<Wake>) -> Self {
        let mut scheduler = Self {
            active: vec![],
            wake,
            cursor: 0,
            worker: None,
            warnings: Default::default(),
        };
        scheduler.apply(jobs, true, Instant::now(), clock());
        scheduler
    }
    pub fn update(&mut self, jobs: Vec<Job>) {
        self.apply(jobs, false, Instant::now(), clock())
    }
    fn apply(&mut self, jobs: Vec<Job>, first: bool, now: Instant, at: LocalTime) {
        let mut old = self
            .active
            .drain(..)
            .map(|a| (a.job.approved.clone(), a))
            .collect::<HashMap<_, _>>();
        let mut seen = HashSet::new();
        for job in jobs {
            if !job.armed() || !seen.insert(job.approved.clone()) {
                continue;
            }
            let a = if let Some(mut active) = old.remove(&job.approved) {
                // 盘符不影响执行授权，但提交时必须携带最新 Job，否则队列会判断为过期。
                active.job = job;
                active
            } else {
                let mut active = Active::new(job, first, now, at);
                if let Due::Event(signal) = &mut active.due {
                    Arc::get_mut(signal).unwrap().wake = self.wake.clone();
                }
                active
            };
            self.active.push(a);
        }
        self.cursor = 0;
        let watches = self
            .active
            .iter()
            .filter_map(|a| {
                if let Due::Event(signal) = &a.due {
                    Some((a.job.clone(), signal.clone()))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        if self.worker.is_none() && !watches.is_empty() {
            self.worker = Worker::start(self.warnings.clone());
        }
        if let Some(worker) = &self.worker {
            if worker.tx.send(watches).is_err() {
                self.warnings
                    .lock()
                    .unwrap()
                    .push_back("磁盘和实时监控线程已退出，请重启 FileFlow".into());
            }
        }
    }
    pub fn next_wake(&self, minimized: bool) -> Option<Duration> {
        let now = Instant::now();
        self.active
            .iter()
            .filter_map(|a| match &a.due {
                Due::Startup(_) => None,
                Due::Calendar(_) => Some(Duration::from_secs(15)),
                Due::After(t) => {
                    let remaining = t.saturating_duration_since(now);
                    Some(if !minimized && remaining < Duration::from_secs(60) {
                        remaining.min(Duration::from_secs(1))
                    } else {
                        remaining.min(Duration::from_secs(30))
                    })
                }
                Due::Event(s) => Some(
                    s.ready()
                        .map_or(RETRY, |t| t.saturating_duration_since(now)),
                ),
            })
            .map(|d| {
                if d.is_zero() {
                    Duration::from_secs(1)
                } else {
                    d
                }
            })
            .min()
    }
    pub fn pop_batch_for(&mut self, queue: &Queue) -> Option<(Job, Option<Batch>)> {
        // 正在运行的任务可能已经扫过本次修改，手动排队项也可能使用旧预览。
        // 等它们结束再取出合并后的通知，同时让其他任务正常轮转。
        if queue.held() || queue.entries.len() >= 128 {
            return None;
        }
        self.pop_ready(Instant::now(), clock(), |job| {
            !queue.entries.iter().any(|e| e.job.approved == job.approved)
        })
    }
    #[cfg(test)]
    pub fn pop_for(&mut self, queue: &Queue) -> Option<Job> {
        self.pop_batch_for(queue).map(|(j, _)| j)
    }
    #[cfg(test)]
    pub fn pop(&mut self) -> Option<Job> {
        self.pop_at(Instant::now(), clock())
    }
    pub fn next_text(&self, job: &Job) -> String {
        if job.trigger == Trigger::Manual {
            return "手动".into();
        }
        let Some(active) = self.active.iter().find(|a| &a.job == job) else {
            return "待启用".into();
        };
        let now = Instant::now();
        match &active.due {
            Due::Startup(true) => "即将执行".into(),
            Due::Startup(false) => "等待启动".into(),
            Due::After(t) if *t <= now => "即将执行".into(),
            Due::After(t) => {
                let seconds = t.saturating_duration_since(now).as_secs().max(1);
                if seconds < 60 {
                    format!("{seconds} 秒后")
                } else {
                    format!("{} 分钟后", seconds.div_ceil(60))
                }
            }
            Due::Calendar(next) if *next <= clock() => "即将执行".into(),
            Due::Calendar(t) => format!(
                "{:02}-{:02} {:02}:{:02}",
                t.date.month,
                t.date.day,
                t.minute / 60,
                t.minute % 60
            ),
            Due::Event(signal)
                if signal.blocked.load(Ordering::Acquire)
                    || signal.fault.load(Ordering::Acquire) =>
            {
                "监控异常".into()
            }
            Due::Event(signal) if signal.ready().is_some() => "即将执行".into(),
            Due::Event(_) if job.trigger == Trigger::Usb => "等待接入".into(),
            Due::Event(_) => "实时监控".into(),
        }
    }
    #[cfg(test)]
    fn pop_at(&mut self, now: Instant, at: LocalTime) -> Option<Job> {
        self.pop_ready(now, at, |_| true).map(|(j, _)| j)
    }
    fn pop_ready(
        &mut self,
        now: Instant,
        at: LocalTime,
        available: impl Fn(&Job) -> bool,
    ) -> Option<(Job, Option<Batch>)> {
        // 轮转选择到期项，避免同一监控路径持续变更时饿死其他任务。
        for _ in 0..self.active.len() {
            let i = self.cursor;
            self.cursor = (i + 1) % self.active.len();
            let active = &mut self.active[i];
            if !available(&active.job) {
                continue;
            }
            if let Due::Event(signal) = &active.due {
                if let Some(batch) = signal.take_batch(now) {
                    return Some((active.job.clone(), Some(batch)));
                }
            } else if active.take_timer(now, at) {
                return Some((active.job.clone(), None));
            }
        }
        None
    }
    pub fn warning(&mut self) -> Option<String> {
        self.warnings.lock().unwrap().pop_front()
    }
}

type Monitors = Vec<(Job, Arc<Signal>)>;
struct Worker {
    tx: mpsc::Sender<Monitors>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Worker {
    fn start(warnings: Warnings) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::<AtomicBool>::default();
        let quit = stop.clone();
        let report = warnings.clone();
        let handle = thread::Builder::new()
            .name("FileFlow-monitor".into())
            .spawn(move || monitor(rx, quit, report));
        match handle {
            Ok(thread) => Some(Self {
                tx,
                stop,
                thread: Some(thread),
            }),
            Err(_) => {
                warnings
                    .lock()
                    .unwrap()
                    .push_back("无法创建实时监控线程，请重启 FileFlow".into());
                None
            }
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.tx.send(vec![]);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn norm(end: &End) -> PathBuf {
    let s = end.path.replace('/', "\\");
    PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s).to_uppercase())
}

// 监控任务的本地写入区若触及另一任务的读取区，检查是否存在 A→B→A 循环。
fn cyclic(jobs: &Monitors) -> HashSet<usize> {
    let mut edges = vec![vec![]; jobs.len()];
    let roots = jobs
        .iter()
        .map(|(j, _)| norm(&j.source))
        .collect::<Vec<_>>();
    for (i, (a, _)) in jobs.iter().enumerate() {
        if a.trigger != Trigger::Watch || a.target.kind != Kind::Local {
            continue;
        }
        let dst = norm(&a.target);
        for (k, (b, _)) in jobs.iter().enumerate() {
            if b.trigger == Trigger::Watch
                && b.source.kind == Kind::Local
                && (dst.starts_with(&roots[k]) || roots[k].starts_with(&dst))
            {
                edges[i].push(k);
            }
        }
    }
    let mut blocked = HashSet::new();
    for start in 0..jobs.len() {
        let mut stack = edges[start].clone();
        let mut seen = HashSet::new();
        while let Some(node) = stack.pop() {
            if node == start {
                blocked.insert(start);
                break;
            }
            if seen.insert(node) {
                stack.extend_from_slice(&edges[node]);
            }
        }
    }
    blocked
}

fn watch(job: &Job, signal: Arc<Signal>) -> Res<RecommendedWatcher> {
    let path = watch_path(job)?;
    let filter = path.clone();
    let mut watcher =
        notify::recommended_watcher(move |result: notify::Result<notify::Event>| match result {
            Ok(event) => signal.notify(&filter, event),
            Err(_) => signal.fault.store(true, Ordering::Release),
        })
        .map_err(|_| "无法创建文件监控，请确认 Windows 资源充足")?;
    watcher
        .watch(&path, RecursiveMode::Recursive)
        .map_err(|_| "无法监控源路径，请检查文件是否存在及访问权限")?;
    Ok(watcher)
}

fn rescan_on_attach(job: &Job) -> bool {
    job.trigger == Trigger::Watch
        && job.source.kind == Kind::Local
        && !job.source.file
        && matches!(job.mode, JobMode::Backup | JobMode::Mirror)
        && job
            .virtual_drive
            .as_ref()
            .is_some_and(|m| m.enabled && m.source)
}

enum State {
    Usb {
        letter: u8,
        expected: u32,
        seen: Option<Option<u32>>,
    },
    Files {
        handle: Option<RecommendedWatcher>,
        retry: Instant,
    },
}
struct Registration {
    job: Job,
    signal: Arc<Signal>,
    state: State,
}

fn observe(
    seen: &mut Option<Option<u32>>,
    expected: u32,
    current: Option<u32>,
    signal: &Signal,
    now: Instant,
) -> bool {
    if *seen == Some(current) {
        return false;
    }
    let startup = seen.is_none();
    *seen = Some(current);
    signal.reset();
    if current == Some(expected) && !startup {
        signal.mark(now);
    }
    current.is_some_and(|id| id != expected)
}

impl Registration {
    fn new(job: Job, signal: Arc<Signal>) -> Res<Self> {
        let state = if job.trigger == Trigger::Usb {
            let expected = job.device_serial.filter(|x| *x != 0).ok_or(NOT_BOUND)?;
            State::Usb {
                letter: drive(bound_side(&job))?,
                expected,
                seen: None,
            }
        } else {
            State::Files {
                handle: None,
                retry: Instant::now(),
            }
        };
        Ok(Self { job, signal, state })
    }
    fn tick(&mut self, drives: u32, now: Instant, warnings: &Warnings) {
        match &mut self.state {
            State::Usb {
                letter,
                expected,
                seen,
            } => {
                if drives == 0 {
                    return;
                }
                let current = if drives & (1u32 << (*letter - b'A')) == 0 {
                    None
                } else if matches!(seen, Some(Some(_))) {
                    // 未发生拔插时无需每秒唤醒外置磁盘，执行前还会核对实际卷序列号。
                    return;
                } else {
                    let Ok(number) = serial(*letter) else {
                        return;
                    };
                    Some(number)
                };
                if observe(seen, *expected, current, &self.signal, now) {
                    warn(warnings, &self.job, OTHER_VOLUME);
                }
                self.signal
                    .blocked
                    .store(current.is_some_and(|id| id != *expected), Ordering::Release);
            }
            State::Files { handle, retry } => {
                if self.signal.fault.swap(false, Ordering::AcqRel)
                    || (handle.is_some() && now >= *retry && watch_path(&self.job).is_err())
                {
                    *handle = None;
                    self.signal.blocked.store(true, Ordering::Release);
                    self.signal.reset();
                    warn(warnings, &self.job, "实时监控中断，正在重新连接");
                    *retry = now;
                }
                if now < *retry {
                    return;
                }
                *retry = now + RETRY;
                if handle.is_none() {
                    match watch(&self.job, self.signal.clone()) {
                        Ok(w) => {
                            *handle = Some(w);
                            // 挂好监听后再补扫，覆盖启动和监控中断期间的修改。
                            // 只发普通调度通知，审批、替换和镜像保护仍由原执行流程复查。
                            if rescan_on_attach(&self.job) {
                                self.signal.mark(Instant::now());
                            }
                            self.signal.blocked.store(false, Ordering::Release);
                        }
                        Err(e) => {
                            if !self.signal.blocked.swap(true, Ordering::AcqRel) {
                                warn(warnings, &self.job, &e);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn monitor(rx: mpsc::Receiver<Monitors>, stop: Arc<AtomicBool>, warnings: Warnings) {
    let mut active: HashMap<String, Registration> = HashMap::new();
    loop {
        let has_usb = active
            .values()
            .any(|r| matches!(r.state, State::Usb { .. }));
        let msg = if active.is_empty() {
            rx.recv().ok()
        } else {
            match rx.recv_timeout(if has_usb {
                Duration::from_secs(1)
            } else {
                RETRY
            }) {
                Ok(v) => Some(v),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => None,
            }
        };
        if stop.load(Ordering::Acquire) || (active.is_empty() && msg.is_none()) {
            break;
        }
        if let Some(mut jobs) = msg {
            for latest in rx.try_iter() {
                jobs = latest;
            }
            let blocked = cyclic(&jobs);
            let mut previous = std::mem::take(&mut active);
            for (i, (job, signal)) in jobs.into_iter().enumerate() {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                if blocked.contains(&i) {
                    signal.blocked.store(true, Ordering::Release);
                    signal.reset();
                    warn(
                        &warnings,
                        &job,
                        "实时任务的来源与写入路径形成循环，已暂停监控",
                    );
                    continue;
                }
                let key = job.approved.clone();
                if let Some(mut r) = previous
                    .remove(&key)
                    .filter(|r| Arc::ptr_eq(&r.signal, &signal))
                {
                    r.job = job;
                    active.insert(key, r);
                } else {
                    if signal.blocked.swap(false, Ordering::AcqRel) {
                        signal.reset();
                    }
                    match Registration::new(job.clone(), signal.clone()) {
                        Ok(r) => {
                            active.insert(key, r);
                        }
                        Err(e) => {
                            signal.blocked.store(true, Ordering::Release);
                            warn(&warnings, &job, &e);
                        }
                    }
                }
            }
        }
        let drives = if active
            .values()
            .any(|r| matches!(r.state, State::Usb { .. }))
        {
            platform::drives()
        } else {
            0
        };
        for r in active.values_mut() {
            if stop.load(Ordering::Acquire) {
                return;
            }
            r.tick(drives, Instant::now(), &warnings);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn approved(name: &str, trigger: Trigger) -> Job {
        let mut job = Job {
            name: name.into(),
            trigger,
            minutes: 1,
            hour: 12,
            minute: 0,
            ..Default::default()
        };
        job.approved = job.signature();
        job
    }
    fn at(day: u16, minute: u16) -> LocalTime {
        LocalTime {
            date: Date {
                year: 2024,
                month: 1,
                day,
                weekday: (day - 1) % 7 + 1,
            },
            minute,
        }
    }

    #[test]
    fn weekly_uses_monday_one_sunday_seven_and_handles_new_year() {
        let mut job = approved("每周", Trigger::Weekly);
        job.weekday = 7;
        assert_eq!(next_calendar(&job, at(1, 0), true), at(7, 720));
        assert_eq!(next_calendar(&job, at(7, 720), true), at(7, 720));
        assert_eq!(next_calendar(&job, at(7, 720), false), at(14, 720));
        job.weekday = 1;
        let end = LocalTime {
            date: Date {
                year: 2023,
                month: 12,
                day: 31,
                weekday: 7,
            },
            minute: 1439,
        };
        assert_eq!(next_calendar(&job, end, true), at(1, 720));
        let t = Instant::now();
        let mut schedule = Active::new(job, true, t, end);
        assert!(schedule.take(t, at(3, 0)));
        assert!(!schedule.take(t, at(3, 721)));
        assert!(!schedule.take(t, at(1, 720)));
        assert!(schedule.take(t, at(8, 720)));
    }

    #[test]
    fn monthly_caps_at_last_valid_day_then_restores_requested_day() {
        let mut job = approved("每月", Trigger::Monthly);
        job.month_day = 31;
        let month = |year, month, day, weekday| LocalTime {
            date: Date {
                year,
                month,
                day,
                weekday,
            },
            minute: 720,
        };
        let leap = month(2024, 2, 29, 4);
        assert_eq!(next_calendar(&job, at(31, 720), false), leap);
        assert_eq!(next_calendar(&job, leap, false), month(2024, 3, 31, 7));
        assert_eq!(
            next_calendar(&job, month(2024, 3, 31, 7), false),
            month(2024, 4, 30, 2)
        );
        assert_eq!(
            next_calendar(&job, month(2025, 1, 31, 5), false),
            month(2025, 2, 28, 5)
        );
        assert_eq!(
            next_calendar(&job, month(2100, 1, 31, 7), false).date.day,
            28
        );
        assert_eq!(
            next_calendar(&job, month(2000, 1, 31, 1), false).date.day,
            29
        );
        let mut schedule = Active::new(job, true, Instant::now(), at(31, 721));
        assert!(schedule.take(Instant::now(), leap));
        assert!(!schedule.take(Instant::now(), leap));
        assert!(!schedule.take(Instant::now(), month(2024, 3, 30, 6)));
        assert!(schedule.take(Instant::now(), month(2024, 3, 31, 7)));
    }

    #[test]
    fn next_text_reflects_current_signature_and_next_date() {
        let start = approved("开机", Trigger::Startup);
        let mut month = approved("每月", Trigger::Monthly);
        month.month_day = 31;
        month.approved = month.signature();
        let mut jobs = Schedule::new(vec![]);
        let far = LocalTime {
            date: Date {
                year: 2100,
                month: 2,
                day: 13,
                weekday: 6,
            },
            minute: 100,
        };
        jobs.apply(
            vec![start.clone(), month.clone()],
            true,
            Instant::now(),
            far,
        );
        assert_eq!(jobs.next_text(&Job::default()), "手动");
        assert_eq!(jobs.next_text(&start), "即将执行");
        assert_eq!(jobs.next_text(&month), "02-28 12:00");
        assert_eq!(jobs.pop_at(Instant::now(), far), Some(start.clone()));
        assert_eq!(jobs.next_text(&start), "等待启动");
        month.month_day = 1;
        assert_eq!(jobs.next_text(&month), "待启用");
    }

    #[test]
    fn startup_once_keeps_other_pending_jobs_and_ignores_changed_settings() {
        let a = approved("1", Trigger::Startup);
        let b = approved("2", Trigger::Startup);
        let mut changed = approved("changed", Trigger::Startup);
        changed.target.path = "another".into();
        let mut scheduler = Schedule::new(vec![
            a.clone(),
            a.clone(),
            changed,
            b.clone(),
            Job::default(),
        ]);
        assert_eq!(scheduler.active.len(), 2);
        assert_eq!(scheduler.pop(), Some(a.clone()));
        scheduler.update(vec![a, b.clone(), approved("new", Trigger::Startup)]);
        assert_eq!(scheduler.pop(), Some(b));
        assert!(scheduler.pop().is_none());
        scheduler.update(vec![]);
        assert!(scheduler.pop().is_none());
        assert!(scheduler.worker.is_none());
    }

    fn alias() -> crate::virtual_drive::Mapping {
        crate::virtual_drive::Mapping {
            enabled: true,
            source: true,
            ..Default::default()
        }
    }

    #[test]
    fn changing_alias_keeps_deadline_and_returns_current_job() {
        let mut job = approved("改盘符", Trigger::Minutes);
        let mut s = Schedule::new(vec![]);
        let t = Instant::now();
        let today = at(10, 719);
        s.apply(vec![job.clone()], true, t, today);
        job.virtual_drive = Some(alias());
        assert!(job.armed());
        s.apply(vec![job.clone()], false, t + Duration::from_secs(59), today);
        assert_eq!(
            s.pop_at(t + Duration::from_secs(60), today),
            Some(job.clone())
        );
        job.target.path = "changed".into();
        s.update(vec![job]);
        assert!(s.active.is_empty());
    }

    #[test]
    fn pending_edits_survive_queue_backpressure_and_allow_other_jobs() {
        let mut job = approved("监控", Trigger::Watch);
        let other = approved("其他", Trigger::Startup);
        let mut queue = Queue::default();
        queue.push(job.clone(), None).unwrap();
        job.virtual_drive = Some(alias());
        let signal = Arc::new(Signal::default());
        signal.mark(Instant::now() - QUIET);
        let mut s = Schedule::new(vec![other.clone()]);
        s.active.insert(
            0,
            Active {
                job: job.clone(),
                due: Due::Event(signal.clone()),
            },
        );
        queue.pause_all(true);
        assert!(s.pop_for(&queue).is_none());
        queue.pause_all(false);
        assert_eq!(s.pop_for(&queue), Some(other));
        assert!(s.pop_for(&queue).is_none());
        signal.mark(Instant::now() - QUIET);
        queue.stop(0);
        for index in 0..128 {
            queue
                .push(approved(&index.to_string(), Trigger::Startup), None)
                .unwrap();
        }
        assert!(s.pop_for(&queue).is_none());
        queue.stop(0);
        assert_eq!(s.pop_for(&queue), Some(job));
        assert!(s.pop_for(&queue).is_none());
    }

    #[test]
    fn timers_survive_edits_coalesce_sleep_and_skip_repeated_hour() {
        let interval = approved("间隔", Trigger::Minutes);
        let daily = approved("每天", Trigger::Daily);
        let mut s = Schedule::new(vec![]);
        let t = Instant::now();
        let before = at(10, 719);
        let noon = at(10, 720);
        s.apply(vec![interval.clone(), daily.clone()], true, t, before);
        s.apply(
            vec![daily.clone(), interval.clone()],
            false,
            t + Duration::from_secs(59),
            before,
        );
        assert!(s.pop_at(t + Duration::from_secs(59), before).is_none());
        let next = t + Duration::from_secs(60);
        assert_eq!(s.pop_at(next, noon), Some(daily.clone()));
        assert_eq!(s.pop_at(next, noon), Some(interval.clone()));
        assert!(s.pop_at(next, before).is_none());
        assert!(s.pop_at(next, noon).is_none());
        let woke = t + Duration::from_secs(48 * 3600);
        let later = at(12, 760);
        assert_eq!(s.pop_at(woke, later), Some(daily.clone()));
        assert_eq!(s.pop_at(woke, later), Some(interval));
        assert!(s.pop_at(woke, later).is_none());
        let mut restarted = Active::new(daily, true, woke, later);
        assert!(!restarted.take(woke, later));
        assert!(restarted.take(woke, at(13, 720)));
    }

    #[test]
    fn drive_edges_debounce_cancel_on_removal_and_ignore_wrong_volume() {
        let trigger = Arc::new(Signal::default());
        let mut seen = None;
        let t = Instant::now();
        assert!(!observe(&mut seen, 42, Some(42), &trigger, t));
        assert!(!trigger.take(t + QUIET));
        observe(&mut seen, 42, None, &trigger, t);
        assert!(observe(&mut seen, 42, Some(77), &trigger, t));
        assert!(!trigger.take(t + QUIET));
        observe(&mut seen, 42, None, &trigger, t);
        observe(&mut seen, 42, Some(42), &trigger, t);
        observe(&mut seen, 42, None, &trigger, t);
        assert!(!trigger.take(t + QUIET));
        observe(&mut seen, 42, Some(42), &trigger, t);
        assert!(!trigger.take(t));
        assert!(trigger.take(t + QUIET));
        assert!(!trigger.take(t + QUIET));
    }

    #[test]
    fn bind_real_temporary_volume_and_reject_mismatch_or_unc() {
        let path = std::env::temp_dir();
        let mut j = Job {
            trigger: Trigger::Usb,
            device_target: true,
            target: End::local(path.display().to_string()),
            ..Default::default()
        };
        assert!(check_device(&j).is_err());
        bind(&mut j).unwrap();
        check_device(&j).unwrap();
        j.device_serial = Some(j.device_serial.unwrap().wrapping_add(1));
        assert!(check_device(&j).is_err());
        j.device_target = false;
        j.source = End::local(r"\\server\share\folder".into());
        assert!(bind(&mut j).is_err());
        j.source = End::local(path.display().to_string());
        bind(&mut j).unwrap();
        check_device(&j).unwrap();
        j.trigger = Trigger::Watch;
        j.mode = JobMode::TwoWay;
        assert!(bind(&mut j).is_err());
    }

    #[test]
    fn monitor_cycles_ignored_and_event_bursts_coalesced() {
        let pair = |from: &str, to: &str| {
            let j = Job {
                trigger: Trigger::Watch,
                source: End::local(from.into()),
                target: End::local(to.into()),
                ..Default::default()
            };
            (j, Arc::new(Signal::default()))
        };
        let jobs = vec![
            pair("C:/A", "C:/B/sub"),
            pair("c:/b", "C:/C"),
            pair("c:/c", "C:/A"),
            pair("C:/Z", "C:/Y"),
            pair("C:/Loop", "C:/Loop/sub"),
        ];
        assert_eq!(cyclic(&jobs), HashSet::from([0, 1, 2, 4]));
        let s = Arc::new(Signal::default());
        let t = Instant::now();
        s.mark(t);
        s.mark(t + Duration::from_secs(1));
        s.mark(t);
        assert!(!s.take(t + QUIET));
        assert!(s.take(t + QUIET + Duration::from_secs(1)));
        assert!(!s.take(t + QUIET + Duration::from_secs(2)));
    }

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("FileFlow 监控 {:016x}", getrandom::u64().unwrap()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn precise_notifications_coalesce_wake_once_and_recover_after_failure_or_reset() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::default());
        let calls = count.clone();
        let signal = Arc::new(Signal {
            wake: Some(Arc::new(move |_| {
                calls.fetch_add(1, Ordering::Relaxed);
            })),
            ..Default::default()
        });
        let root = Path::new("C:/watch");
        let change = |name: &str| {
            signal.notify(
                root,
                notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join(name)),
            )
        };
        let take = || signal.take_batch(Instant::now() + QUIET).unwrap();
        change(".fileflowtrash/old");
        change(".FileFlowParts/staging");
        assert!(signal.ready().is_none());
        change("a");
        change("a");
        assert_eq!(count.load(Ordering::Relaxed), 1);
        let baseline = take();
        assert!(baseline.paths().is_none());
        change("b");
        change("b");
        baseline.complete();
        let batch = take();
        assert_eq!(batch.paths(), Some([PathBuf::from("b")].as_slice()));
        drop(batch);
        change("c");
        let retry = take();
        assert!(retry.paths().is_none());
        signal.reset();
        retry.complete();
        change("d");
        let full = take();
        assert!(full.paths().is_none());
        full.complete();
        change("e");
        signal.notify(
            root,
            notify::Event::new(EventKind::Remove(notify::event::RemoveKind::File))
                .add_path(root.join("f")),
        );
        assert!(take().paths().is_none());
    }

    #[test]
    fn watch_limits_and_expired_baseline_require_full_scan() {
        let signal = Arc::new(Signal::default());
        let now = Instant::now();
        let file = Some(Path::new("draft"));
        signal.mark(now);
        signal.take_batch(now + QUIET).unwrap().complete();
        for i in 0..=MAX_PATHS {
            signal.add(now, Some(Path::new(&format!("file-{i}"))));
        }
        let full = signal.take_batch(now + QUIET).unwrap();
        assert!(full.paths().is_none());
        full.complete();
        signal.add(now, Some(Path::new(&"a".repeat(MAX_PATH_BYTES + 1))));
        let full = signal.take_batch(now + QUIET).unwrap();
        assert!(full.paths().is_none());
        full.complete();
        for i in 0..=50 {
            signal.add(now + Duration::from_millis(i * 100), file);
        }
        signal.take_batch(now + MAX_WAIT).unwrap().complete();
        signal.add(now + CHECK_INTERVAL, file);
        assert!(signal
            .take_batch(now + CHECK_INTERVAL + QUIET)
            .unwrap()
            .paths()
            .is_none());
    }

    #[test]
    fn mapped_watch_rescans_once_after_attach_and_reconnect() {
        let dir = Scratch::new();
        let mut j = Job {
            trigger: Trigger::Watch,
            source: End::local(dir.0.display().to_string()),
            ..Default::default()
        };
        assert!(!rescan_on_attach(&j));
        j.virtual_drive = Some(alias());
        assert!(rescan_on_attach(&j));
        j.mode = JobMode::Full;
        assert!(!rescan_on_attach(&j));
        j.mode = JobMode::Mirror;
        j.virtual_drive.as_mut().unwrap().source = false;
        assert!(!rescan_on_attach(&j));
        j.virtual_drive.as_mut().unwrap().source = true;
        assert!(Schedule::new(vec![j.clone()]).active.is_empty());
        j.approved = j.signature();
        let signal = Arc::new(Signal::default());
        let mut monitor = Registration::new(j, signal.clone()).unwrap();
        let warnings = Warnings::default();
        for reconnect in [false, true] {
            signal.fault.store(reconnect, Ordering::Release);
            monitor.tick(0, Instant::now(), &warnings);
            let after_quiet = Instant::now() + QUIET;
            assert!(signal.take(after_quiet));
            assert!(!signal.take(after_quiet));
            monitor.tick(0, after_quiet, &warnings);
            assert!(!signal.take(after_quiet + QUIET));
        }
    }

    #[test]
    fn windows_notify_reports_changes_and_detaches_after_update() {
        let dir = Scratch::new();
        let file = dir.0.join("资源 文件.txt");
        let mut j = Job {
            trigger: Trigger::Watch,
            source: End::local(dir.0.display().to_string()),
            target: End {
                kind: Kind::Baidu,
                path: "/apps/测试".into(),
                file: false,
            },
            ..Default::default()
        };
        bind(&mut j).unwrap();
        j.approved = j.signature();
        let mut s = Schedule::new(vec![j.clone()]);
        let start = Instant::now();
        loop {
            fs::write(&file, b"local-only").unwrap();
            thread::sleep(Duration::from_millis(40));
            if let Some(fired) = s.pop_at(Instant::now() + QUIET, clock()) {
                assert_eq!(fired, j);
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(6),
                "monitor timeout: {:?}",
                s.warning()
            );
        }
        s.update(vec![]);
        fs::write(&file, b"detached").unwrap();
        assert!(s.pop_at(Instant::now() + QUIET, clock()).is_none());
    }
}
