use std::{
    collections::VecDeque,
    io,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
        Arc, Mutex,
    },
};

use crate::transfer_stats::{Active, Adaptive, FileProgress};
use crate::{
    performance::{Direction, Flow, Policy, Upload},
    store::Job,
};
use std::{
    thread::{self, ThreadId},
    time::{Duration, Instant},
};
pub(crate) const LOCKED: &str = "文件正被占用，请关闭写入程序后重试";
pub(crate) const RECENT_ACTIVITY: usize = 256;
/// Bound the optional retry manifest so a failed large job cannot retain an
/// unbounded copy of every relative path in memory.
pub(crate) const MAX_FAILED_PATHS: usize = 10_000;
pub(crate) const MAX_FAILED_PATH_BYTES: usize = 2 * 1024 * 1024;
pub(crate) fn locked(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(32 | 33))
}
pub(crate) fn file_error(e: io::Error) -> String {
    if locked(&e) {
        LOCKED.into()
    } else {
        e.to_string()
    }
}
struct RetryLimit(AtomicUsize);

impl Default for RetryLimit {
    fn default() -> Self {
        Self(AtomicUsize::new(3))
    }
}

#[derive(Default)]
pub struct Control {
    pub(crate) preview: std::sync::OnceLock<Mutex<crate::preview::Feed>>,
    retries: RetryLimit,
    flow: Arc<Flow>,
    files: AtomicU64,
    bytes: AtomicU64,
    scanned: AtomicU64,
    name: Mutex<std::collections::HashMap<ThreadId, Active>>,
    external: Mutex<Vec<FileProgress>>,
    recent: Mutex<VecDeque<FileProgress>>,
    pub(crate) adaptive: Adaptive,
    pub(crate) expected: Mutex<(usize, u64)>,
    deferred: AtomicUsize,
    delayed: AtomicBool,
    waiting: Mutex<String>,
    errors: Mutex<Vec<String>>,
    failures: AtomicU64,
    failed_paths: Mutex<std::collections::BTreeSet<String>>,
    failed_path_bytes: AtomicUsize,
    failed_paths_overflow: AtomicBool,
    copy_acl: AtomicBool,
    allow_writers: AtomicBool,
    fxp: AtomicBool,
    hot_source: std::sync::OnceLock<Job>,
    hot_snapshot: std::sync::OnceLock<Result<crate::snapshot::Snapshot, String>>,
}
impl Control {
    pub(crate) fn configure(&self, policy: &Policy, job: &Job) {
        self.flow.configure(*policy, job);
        self.copy_acl.store(job.copy_acl, Relaxed);
        self.allow_writers.store(!job.deny_write, Relaxed);
        self.fxp.store(job.fxp, Relaxed);
        if job.vss && job.hot_upload() {
            // Only snapshot the upload source. Downloads must use the live root.
            let mut source = job.clone();
            if source.source.kind != crate::store::Kind::Local {
                std::mem::swap(&mut source.source, &mut source.target);
            }
            source.mode = crate::core::JobMode::Backup;
            let _ = self.hot_source.set(source);
        }
    }
    pub(crate) fn locked_source(&self, relative: &str) -> Result<std::path::PathBuf, String> {
        let job = self.hot_source.get().ok_or(LOCKED)?;
        let snapshot = self
            .hot_snapshot
            .get_or_init(|| crate::snapshot::Snapshot::create(job, self))
            .as_ref()
            .map_err(|e| format!("占用文件热备份失败 · {e}"))?;
        self.check().map_err(crate::store::err)?;
        crate::core::paths::checked_path(
            std::path::Path::new(snapshot.source()),
            std::path::Path::new(relative),
            false,
        )
        .map_err(crate::store::err)
    }
    pub(crate) fn copy_acl(&self) -> bool {
        self.copy_acl.load(Relaxed)
    }
    pub(crate) fn deny_write(&self) -> bool {
        !self.allow_writers.load(Relaxed)
    }
    pub(crate) fn fxp(&self) -> bool {
        self.fxp.load(Relaxed)
    }
    pub(crate) fn start_transfer(&self, job: &Job) {
        let policy = self.policy();
        self.adaptive
            .setup(policy.workers(job), policy.initial(job), job.adaptive);
        if policy.preset == crate::performance::Preset::Smart && job.adaptive {
            self.adaptive.monitor_pressure();
        }
    }
    pub(crate) fn low_priority(&self) -> bool {
        matches!(
            self.policy().preset,
            crate::performance::Preset::Low | crate::performance::Preset::Game
        )
    }
    pub(crate) fn tune_worker(&self) {
        if self.low_priority() {
            crate::platform::lower_worker_priority();
        }
    }
    pub(crate) fn worker_cap(&self, requested: usize) -> usize {
        self.flow.cap(requested)
    }
    pub(crate) fn policy(&self) -> Policy {
        self.flow.policy()
    }
    pub(crate) fn pace_local(&self, bytes: u64) -> io::Result<()> {
        self.flow.pace(Direction::Local, bytes)
    }
    pub(crate) fn pace_download(&self, bytes: u64) -> Result<(), String> {
        self.flow
            .pace(Direction::Download, bytes)
            .map_err(crate::store::err)
    }
    pub(crate) fn upload_reader<R: io::Read>(&self, input: R) -> Upload<R> {
        Upload {
            flow: self.flow.clone(),
            input,
        }
    }
    pub(crate) fn upload_body(&self, body: Vec<u8>) -> reqwest::blocking::Body {
        if self.policy().upload_mib == 0 {
            return body.into();
        }
        let n = body.len() as u64;
        reqwest::blocking::Body::sized(self.upload_reader(io::Cursor::new(body)), n)
    }
    // Blocking request timeout includes the time spent pacing its upload body.
    pub(crate) fn upload_timeout(&self, base_seconds: u64, bytes: u64, lanes: usize) -> Duration {
        let speed = (self.policy().upload_mib as u64) << 20;
        let allowance = if speed == 0 {
            0
        } else {
            bytes
                .saturating_mul(self.worker_cap(lanes) as u64)
                .div_ceil(speed)
        };
        Duration::from_secs(base_seconds.saturating_add(allowance))
    }
    /// Number of additional attempts after the original request.
    pub fn set_retries(&self, n: usize) {
        self.retries.0.store(n.min(8), Relaxed)
    }
    pub fn retries(&self) -> usize {
        self.retries.0.load(Relaxed)
    }
    pub fn cancel_flag(&self) -> std::sync::Arc<AtomicBool> {
        self.flow.cancel.clone()
    }
    pub fn cancelled(&self) -> bool {
        self.flow.cancel.load(Relaxed)
    }
    pub fn cancel(&self) {
        self.flow.cancel()
    }
    pub fn paused(&self) -> bool {
        self.flow.paused.load(Relaxed)
    }
    pub fn pause(&self, b: bool) {
        self.flow.pause(b)
    }
    pub fn check(&self) -> io::Result<()> {
        self.flow.check()
    }
    pub fn scan(&self, files: u64) {
        self.scanned.fetch_add(files, Relaxed);
    }
    pub fn current(&self, name: &str) {
        self.begin_action(name, 0, "处理中");
    }
    pub fn begin(&self, name: &str, size: u64) {
        self.begin_action(name, size, "传输");
    }
    pub fn begin_action(&self, name: &str, size: u64, action: &str) {
        let mut m = self.name.lock().unwrap();
        if m.len() > 64 {
            m.clear()
        }
        m.insert(thread::current().id(), Active::new(name, size, action));
    }
    pub fn add(&self, bytes: u64) {
        self.add_for(thread::current().id(), bytes)
    }
    pub fn add_for(&self, id: ThreadId, n: u64) {
        self.bytes.fetch_add(n, Relaxed);
        if let Some(f) = self.name.lock().unwrap().get_mut(&id) {
            f.add(n);
        }
        self.tune();
    }
    pub fn sub(&self, bytes: u64) {
        self.sub_for(thread::current().id(), bytes)
    }
    pub fn sub_for(&self, id: ThreadId, n: u64) {
        let _ = self
            .bytes
            .try_update(Relaxed, Relaxed, |b| Some(b.saturating_sub(n)));
        if let Some(f) = self.name.lock().unwrap().get_mut(&id) {
            f.sub(n)
        }
    }
    pub fn done(&self) {
        let mut finished = None;
        if let Some(mut active) = self
            .name
            .lock()
            .unwrap()
            .remove(&std::thread::current().id())
        {
            let mut row = active.read();
            row.status = "已完成".into();
            row.transferred = row.transferred.max(row.size);
            row.speed = 0.;
            finished = Some(row.clone());
            self.push_recent(row);
        }
        if let Some(row) = finished {
            self.transfer_event(&row.name, row.size, "已完成");
        }
        self.files.fetch_add(1, Relaxed);
    }
    pub fn set(&self, files: u64, bytes: u64) {
        self.files.store(files, Relaxed);
        self.bytes.store(bytes, Relaxed);
        self.tune();
    }
    pub(crate) fn expect_more(&self, files: usize, bytes: u64) {
        let mut expected = self.expected.lock().unwrap();
        expected.0 = expected.0.saturating_add(files);
        expected.1 = expected.1.saturating_add(bytes);
    }
    pub(crate) fn retract_expected(&self, files: usize, bytes: u64) {
        let mut expected = self.expected.lock().unwrap();
        expected.0 = expected.0.saturating_sub(files);
        expected.1 = expected.1.saturating_sub(bytes);
    }
    pub fn fail(&self, error: String) {
        let mut failed = None;
        if let Some(mut active) = self
            .name
            .lock()
            .unwrap()
            .remove(&std::thread::current().id())
        {
            let mut row = active.read();
            row.status = "失败".into();
            row.speed = 0.;
            row.error = Some(error.clone());
            if row.action != "处理中" {
                self.push_failed_path(&row.name);
            }
            failed = Some(row.clone());
            self.push_recent(row);
        }
        if let Some(row) = failed {
            self.transfer_event(&row.name, row.size, "失败");
        }
        self.failures.fetch_add(1, Relaxed);
        let mut e = self.errors.lock().unwrap();
        if e.len() < 300 {
            e.push(error)
        }
    }
    pub fn progress(&self) -> (u64, u64, u64, u64) {
        (
            self.files.load(Relaxed),
            self.bytes.load(Relaxed),
            self.scanned.load(Relaxed),
            self.failures.load(Relaxed),
        )
    }
    pub fn inflight(&self) -> Vec<String> {
        // The progress view only needs names. Avoid cloning every FileProgress
        // (including counters and error strings) and sorting the full records
        // on each repaint while a transfer is active.
        let external = self.external.lock().unwrap();
        if !external.is_empty() {
            return external.iter().map(|p| p.name.clone()).collect();
        }
        let mut names = self
            .name
            .lock()
            .unwrap()
            .values()
            .map(|p| p.name().to_owned())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    }
    pub fn errors(&self) -> Vec<String> {
        self.errors.lock().unwrap().clone()
    }
    /// Return exact paths which reached a final per-file failure. None means
    /// the bounded manifest overflowed and a full re-preview is required.
    pub(crate) fn take_failed_paths(&self) -> Option<Vec<String>> {
        let mut paths = self.failed_paths.lock().unwrap();
        if self.failed_paths_overflow.load(Relaxed) {
            paths.clear();
            self.failed_path_bytes.store(0, Relaxed);
            return None;
        }
        self.failed_path_bytes.store(0, Relaxed);
        Some(std::mem::take(&mut *paths).into_iter().collect())
    }
    pub(crate) fn failed_paths_complete(&self) -> bool {
        !self.failed_paths_overflow.load(Relaxed)
    }
    fn push_failed_path(&self, name: &str) {
        if self.failed_paths_overflow.load(Relaxed) {
            return;
        }
        if !crate::retry::valid_path(name) {
            self.failed_paths_overflow.store(true, Relaxed);
            return;
        }
        let mut paths = self.failed_paths.lock().unwrap();
        if paths.contains(name) {
            return;
        }
        let bytes = name.len();
        let used = self.failed_path_bytes.load(Relaxed);
        if paths.len() >= MAX_FAILED_PATHS || used.saturating_add(bytes) > MAX_FAILED_PATH_BYTES {
            self.failed_paths_overflow.store(true, Relaxed);
            return;
        }
        paths.insert(name.to_owned());
        self.failed_path_bytes.store(used + bytes, Relaxed);
    }
}

