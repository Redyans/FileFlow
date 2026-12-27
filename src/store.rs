use crate::{
    baidu, bridge,
    core::{now_stamp, JobMode},
    Control,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};
pub type Res<T> = Result<T, String>;
pub fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, Debug)]
pub enum Kind {
    #[default]
    Local,
    Baidu,
    AliPan,
    P115,
    Remote,
}
impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Local => "本机 / NAS",
            Self::Baidu => "百度网盘",
            Self::AliPan => "阿里云盘",
            Self::P115 => "115 网盘",
            Self::Remote => "云盘 / 服务器",
        }
    }
    pub fn native(self) -> bool {
        matches!(self, Self::Baidu | Self::AliPan | Self::P115)
    }
}
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct End {
    pub kind: Kind,
    pub path: String,
    pub file: bool,
}
impl End {
    pub fn local(path: String) -> Self {
        Self {
            path,
            ..Default::default()
        }
    }
    pub fn child(&self, name: &str) -> Self {
        let path = match self.kind {
            Kind::Local => Path::new(&self.path).join(name).display().to_string(),
            Kind::Remote if self.path.ends_with(':') => format!("{}{name}", self.path),
            _ => format!("{}/{name}", self.path.trim_end_matches('/')),
        };
        Self {
            path,
            kind: self.kind,
            file: false,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
pub enum Trigger {
    #[default]
    Manual,
    Startup,
    Minutes,
    Daily,
    Weekly,
    Monthly,
    Watch,
    Usb,
}
impl Trigger {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "手动",
            Self::Startup => "软件启动",
            Self::Minutes => "固定间隔",
            Self::Daily => "每天",
            Self::Weekly => "每周",
            Self::Monthly => "每月",
            Self::Watch => "实时监控",
            Self::Usb => "磁盘接入",
        }
    }
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Job {
    pub name: String,
    pub source: End,
    pub target: End,
    pub mode: JobMode,
    pub workers: usize,
    pub verify: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub vss: bool,
    #[serde(skip_serializing_if = "is_true")]
    pub deny_write: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub copy_acl: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub fxp: bool,
    #[serde(skip_serializing_if = "is_true")]
    pub adaptive: bool,
    #[serde(skip_serializing_if = "is_true")]
    pub delay_locked: bool,
    pub skip_empty: bool,
    #[serde(skip_serializing_if = "is_true")]
    pub ignore_locks: bool,
    pub include: String,
    pub exclude: String,
    pub trigger: Trigger,
    pub minutes: u32,
    pub weekday: u16,
    pub month_day: u16,
    pub retries: usize,
    pub root_only: bool,
    pub hour: u16,
    pub minute: u16,
    pub auto_replace: bool,
    pub approved: String,
    pub device_serial: Option<u32>,
    pub device_target: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtual_drive: Option<crate::virtual_drive::Mapping>,
}
fn is_false(value: &bool) -> bool {
    !*value
}
fn is_true(value: &bool) -> bool {
    *value
}
impl Default for Job {
    fn default() -> Self {
        Self {
            name: "我的备份".into(),
            source: End::default(),
            target: End::default(),
            mode: JobMode::Backup,
            workers: 0,
            verify: false,
            vss: false,
            deny_write: true,
            copy_acl: false,
            fxp: false,
            adaptive: true,
            delay_locked: true,
            skip_empty: false,
            ignore_locks: true,
            include: String::new(),
            exclude: String::new(),
            trigger: Trigger::Manual,
            minutes: 60,
            weekday: 1,
            month_day: 1,
            retries: 3,
            root_only: false,
            hour: 21,
            minute: 0,
            auto_replace: false,
            approved: String::new(),
            device_serial: None,
            device_target: false,
            virtual_drive: None,
        }
    }
}
impl Job {
    pub(crate) fn hot_upload(&self) -> bool {
        self.mode == JobMode::TwoWay && self.has(Kind::Baidu) && self.has(Kind::Local)
    }

    pub(crate) fn supports_vss(&self) -> bool {
        self.hot_upload()
            || self.source.kind == Kind::Local
                && matches!(self.mode, JobMode::Backup | JobMode::Full)
    }
    pub(crate) fn skips_lock(&self, name: &str) -> bool {
        if !self.ignore_locks || !self.has(Kind::Baidu) {
            return false;
        }
        let file = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if file
            .get(..6)
            .is_some_and(|v| v.eq_ignore_ascii_case(".lock_"))
        {
            return true;
        }
        // PureRef's per-session files use an exact 32-hex identifier.
        // Do not exclude ordinary .pur documents or arbitrary .lock names.
        file.get(..32)
            .is_some_and(|id| id.bytes().all(|b| b.is_ascii_hexdigit()))
            && (file[32..].eq_ignore_ascii_case(".lock")
                || file[32..].eq_ignore_ascii_case("_AutoSave.pur"))
    }
    pub fn workers(&self) -> usize {
        if self.workers > 0 {
            return self.workers.min(32);
        }
        if self.has(Kind::Baidu) {
            4
        } else if self.has(Kind::Remote) {
            8
        } else {
            std::thread::available_parallelism()
                .map(|n| n.get() / 2)
                .unwrap_or(4)
                .clamp(4, 12)
        }
    }
    pub fn ceiling(&self) -> usize {
        let max = if self.has(Kind::Baidu) { 8 } else { 32 };
        if self.workers == 0 && self.adaptive {
            self.workers().saturating_mul(2).min(max)
        } else {
            self.workers().min(max)
        }
    }
    pub fn excludes(&self) -> String {
        if self.root_only {
            format!("{}\n**/*", self.exclude)
        } else {
            self.exclude.clone()
        }
    }
    pub fn has(&self, k: Kind) -> bool {
        self.source.kind == k || self.target.kind == k
    }
    pub fn signature(&self) -> String {
        let mut j = self.clone();
        j.approved.clear();
        // A session-local drive alias does not change the file transfer contract.
        j.virtual_drive = None;
        blake3::hash(&serde_json::to_vec(&j).unwrap())
            .to_hex()
            .to_string()
    }
    fn approval(&self) -> Option<&str> {
        (self.trigger != Trigger::Manual && !self.approved.is_empty())
            .then_some(self.approved.as_str())
    }
    pub fn armed(&self) -> bool {
        self.approval().is_some_and(|s| s == self.signature())
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum CloseAction {
    Tray,
    Taskbar,
    Exit,
    #[default]
    #[serde(other)]
    Ask,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeOptions {
    pub policy: crate::performance::Policy,
    pub quiet_login: bool,
    pub close_action: CloseAction,
    pub isolation_limit: usize,
}
impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            policy: Default::default(),
            quiet_login: false,
            close_action: CloseAction::Ask,
            isolation_limit: 20,
        }
    }
}
impl RuntimeOptions {
    pub fn normalize(&mut self) {
        self.policy.normalize();
        self.isolation_limit = self.isolation_limit.clamp(1, 10000);
    }
    fn unchanged(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub schema_version: u32,
    pub jobs: Vec<Job>,
    pub chosen: usize,
    pub light: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub follow_system: bool,
    #[serde(skip_serializing_if = "RuntimeOptions::unchanged")]
    pub runtime: RuntimeOptions,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: 4,
            jobs: vec![Job::default()],
            chosen: 0,
            light: false,
            follow_system: false,
            runtime: Default::default(),
        }
    }
}
impl Settings {
    fn decode(bytes: &[u8]) -> Res<Self> {
        let v: serde_json::Value = serde_json::from_slice(bytes).map_err(err)?;
        // Older v4 clients saved a single opt-in for closing to the tray.
        let legacy_tray = v["runtime"]["close_action"].is_null()
            && v["runtime"]["close_to_tray"].as_bool() == Some(true);
        let mut s = match v["schema_version"].as_u64() {
            Some(1) => {
                let text = |k: &str| v[k].as_str().unwrap_or("").to_owned();
                let mut s = Self::default();
                s.jobs[0] = Job {
                    source: End::local(text("source")),
                    target: End::local(text("target")),
                    mode: serde_json::from_value(v["mode"].clone()).unwrap_or_default(),
                    workers: v["workers"].as_u64().unwrap_or(4) as _,
                    include: text("include_patterns"),
                    exclude: text("exclude_patterns"),
                    ..Default::default()
                };
                s
            }
            Some(2 | 3 | 4) => serde_json::from_value(v).map_err(err)?,
            _ => return Err("配置版本无效或过新".into()),
        };
        s.schema_version = 4;
        if legacy_tray {
            s.runtime.close_action = CloseAction::Tray;
        }
        s.runtime.normalize();
        if s.jobs.is_empty() {
            s.jobs.push(Job::default())
        }
        s.chosen = s.chosen.min(s.jobs.len() - 1);
        for j in &mut s.jobs {
            j.workers = j.workers.min(32);
            j.minutes = j.minutes.clamp(1, 43200);
            j.hour = j.hour.min(23);
            j.weekday = j.weekday.clamp(1, 7);
            j.month_day = j.month_day.clamp(1, 31);
            j.retries = j.retries.min(8);
            j.minute = j.minute.min(59);
        }
        Ok(s)
    }
    pub fn disarm_cloud(&mut self) {
        for j in &mut self.jobs {
            if j.has(Kind::Baidu) || j.has(Kind::Remote) {
                j.approved.clear()
            }
        }
    }
}
pub fn atomic(path: &Path, bytes: &[u8]) -> Res<()> {
    let temp = path.with_extension(format!("{}.{}.tmp", std::process::id(), now_stamp()));
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)
        .map_err(err)?;
    let result = f.write_all(bytes).and_then(|_| f.sync_all());
    drop(f);
    if let Err(e) = result.and_then(|_| fs::rename(&temp, path)) {
        let _ = fs::remove_file(temp);
        return Err(err(e));
    }
    Ok(())
}
pub fn writable(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let p = dir.join(format!(".write-{}-{}", std::process::id(), now_stamp()));
    drop(
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)?,
    );
    fs::remove_file(p)
}
pub fn location() -> Res<PathBuf> {
    let p = std::env::current_exe().map_err(err)?.with_file_name("data");
    if writable(&p).is_ok() {
        return Ok(p);
    }
    let p = PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("程序目录只读且找不到用户目录")?)
        .join("FileFlow");
    writable(&p).map_err(err)?;
    Ok(p)
}
pub fn load(dir: &Path) -> (Settings, String) {
    let p = dir.join("settings.json");
    match fs::read(&p) {
        Ok(bytes) => match Settings::decode(&bytes) {
            Ok(s) => (s, String::new()),
            Err(e) => {
                let copy = p.with_file_name(format!("settings.{}.invalid.json", now_stamp()));
                if fs::rename(&p, &copy).is_ok() {
                    (
                        Settings::default(),
                        format!("配置读取失败，原件已保留为 {}。{e}", copy.display()),
                    )
                } else {
                    (
                        Settings::default(),
                        format!("配置损坏且无法备份，请先检查权限。{e}"),
                    )
                }
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => (Settings::default(), String::new()),
        Err(e) => (
            Settings::default(),
            format!("无法读取设置，请检查目录权限。{e}"),
        ),
    }
}
pub fn save(dir: &Path, s: &Settings) -> Res<()> {
    let p = dir.join("settings.json");
    let bytes = serde_json::to_vec_pretty(s).map_err(err)?;
    if p.try_exists().map_err(err)? {
        let prior = fs::read(&p).map_err(err)?;
        if prior == bytes {
            return Ok(());
        }
        Settings::decode(&prior).map_err(|_| "请先备份并移走无法读取的配置")?;
    }
    atomic(&p, &bytes)
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Vault {
    pub account: u64,
    pub baidu: Option<baidu::Credentials>,
    pub ali: Option<crate::native::Auth>,
    pub ali_account: u64,
    pub p115: Option<crate::native::Auth>,
    pub p115_account: u64,
    password: String,
}
// Keep a client only while related work is alive. Concurrent plans share token
// refresh and account quotas, never task-local cache or progress.
type Session = (PathBuf, u64, std::sync::Weak<baidu::Client>);
static SESSIONS: std::sync::Mutex<Vec<Session>> = std::sync::Mutex::new(Vec::new());
static ALI_TASK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static P115_TASK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn native_slot(kind: Kind) -> Res<&'static std::sync::Mutex<()>> {
    match kind {
        Kind::AliPan => Ok(&ALI_TASK),
        Kind::P115 => Ok(&P115_TASK),
        _ => Err("请选择原生网盘连接".into()),
    }
}

fn acquire_native<'a>(
    slot: &'a std::sync::Mutex<()>,
    ctrl: &Control,
) -> Res<std::sync::MutexGuard<'a, ()>> {
    use std::sync::TryLockError;
    struct Waiting<'a>(&'a Control);
    impl Drop for Waiting<'_> {
        fn drop(&mut self) {
            self.0.set_wait("");
        }
    }
    let mut waiting = None;
    loop {
        ctrl.check().map_err(err)?;
        match slot.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(_)) => {
                return Err("网盘连接上次异常退出，请重启 FileFlow 后重试".into())
            }
            Err(TryLockError::WouldBlock) => {
                waiting.get_or_insert_with(|| {
                    ctrl.set_wait("正在等待网盘连接");
                    Waiting(ctrl)
                });
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}
impl Vault {
    pub fn load(dir: &Path) -> Res<Self> {
        match fs::read(dir.join("connections.dpapi")) {
            Ok(bytes) => serde_json::from_slice(&crate::platform::protect(&bytes, false)?)
                .map_err(|_| "连接数据损坏，请重新配置".into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(err(e)),
        }
    }
    pub fn save(&self, dir: &Path) -> Res<()> {
        atomic(
            &dir.join("connections.dpapi"),
            &crate::platform::protect(&serde_json::to_vec(self).map_err(err)?, true)?,
        )
    }
    pub fn bridge(dir: &Path) -> Res<bridge::Client> {
        let lock = SESSIONS.lock().map_err(err)?;
        let mut v = Self::load(dir)?;
        if v.password.is_empty() {
            let mut key = [0u8; 32];
            getrandom::fill(&mut key).map_err(err)?;
            v.password = key.iter().map(|x| format!("{x:02x}")).collect();
            v.save(dir)?;
        }
        drop(lock);
        bridge::Client::new(dir, &v.password)
    }
    pub fn with_baidu<R>(
        dir: &Path,
        ctrl: &Control,
        work: impl FnOnce(&baidu::Client) -> Res<R>,
    ) -> Res<R> {
        let (v, session) = {
            let mut pool = SESSIONS.lock().map_err(err)?;
            pool.retain(|(_, _, c)| c.strong_count() > 0);
            let mut v = Self::load(dir)?;
            let token = v.baidu.take().ok_or("请先在「连接管理」授权百度网盘")?;
            let old = pool
                .iter()
                .find(|(d, id, _)| d == dir && *id == v.account)
                .and_then(|(_, _, c)| c.upgrade());
            let session = match old {
                Some(s) => s,
                None => {
                    let s = std::sync::Arc::new(baidu::Client::new(token)?);
                    pool.push((dir.into(), v.account, std::sync::Arc::downgrade(&s)));
                    s
                }
            };
            (v, session)
        };
        let client = session.sibling();
        let result = client.account_id(ctrl).and_then(|id| {
            if id == 0 || id != v.account {
                return Err("网盘账号与绑定信息不一致，请重新授权并预览".into());
            }
            work(&client)
        });
        let _lock = SESSIONS.lock().map_err(err)?;
        let latest = session.credentials();
        let mut current = Self::load(dir)?;
        if current.account == v.account
            && current.baidu.as_ref().is_some_and(|t| {
                t.client_id == latest.client_id && t.access_token != latest.access_token
            })
        {
            current.baidu = Some(latest);
            current.save(dir)?
        }
        result
    }

    pub fn with_drive<R>(
        dir: &Path,
        kind: Kind,
        ctrl: &Control,
        work: impl FnOnce(&dyn crate::native::Drive) -> Res<R>,
    ) -> Res<R> {
        if kind == Kind::Baidu {
            return Self::with_baidu(dir, ctrl, |client| {
                let drive: &dyn crate::native::Drive = client;
                work(drive)
            });
        }
        // 同一连接只能有一个持久化令牌刷新流程，单任务内部仍由有界工作池并行传输。
        let _task = acquire_native(native_slot(kind)?, ctrl)?;
        let _guard = SESSIONS.lock().map_err(err)?;
        let vault = Self::load(dir)?;
        let auth = match kind {
            Kind::AliPan => vault.ali.clone().ok_or("请先在「连接管理」授权阿里云盘")?,
            Kind::P115 => vault
                .p115
                .clone()
                .ok_or("请先在「连接管理」授权 115 网盘")?,
            _ => unreachable!(),
        };
        let initial_client_id = auth.client_id.clone();
        let initial_refresh_token = auth.refresh_token.clone();
        drop(_guard);
        let shared = std::sync::Arc::new(std::sync::Mutex::new(auth));
        let client = crate::native::client(kind, shared.clone())?;
        let expected = match kind {
            Kind::AliPan => vault.ali_account,
            Kind::P115 => vault.p115_account,
            _ => 0,
        };
        let mut observed_account = expected;
        let result = client.account_id(ctrl).and_then(|id| {
            observed_account = id;
            if id == 0 || (expected != 0 && expected != id) {
                return Err("网盘账号与本机绑定信息不一致，请重新授权并预览".into());
            }
            work(client.as_ref())
        });
        let updated = shared.lock().map_err(err)?.clone();
        let _guard = SESSIONS.lock().map_err(err)?;
        let mut latest = Self::load(dir)?;
        let current = match kind {
            Kind::AliPan => &latest.ali,
            Kind::P115 => &latest.p115,
            _ => unreachable!(),
        };
        if observed_account != 0
            && (expected == 0 || expected == observed_account)
            && current.as_ref().is_some_and(|a| {
                a.client_id == initial_client_id && a.refresh_token == initial_refresh_token
            })
        {
            match kind {
                Kind::AliPan => {
                    latest.ali = Some(updated);
                    latest.ali_account = observed_account;
                }
                Kind::P115 => {
                    latest.p115 = Some(updated);
                    latest.p115_account = observed_account;
                }
                _ => unreachable!(),
            }
            latest.save(dir)?;
        }
        result
    }
}
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct Record {
    pub schema_version: u32,
    pub timestamp_unix_ms: u64,
    pub mode: String,
    pub result: String,
    pub level: String,
    pub operation_count: u64,
    pub completed_count: u64,
    pub copied_bytes: u64,
    pub error_count: u64,
    pub elapsed_ms: u64,
    pub job: String,
}
impl Record {
    pub fn new(
        j: &Job,
        c: &Control,
        total: usize,
        start: Instant,
        result: &str,
        success: bool,
    ) -> Self {
        let (completed_count, copied_bytes, _, error_count) = c.progress();
        Self {
            schema_version: 2,
            timestamp_unix_ms: now_stamp() as _,
            mode: j.mode.label().to_string(),
            result: result.into(),
            level: if success { "INFO" } else { "WARN" }.into(),
            operation_count: total as _,
            completed_count,
            copied_bytes,
            error_count,
            elapsed_ms: start.elapsed().as_millis() as _,
            job: j.signature()[..8].to_owned(),
        }
    }
    pub fn log(&self, dir: &Path) -> Res<()> {
        static LOG: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _writing = LOG.lock().map_err(err)?;
        let dir = dir.join("logs");
        fs::create_dir_all(&dir).map_err(err)?;
        let p = dir.join("runs.jsonl");
        if fs::metadata(&p).is_ok_and(|m| m.len() >= 4 * 1024 * 1024) {
            fs::rename(&p, dir.join("runs.previous.jsonl")).map_err(err)?;
        }
        let mut row = serde_json::to_vec(self).map_err(err)?;
        row.push(b'\n');
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .and_then(|mut f| f.write_all(&row))
            .map_err(err)
    }
    #[cfg(test)]
    pub fn recent(dir: &Path) -> Vec<Self> {
        History::load(dir).rows
    }
}

const HISTORY_LIMIT: usize = 500;
// 正常的摘要行约 250 字节。限制损坏或外部改写的日志占用的内存。
const HISTORY_BYTES: u64 = 256 * 1024;
#[derive(Default)]
pub struct History {
    rows: Vec<Record>,
    length: u64,
    created: Option<SystemTime>,
    complete: bool,
}
impl std::ops::Deref for History {
    type Target = [Record];
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}
impl History {
    pub fn load(dir: &Path) -> Self {
        let mut history = Self::default();
        history.refresh(dir);
        history
    }
    pub fn refresh(&mut self, dir: &Path) {
        // 读失败时保留上次快照，下一次任务完成后从同一偏移重试。
        let _ = fs::File::open(dir.join("logs/runs.jsonl")).and_then(|mut file| {
            let meta = file.metadata()?;
            self.update(&mut file, meta.len(), meta.created().ok())
        });
    }
    fn update(
        &mut self,
        file: &mut (impl Read + Seek),
        length: u64,
        created: Option<SystemTime>,
    ) -> io::Result<()> {
        // 仅在同一日志、上一行已完整写入的情况下复用上次的记录。
        let append = self.complete && self.created == created && length >= self.length;
        if append && length == self.length {
            return Ok(());
        }
        let offset = if append { self.length } else { 0 };
        let start = offset.max(length.saturating_sub(HISTORY_BYTES));
        file.seek(SeekFrom::Start(start))?;
        let mut buf = vec![0; (length - start) as usize];
        file.read_exact(&mut buf)?;
        let mut lines = buf.split(|&b| b == b'\n');
        if start > offset {
            // 截入行中间时丢弃首段，按行解析可跳过损坏的 UTF-8 或 JSON。
            lines.next();
        }
        let rows: Vec<Record> = lines
            .rev()
            .filter(|s| !s.is_empty() && s.len() <= 1024)
            .filter_map(|s| serde_json::from_slice(s).ok())
            .take(HISTORY_LIMIT)
            .collect();
        if append && start == offset {
            self.rows.truncate(HISTORY_LIMIT - rows.len());
            self.rows.splice(..0, rows);
        } else {
            self.rows = rows;
        }
        self.length = length;
        self.created = created;
        self.complete = length == 0 || buf.last() == Some(&b'\n');
        Ok(())
    }
    pub fn status(&self, job: &Job) -> (Option<&Record>, bool) {
        if self.rows.is_empty() {
            return (None, job.armed());
        }
        // 表格和属性栏均需显示最近结果和审批状态。只为当前行计算一次完整签名。
        let id = job.signature();
        let record = self.rows.iter().find(|r| r.job == id[..8]);
        (record, job.approval() == Some(id.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_provider_locks_are_independent() {
        let ali = native_slot(Kind::AliPan).unwrap();
        let p115 = native_slot(Kind::P115).unwrap();
        assert!(!std::ptr::eq(ali, p115));
        assert!(std::ptr::eq(native_slot(Kind::AliPan).unwrap(), ali));
        assert!(native_slot(Kind::Baidu).is_err());
    }

    #[test]
    fn native_wait_pauses_cancels_and_clears_status() {
        use std::{sync::Mutex, thread, time::Duration};
        for cancel in [true, false] {
            let slot = Mutex::new(());
            let busy = slot.lock().unwrap();
            let ctrl = Control::default();
            thread::scope(|scope| {
                let worker = scope.spawn(|| acquire_native(&slot, &ctrl).is_ok());
                let start = Instant::now();
                while ctrl.wait_message().is_empty() && start.elapsed() < Duration::from_secs(3) {
                    thread::sleep(Duration::from_millis(5));
                }
                let status = ctrl.wait_message();
                ctrl.pause(true);
                if cancel {
                    ctrl.cancel();
                } else {
                    drop(busy);
                    thread::sleep(Duration::from_millis(100));
                }
                let paused = !worker.is_finished();
                ctrl.pause(false);
                let acquired = worker.join().unwrap();
                assert_eq!(status, "正在等待网盘连接");
                assert!(cancel || paused);
                assert_eq!(acquired, !cancel);
                assert!(ctrl.wait_message().is_empty());
            });
        }
    }

    #[test]
    fn log_tail_is_bounded_and_appends_only_new_records() {
        let mut history = History::default();
        let mut bytes = vec![b'x'; 4 * 1024 * 1024];
        bytes.push(b'\n');
        for i in 0..550 {
            writeln!(bytes, r#"{{"timestamp_unix_ms":{i}}}"#).unwrap();
        }
        bytes.extend_from_slice(b"broken\n\xff\n{\"job\":");
        let mut file = io::Cursor::new(bytes);
        let mut len = file.get_ref().len() as u64;
        history.update(&mut file, len, None).unwrap();
        assert_eq!(history.len(), 500);
        assert_eq!(history[0].timestamp_unix_ms, 549);
        assert_eq!(history[499].timestamp_unix_ms, 50);
        file.get_mut().extend_from_slice(b"\"tail\"}\r\n");
        len = file.get_ref().len() as u64;
        history.update(&mut file, len, None).unwrap();
        assert_eq!(history[0].job, "tail");
        assert_eq!(history[1].timestamp_unix_ms, 549);
        // The next read must seek directly to the new records, ignoring the old bytes.
        file.get_mut().fill(b'x');
        file.get_mut()
            .extend_from_slice(b"{\"job\":\"a\"}\n{\"job\":\"b\"}\n");
        len = file.get_ref().len() as u64;
        history.update(&mut file, len, None).unwrap();
        history.update(&mut file, len, None).unwrap();
        assert_eq!(history.len(), 500);
        assert_eq!(history[0].job, "b");
        assert_eq!(history[1].job, "a");
        assert_eq!(history[2].job, "tail");
        assert_eq!(history[499].timestamp_unix_ms, 53);
        // Simulate a rotated, shorter file with no final newline.
        let mut rotated = io::Cursor::new(br#"{"job":"new"}"#);
        let len = rotated.get_ref().len() as u64;
        history.update(&mut rotated, len, None).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].job, "new");
    }

    #[test]
    fn displayed_approval_checks_the_full_signature() {
        let mut job = Job {
            trigger: Trigger::Daily,
            ..Job::default()
        };
        let mut history = History::default();
        let id = job.signature();
        history.rows.push(Record {
            job: id[..8].into(),
            ..Record::default()
        });
        for approved in [String::new(), id[..8].into(), id] {
            job.approved = approved;
            let (record, armed) = history.status(&job);
            assert!(record.is_some());
            assert_eq!(armed, job.armed());
            assert_eq!(armed, job.approved.len() == 64);
        }
        job.minutes += 1;
        let (record, armed) = history.status(&job);
        assert!(record.is_none() && !armed);
    }

    #[test]
    fn theme_setting_defaults_dark_and_round_trips() {
        let old = br#"{"schema_version":3,"jobs":[{}],"chosen":0}"#;
        let settings = Settings::decode(old).unwrap();
        assert!(!settings.light);
        let mut light = settings;
        light.light = true;
        let encoded = serde_json::to_vec(&light).unwrap();
        assert!(Settings::decode(&encoded).unwrap().light);
    }
}