#[cfg(test)]
mod activity_tests {
    use super::*;

    #[test]
    fn completed_and_failed_files_stay_visible_with_a_fixed_limit() {
        let ctrl = Control::default();
        ctrl.begin_action("资料/已完成.txt", 4, "上传");
        ctrl.add(4);
        ctrl.done();
        assert!(ctrl.rows().is_empty());
        let recent = ctrl.recent(10);
        assert_eq!(recent[0].name, "资料/已完成.txt");
        assert_eq!(recent[0].action, "上传");
        assert_eq!(recent[0].status, "已完成");

        ctrl.begin_action("资料/失败.txt", 8, "下载");
        ctrl.fail("网络错误".into());
        assert_eq!(ctrl.recent(1)[0].status, "失败");
        assert_eq!(ctrl.recent(1)[0].error.as_deref(), Some("网络错误"));

        for index in 0..RECENT_ACTIVITY + 12 {
            ctrl.record_activity(&format!("第 {index} 项"), 0, "复制到目标", "已完成", None);
        }
        let recent = ctrl.recent(RECENT_ACTIVITY);
        assert_eq!(recent.len(), RECENT_ACTIVITY);
        assert_eq!(recent[0].name, format!("第 {} 项", RECENT_ACTIVITY + 11));
    }

    #[test]
    fn final_failure_exports_a_bounded_exact_path_manifest() {
        let ctrl = Control::default();
        ctrl.begin_action("Texture-Common/序列图/Cloud01_8x8.exr", 4, "上传");
        ctrl.fail("百度网盘请求失败（HTTP 400）".into());
        assert_eq!(
            ctrl.take_failed_paths().unwrap(),
            vec!["Texture-Common/序列图/Cloud01_8x8.exr"]
        );
        assert!(ctrl.failed_paths_complete());
        assert!(ctrl.take_failed_paths().unwrap().is_empty());
    }

    #[test]
    fn parallel_failure_keeps_path_action_and_retry_candidate() {
        let ctrl = Control::default();
        let result = ctrl.parallel(
            1,
            1,
            || (),
            |_, _| {
                ctrl.begin_action("序列图/Cloud01_8x8.exr", 8, "上传并替换");
                Some(Err("百度网盘请求失败（HTTP 400）".into()))
            },
        );
        assert!(result.is_ok());
        assert!(ctrl
            .errors()
            .iter()
            .any(|e| e
                .contains("序列图/Cloud01_8x8.exr · 上传并替换 · 百度网盘请求失败（HTTP 400）")));
        assert_eq!(
            ctrl.take_failed_paths().unwrap(),
            vec!["序列图/Cloud01_8x8.exr"]
        );
    }

    #[test]
    fn stage_names_are_skipped_but_chinese_filenames_and_batch_limits_are_preserved() {
        let ctrl = Control::default();
        ctrl.current("正在检查目录");
        ctrl.fail("连接失败".into());
        ctrl.begin_action("正在编辑.txt", 1, "上传");
        ctrl.fail("连接失败".into());
        assert_eq!(ctrl.take_failed_paths().unwrap(), ["正在编辑.txt"]);
        for n in 0..=MAX_FAILED_PATHS {
            ctrl.push_failed_path(&format!("file-{n}"));
        }
        assert!(ctrl.take_failed_paths().is_none());
    }
}

impl Control {
    pub(crate) fn rows(&self) -> Vec<FileProgress> {
        let list = self.external.lock().unwrap().clone();
        if !list.is_empty() {
            return list;
        }
        let mut rows = self
            .name
            .lock()
            .unwrap()
            .values_mut()
            .map(Active::read)
            .collect::<Vec<_>>();
        if self.paused() {
            for row in &mut rows {
                row.speed = 0.
            }
        }
        rows.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        rows
    }
    pub(crate) fn set_external(&self, rows: Vec<FileProgress>) {
        *self.external.lock().unwrap() = rows
    }
    pub(crate) fn recent(&self, limit: usize) -> Vec<FileProgress> {
        self.recent
            .lock()
            .unwrap()
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }
    pub(crate) fn activity_snapshot(&self) -> Vec<FileProgress> {
        self.recent.lock().unwrap().iter().rev().cloned().collect()
    }
    pub(crate) fn record_activity(
        &self,
        name: &str,
        size: u64,
        action: &str,
        status: &str,
        error: Option<&str>,
    ) {
        self.push_recent(FileProgress {
            name: name.into(),
            action: action.into(),
            status: status.into(),
            error: error.map(str::to_owned),
            transferred: if status == "已完成" { size } else { 0 },
            size,
            speed: 0.,
        });
    }
    fn push_recent(&self, row: FileProgress) {
        let mut recent = self.recent.lock().unwrap();
        if recent.len() == RECENT_ACTIVITY {
            recent.pop_front();
        }
        recent.push_back(row);
    }
    fn tune(&self) {
        self.adaptive.sample(
            self.files.load(Relaxed),
            self.bytes.load(Relaxed),
            Instant::now(),
        );
    }
    pub fn throttle(&self) {
        self.adaptive.backoff()
    }
    pub fn limit(&self, cap: usize) -> usize {
        self.adaptive.limit(self.worker_cap(cap))
    }
    pub(crate) fn delay_locks(&self, b: bool) {
        self.delayed.store(b, Relaxed)
    }
    pub(crate) fn delay_budget(&self) -> usize {
        if self.delayed.load(Relaxed) {
            self.retries()
        } else {
            0
        }
    }
    pub(crate) fn pending(&self) -> usize {
        self.deferred.load(Relaxed)
    }
    pub(crate) fn set_wait(&self, text: &str) {
        *self.waiting.lock().unwrap() = text.into()
    }
    pub(crate) fn wait_message(&self) -> String {
        self.waiting.lock().unwrap().clone()
    }
    pub(crate) fn clear_current(&self) {
        self.name.lock().unwrap().remove(&thread::current().id());
    }
    pub(crate) fn defer(&self) {
        self.deferred.fetch_add(1, Relaxed);
        self.clear_current()
    }
    pub(crate) fn wait_locks(&self, round: usize) -> Result<(), String> {
        let delay = [2, 5, 10, 15, 20, 30, 30, 30][round.min(7)];
        for _ in 0..delay * 20 {
            self.check().map_err(|e| e.to_string())?;
            thread::sleep(Duration::from_millis(50));
        }
        self.deferred.store(0, Relaxed);
        Ok(())
    }
    /// Consume all available work before retrying just the files Windows has locked.
    /// None indicates an operation belonging to the other (isolation) phase.
    pub(crate) fn parallel<B>(
        &self,
        count: usize,
        workers: usize,
        init: impl Fn() -> B + Sync,
        run: impl Fn(usize, &mut B) -> Option<Result<(), String>> + Sync,
    ) -> Result<(), String> {
        let workers = self.worker_cap(workers);
        let mut retry: Vec<usize> = vec![];
        let budget = self.delay_budget();
        for round in 0..=budget {
            let len = if round == 0 { count } else { retry.len() };
            if len == 0 {
                break;
            }
            if round > 0 {
                self.wait_locks(round - 1)?;
            }
            let next = AtomicUsize::new(0);
            let pending = Mutex::new(Vec::new());
            thread::scope(|s| {
                let mut handles = Vec::new();
                for rank in 0..workers.clamp(1, 32).min(len) {
                    let (next, pending, retry, init, run) = (&next, &pending, &retry, &init, &run);
                    handles.push(s.spawn(move || {
                        self.tune_worker();
                        let mut b = None;
                        while next.load(Relaxed) < len && self.check().is_ok() {
                            if rank >= self.limit(workers) {
                                thread::sleep(Duration::from_millis(40));
                                continue;
                            }
                            let pos = next.fetch_add(1, Relaxed);
                            if pos >= len {
                                break;
                            }
                            let i = if round == 0 { pos } else { retry[pos] };
                            match run(i, b.get_or_insert_with(init)) {
                                Some(Ok(())) => self.done(),
                                Some(Err(_)) if self.cancelled() => break,
                                Some(Err(e)) if e == LOCKED && round < budget => {
                                    self.defer();
                                    pending.lock().unwrap().push(i);
                                }
                                Some(Err(e)) => {
                                    let active = self
                                        .name
                                        .lock()
                                        .unwrap()
                                        .get_mut(&thread::current().id())
                                        .map(|f| {
                                            let row = f.read();
                                            (row.name, row.action)
                                        });
                                    let detail = active.map_or_else(
                                        || e.clone(),
                                        |(name, action)| format!("{name} · {action} · {e}"),
                                    );
                                    self.fail(detail);
                                }
                                None => {}
                            }
                        }
                        self.clear_current();
                    }));
                }
                for h in handles {
                    if h.join().is_err() {
                        self.fail("传输线程异常退出，请检查设备后重新预览".into())
                    }
                }
            });
            self.check().map_err(|e| e.to_string())?;
            retry = pending.into_inner().unwrap();
            if retry.is_empty() {
                break;
            }
        }
        Ok(())
    }
}
