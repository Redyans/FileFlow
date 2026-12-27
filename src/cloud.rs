//! 本机与原生网盘之间的差异计划。只在复查清单后执行，隔离阶段最后运行。
use crate::{
    baidu::{Client, Entry},
    core::{now_stamp, paths, FilterMatcher, FilterRules, JobMode},
    native::Drive,
    preview::{COMPARE, EMPTY, LOCK, PROTECTED},
    store::*,
    Control,
};
use std::cmp::Ordering;

// 百度保留原生分片下载、完整校验和连接池实现，其余提供商走 Drive 默认安全流程。
mod verified;
impl Drive for Client {
    fn baidu_client(&self) -> Option<&crate::baidu::Client> {
        Some(self)
    }
    fn account_id(&self, c: &Control) -> Res<u64> {
        self.task_account(c)
    }
    fn list(&self, path: &str, c: &Control) -> Res<Vec<Entry>> {
        Client::list(self, path, c)
    }
    fn list_each(
        &self,
        path: &str,
        c: &Control,
        consume: &mut dyn FnMut(&[Entry]) -> Res<()>,
    ) -> Res<()> {
        Client::list_each(self, path, c, consume)
    }
    fn stat(&self, path: &str, c: &Control) -> Res<Entry> {
        Client::stat(self, path, c)
    }
    fn move_file(&self, from: &str, to: &str, c: &Control) -> Res<()> {
        Client::move_file(self, from, to, c)
    }
    fn ensure_dir(&self, path: &str, c: &Control) -> Res<()> {
        Client::mkdir(self, path, c)
    }
    fn upload(&self, local: &Path, remote: &str, state: &Path, c: &Control) -> Res<()> {
        Client::upload(self, local, remote, state, c)
    }
    fn validate_size(&self, size: u64) -> Res<()> {
        Client::validate_size(self, size)
    }
    fn validate_writable(&self, path: &str) -> Res<()> {
        Client::validate_writable(self, path)
    }
    fn stream(&self, _entry: &Entry, _c: &Control) -> Res<reqwest::blocking::Response> {
        Err("百度网盘下载需使用分片安全通道".into())
    }
    fn set_workers(&self, workers: usize) {
        Client::set_workers(self, workers)
    }
    fn download(&self, entry: &Entry, local: &Path, c: &Control) -> Res<()> {
        Client::download(self, entry, local, c)
    }
    fn compare(&self, entry: &Entry, local: &Path, c: &Control) -> Res<bool> {
        Client::compare(self, entry, local, c)
    }
}
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

const STREAM_QUEUE_CAPACITY: usize = 64;
type StreamItem = (String, Action, Pair);
#[derive(Clone, PartialEq, Eq)]
enum StreamTarget {
    Upload(Entry),
    Download(Local),
    Unknown,
}

struct StreamQueue {
    sender: Mutex<Option<mpsc::SyncSender<StreamItem>>>,
    queued: Mutex<HashSet<String>>,
    completed: Mutex<Vec<(String, Action, u64, StreamTarget)>>,
    errors: Mutex<Vec<String>>,
    // Replacements are only eligible after the corresponding directory is
    // completely listed. Mutating a paged listing could skip another file.
    replace_after_listing: bool,
}
impl StreamQueue {
    fn new(sender: mpsc::SyncSender<StreamItem>, replace_after_listing: bool) -> Self {
        Self {
            sender: Mutex::new(Some(sender)),
            queued: Mutex::new(HashSet::new()),
            completed: Mutex::new(Vec::new()),
            errors: Mutex::new(Vec::new()),
            replace_after_listing,
        }
    }
    fn enqueue(&self, name: String, action: Action, pair: Pair, c: &Control) -> Res<()> {
        if !streamable(&pair, action)
            && !(self.replace_after_listing && replaces(&pair) && !action.isolate())
        {
            return Ok(());
        }
        let key = name.to_uppercase();
        let bytes = size(&pair, action);
        if !self.queued.lock().unwrap().insert(key.clone()) {
            return Ok(());
        }
        let sender = self.sender.lock().unwrap().as_ref().cloned();
        let Some(sender) = sender else {
            self.queued.lock().unwrap().remove(&key);
            return Err("传输队列已关闭".into());
        };
        c.expect_more(1, bytes);
        let mut item = (key.clone(), action, pair);
        loop {
            if let Err(error) = c.check() {
                c.retract_expected(1, bytes);
                self.queued.lock().unwrap().remove(&key);
                return Err(err(error));
            }
            match sender.try_send(item) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Full(returned)) => {
                    item = returned;
                    thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    c.retract_expected(1, bytes);
                    self.queued.lock().unwrap().remove(&key);
                    return Err("后台传输队列已停止".into());
                }
            }
        }
    }
    fn close(&self) {
        self.sender.lock().unwrap().take();
    }
}

const STALE: &str = "文件或目录已发生变化，请重新核对";

fn transfer_contract(job: &Job) -> String {
    // USB approval binds the serial after preview. It is not a file choice.
    let mut job = job.clone();
    job.device_serial = None;
    job.signature()
}
fn streamable(pair: &Pair, action: Action) -> bool {
    match action {
        Action::Upload => pair.local.is_some() && pair.cloud.is_none(),
        Action::Download => pair.cloud.is_some() && pair.local.is_none(),
        Action::IsolateLocal | Action::IsolateRemote => false,
    }
}
fn streamed_target_matches(action: Action, expected: Option<&StreamTarget>, pair: &Pair) -> bool {
    match (action, expected, pair.local.as_ref(), pair.cloud.as_ref()) {
        (Action::Upload, Some(StreamTarget::Upload(before)), _, Some(after)) => before == after,
        (Action::Download, Some(StreamTarget::Download(before)), Some(after), _) => before == after,
        _ => false,
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Local {
    size: u64,
    time: SystemTime,
}
impl Local {
    fn from(m: &fs::Metadata) -> Res<Self> {
        if !m.is_file() || paths::is_link(m) {
            return Err(STALE.into());
        }
        Ok(Self {
            size: m.len(),
            time: m.modified().map_err(err)?,
        })
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Finding {
    Action(Action),
    Conflict,
    Equal,
    Extra,
    Empty,
    Protected,
}
#[derive(Default, Clone, PartialEq, Eq)]
struct Pair {
    name: String,
    folder: bool,
    local: Option<Local>,
    cloud: Option<Entry>,
    finding: Option<Finding>,
}
type Index = BTreeMap<String, Pair>;
fn reserved(p: &str) -> bool {
    p.split('/').any(|s| {
        s.eq_ignore_ascii_case(".FileFlowTrash") || s.eq_ignore_ascii_case(".FileFlowParts")
    })
}
fn insert<'a>(all: &'a mut Index, name: &str, folder: bool) -> Res<&'a mut Pair> {
    if name.is_empty()
        || name.contains('\\')
        || name
            .split('/')
            .any(|x| matches!(x, "" | "." | "..") || x.contains(':'))
    {
        return Err("遇到无法安全映射到 Windows 的文件名".into());
    }
    for part in name.split('/') {
        paths::check_name(std::ffi::OsStr::new(part))
            .map_err(|_| format!("文件名不能安全映射到 Windows：{name}"))?;
    }
    let p = all.entry(name.to_uppercase()).or_insert_with(|| Pair {
        name: name.to_string(),
        folder,
        ..Default::default()
    });
    if p.folder != folder || p.name != name {
        return Err(format!("文件与目录同名或大小写冲突，请检查 {name}"));
    }
    Ok(p)
}
fn local_tree(
    all: &mut Index,
    path: &Path,
    source: bool,
    filters: &FilterRules,
    job: &Job,
    c: &Control,
) -> Res<()> {
    let Some(meta) = paths::metadata(path).map_err(err)? else {
        return if source {
            Err("本地源路径不存在".into())
        } else {
            Ok(())
        };
    };
    if meta.is_file() {
        return Err("请选择本地目录".into());
    }
    let descend = !filters.exclude.iter().any(|s| s == "**/*");
    let matcher = filters.matcher();
    let mut normalized = String::new();
    let mut match_row = Vec::new();
    crate::core::walk::tree(path, c, Some("扫描本地"), err, |rel, m| {
        let name = rel
            .to_str()
            .ok_or("文件名不能表示为 Unicode")?
            .replace('\\', "/");
        if paths::is_link(m) {
            return Err(format!("检测到目录联接或链接，请改用普通文件夹。{name}"));
        }
        if m.is_dir() {
            insert(all, &name, true)?;
            return Ok(descend);
        }
        if matcher.allows_with(&rel, &mut normalized, &mut match_row) {
            insert(all, &name, false)?.local = Some(Local::from(m)?);
            c.scan(1);
            let action = if job.skips_lock(&name) {
                "已过滤"
            } else if m.len() == 0
                && job.has(Kind::Baidu)
                && (source || job.mode == JobMode::TwoWay)
            {
                "初步·空文件不支持"
            } else if source {
                "初步·上传候选"
            } else {
                "待云端清单"
            };
            c.preview_file("扫描本地", &name, m.len(), action);
        } else {
            c.preview_file("扫描本地", &name, m.len(), "已过滤");
        }
        Ok(false)
    })
}
fn remote_tree(
    all: &mut Index,
    cl: &dyn Drive,
    root: &str,
    source: bool,
    filters: &FilterRules,
    job: &Job,
    upload: bool,
    compare: Option<&Comparison<'_>>,
    stream: Option<&StreamQueue>,
    local_candidates: &BTreeMap<String, Vec<String>>,
    c: &Control,
) -> Res<HashSet<String>> {
    enum Update {
        Page(Vec<Entry>),
        Done(String, Res<()>),
    }
    // A fixed pool reads independent directories. The coordinator alone
    // touches the index; at most two pages wait behind the active ones.
    let lanes = if job.has(Kind::Baidu) && !job.root_only {
        c.worker_cap(c.policy().initial(job)).clamp(1, 4)
    } else {
        1
    };
    let (work_tx, work_rx) = mpsc::sync_channel::<String>(lanes);
    let work_rx = Mutex::new(work_rx);
    let (tx, rx) = mpsc::sync_channel::<Update>(2);
    let matcher = filters.matcher();
    let mut normalized = String::new();
    let mut match_row = Vec::new();
    thread::scope(|scope| {
        for _ in 0..lanes {
            let tx = tx.clone();
            let work_rx = &work_rx;
            scope.spawn(move || {
                c.tune_worker();
                loop {
                    let path = work_rx.lock().unwrap().recv();
                    let Ok(path) = path else { break };
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        c.check().map_err(err)?;
                        c.preview_stage("扫描云端", &path);
                        cl.list_each(&path, c, &mut |rows| {
                            tx.send(Update::Page(rows.to_vec()))
                                .map_err(|_| "预览已停止".to_owned())
                        })
                    }))
                    .unwrap_or_else(|_| Err("网盘目录线程异常退出，请重新核对".into()));
                    if tx.send(Update::Done(path, result)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        // Keep both ends inside this closure so an early return releases
        // blocked receivers and page senders before scope joins the workers.
        let (work_tx, rx) = (work_tx, rx);
        let mut stack = vec![root.to_string()];
        let mut processed_local_parents = HashSet::new();
        let mut active = 0;
        let mut received_rows = false;
        while active != 0 || !stack.is_empty() {
            c.check().map_err(err)?;
            while active < lanes {
                let Some(path) = stack.pop() else { break };
                work_tx.send(path).map_err(|_| "网盘目录线程已停止")?;
                active += 1;
            }
            match rx.recv().map_err(|_| "网盘目录线程已停止")? {
                Update::Page(rows) => {
                    received_rows |= !rows.is_empty();
                    remote_page(
                        all,
                        rows,
                        root,
                        &matcher,
                        &mut normalized,
                        &mut match_row,
                        job,
                        upload,
                        compare,
                        stream,
                        &mut stack,
                        c,
                    )?;
                }
                Update::Done(path, result) => {
                    active -= 1;
                    match result {
                        Err(e)
                            if path == root
                                && !source
                                && !received_rows
                                && (e == crate::native::MISSING
                                    || e.starts_with("百度网盘（-9）")) =>
                        {
                            return Ok(processed_local_parents)
                        }
                        r => r?,
                    }
                    if let (Some(stream), Some(compare)) = (
                        stream.filter(|_| {
                            job.mode == JobMode::TwoWay || upload && job.mode == JobMode::Backup
                        }),
                        compare,
                    ) {
                        let parent_key = if path == root {
                            String::new()
                        } else {
                            path.strip_prefix(root.trim_end_matches('/'))
                                .and_then(|s| s.strip_prefix('/'))
                                .ok_or(STALE)?
                                .to_uppercase()
                        };
                        if let Some(keys) = local_candidates.get(&parent_key) {
                            enqueue_local_files_for_directory(all, keys, job, compare, stream, c)?;
                        }
                        processed_local_parents.insert(parent_key);
                    }
                }
            }
        }
        Ok(processed_local_parents)
    })
}

fn enqueue_local_files_for_directory(
    all: &mut Index,
    keys: &[String],
    job: &Job,
    compare: &Comparison<'_>,
    stream: &StreamQueue,
    c: &Control,
) -> Res<()> {
    for key in keys {
        c.check().map_err(err)?;
        let pair = all.get_mut(key).ok_or(STALE)?;
        if pair.folder
            || pair.local.is_none()
            || (pair.cloud.is_some() && !stream.replace_after_listing)
            || job.skips_lock(&pair.name)
        {
            continue;
        }
        let finding = match pair.finding {
            Some(finding) => finding,
            None => compare.check(pair)?,
        };
        pair.finding = Some(finding);
        if let Finding::Action(action) = finding {
            stream.enqueue(pair.name.clone(), action, pair.clone(), c)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn remote_page(
    all: &mut Index,
    rows: Vec<Entry>,
    root: &str,
    filters: &FilterMatcher,
    normalized: &mut String,
    match_row: &mut Vec<bool>,
    job: &Job,
    upload: bool,
    compare: Option<&Comparison<'_>>,
    stream: Option<&StreamQueue>,
    stack: &mut Vec<String>,
    c: &Control,
) -> Res<()> {
    // Keep only the normalized index key while a page waits for comparison.
    // Cloning the complete Pair here duplicates the path and both endpoint
    // metadata for every candidate, which is especially expensive on large
    // Baidu directories. The authoritative Pair stays in `all` and is read
    // by workers after the page has been merged.
    let mut candidates: Vec<String> = Vec::new();
    // In these modes the comparison needs no file I/O. Doing it inline
    // avoids a second copy and a pool of short-lived workers for each page.
    let metadata_only = job.mode == JobMode::Full
        || !job.verify && (job.mode == JobMode::TwoWay || job.has(Kind::Baidu));
    for entry in rows {
        c.check().map_err(err)?;
        let rel = entry
            .path
            .strip_prefix(root.trim_end_matches('/'))
            .and_then(|s| s.strip_prefix('/'))
            .ok_or(STALE)?;
        if reserved(rel) {
            continue;
        }
        if !entry.is_dir && job.skips_lock(rel) {
            let p = insert(all, rel, false)?;
            c.preview_file("扫描云端", rel, entry.size, "已过滤");
            p.cloud = Some(entry);
            c.scan(1);
            continue;
        }
        if entry.is_dir {
            insert(all, rel, true)?;
            if !filters.excludes_all() {
                stack.push(entry.path)
            }
        } else if filters.allows_with(Path::new(rel), normalized, match_row) {
            let bytes = entry.size;
            c.preview_file("扫描云端", rel, bytes, "待比较");
            let p = insert(all, rel, false)?;
            p.cloud = Some(entry);
            if p.local.is_some() && p.finding.is_none() {
                // Queue replacements only after reading this directory's final page.
                if let Some(cmp) = compare {
                    if metadata_only {
                        p.finding = Some(cmp.check(p)?);
                    } else {
                        candidates.push(p.name.to_uppercase());
                    }
                }
            } else if p.local.is_some() {
                let local = p.local.as_ref().unwrap();
                let action = if p.finding == Some(Finding::Equal) {
                    "初步·一致"
                } else if p.finding == Some(Finding::Conflict) {
                    "初步·待冲突确认"
                } else {
                    "初步·已完成校验"
                };
                c.preview_file("初步比较", &p.name, bytes.max(local.size), action);
            } else {
                let action = match job.mode {
                    JobMode::Mirror if upload => "初步·待镜像保护核对",
                    JobMode::TwoWay => "初步·待反向同步核对",
                    _ if upload => "初步·仅云端，保留",
                    _ => "初步·下载",
                };
                c.preview_file("初步比较", &p.name, bytes, action);
            }
            if p.local.is_none()
                && (job.mode == JobMode::TwoWay || job.mode == JobMode::Backup && !upload)
            {
                if let (Some(stream), Some(compare)) = (stream, compare) {
                    let finding = compare.check(p)?;
                    p.finding = Some(finding);
                    if let Finding::Action(action) = finding {
                        stream.enqueue(p.name.clone(), action, p.clone(), c)?;
                    }
                }
            }
            c.scan(1);
        } else {
            c.preview_file("扫描云端", rel, entry.size, "已过滤");
        }
    }
    if let Some(compare) = compare {
        check_candidates(all, candidates, compare, stream)?;
    }
    Ok(())
}

fn check_candidates(
    all: &mut Index,
    candidates: Vec<String>,
    cmp: &Comparison<'_>,
    stream: Option<&StreamQueue>,
) -> Res<()> {
    if candidates.is_empty() {
        return Ok(());
    }
    let limit = cmp
        .ctrl
        .worker_cap(cmp.ctrl.policy().initial(cmp.job))
        .min(cmp.job.ceiling())
        .min(8)
        .max(1);
    let lanes = if stream.is_some() {
        // Keep one account slot available for the directory-list producer while
        // transfer workers consume the bounded stream queue.
        limit
    } else {
        limit.min(candidates.len()).max(1)
    };
    cmp.cl.set_workers(lanes);
    let len = candidates.len().div_ceil(lanes);
    let index: &Index = &*all;
    let results = std::thread::scope(|scope| -> Res<Vec<(String, Finding)>> {
        let mut handles = Vec::new();
        for chunk in candidates.chunks(len) {
            handles.push(scope.spawn(move || {
                cmp.ctrl.tune_worker();
                chunk
                    .iter()
                    .map(|key| {
                        let pair = index.get(key).ok_or(STALE)?;
                        cmp.ctrl.preview_file(
                            "初步比较",
                            &pair.name,
                            pair.local
                                .as_ref()
                                .map_or(0, |v| v.size)
                                .max(pair.cloud.as_ref().map_or(0, |v| v.size)),
                            "初步·正在核验",
                        );
                        Ok((key.clone(), cmp.check(pair)?))
                    })
                    .collect::<Res<Vec<_>>>()
            }));
        }
        let mut results = Vec::with_capacity(candidates.len());
        for handle in handles {
            results.extend(
                handle
                    .join()
                    .map_err(|_| "网盘比较线程异常退出，请重新预览")??,
            );
        }
        Ok(results)
    })?;
    for (key, finding) in results {
        let pair = all.get_mut(&key).ok_or(STALE)?;
        pair.finding = Some(finding);
        if let Some(queue) = stream {
            if let Finding::Action(action) = finding {
                if streamable(pair, action) {
                    queue.enqueue(key, action, pair.clone(), cmp.ctrl)?;
                }
            }
        }
    }
    Ok(())
}
fn lookup(cl: &dyn Drive, path: &str, c: &Control) -> Res<Entry> {
    cl.stat(path, c)
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    Upload,
    Download,
    IsolateLocal,
    IsolateRemote,
}
impl Action {
    fn isolate(self) -> bool {
        matches!(self, Self::IsolateRemote | Self::IsolateLocal)
    }
    fn label(self, replace: bool) -> &'static str {
        match self {
            Self::Upload if replace => "上传并替换",
            Self::Download if replace => "下载并替换",
            Self::Upload => "上传",
            Self::Download => "下载",
            Self::IsolateLocal => "隔离本地",
            Self::IsolateRemote => "隔离云端",
        }
    }
}
pub struct Plan {
    kind: Kind,
    contract: String,
    listed_dirs: HashSet<String>,
    retry: Option<Vec<String>>,
    root: PathBuf,
    remote: String,
    upload: bool,
    files: Index,
    account: u64,
    actions: Vec<(String, Action)>,
    /// Successful transfers submitted while the remote listing was in flight.
    streamed: Vec<(String, Action)>,
    pub streamed_bytes: u64,
    streamed_targets: BTreeMap<String, StreamTarget>,
    pub conflicts: Vec<String>,
    pub bytes: u64,
    pub overwrites: usize,
    pub isolates: usize,
    pub empty_skipped: usize,
    pub locks_skipped: usize,
    pub protected: usize,
    pub cache_hits: usize,
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    fn local(size: u64) -> Local {
        Local {
            size,
            time: UNIX_EPOCH,
        }
    }

    fn entry(size: u64, id: u64) -> Entry {
        Entry {
            path: "/app/file.bin".into(),
            is_dir: false,
            size,
            modified: 1,
            id,
            md5: String::new(),
        }
    }

    #[test]
    fn streaming_never_bypasses_replacement_confirmation() {
        let new_upload = Pair {
            local: Some(local(12)),
            ..Default::default()
        };
        let new_download = Pair {
            cloud: Some(entry(12, 1)),
            ..Default::default()
        };
        let replacement = Pair {
            local: Some(local(12)),
            cloud: Some(entry(12, 1)),
            ..Default::default()
        };
        assert!(streamable(&new_upload, Action::Upload));
        assert!(streamable(&new_download, Action::Download));
        assert!(!streamable(&replacement, Action::Upload));
        assert!(!streamable(&replacement, Action::Download));
    }

    #[test]
    fn streamed_target_recheck_rejects_replacement_or_deletion() {
        let uploaded = Pair {
            cloud: Some(entry(12, 1)),
            ..Default::default()
        };
        assert!(streamed_target_matches(
            Action::Upload,
            Some(&StreamTarget::Upload(entry(12, 1))),
            &uploaded,
        ));
        assert!(!streamed_target_matches(
            Action::Upload,
            Some(&StreamTarget::Upload(entry(12, 1))),
            &Pair {
                cloud: Some(entry(12, 2)),
                ..Default::default()
            },
        ));
        assert!(!streamed_target_matches(
            Action::Download,
            Some(&StreamTarget::Download(local(12))),
            &Pair::default(),
        ));
    }

    #[test]
    fn unresolved_two_way_pair_cannot_fall_back_to_the_configured_source() {
        let pair = Pair {
            local: Some(local(12)),
            cloud: Some(entry(12, 1)),
            ..Default::default()
        };
        assert!(decision(&pair, JobMode::TwoWay, true, false).is_err());
        assert_eq!(decision(&pair, JobMode::TwoWay, true, true), Ok(None));
    }
}
// Group failed paths by parent so one listing covers sibling files. Never
// infer that an inaccessible directory is empty, or recurse into other trees.
fn retry_files(
    cl: &dyn Drive,
    root: &Path,
    remote: &str,
    j: &Job,
    names: &[String],
    filters: &FilterMatcher,
    c: &Control,
) -> Res<Index> {
    let mut pairs = Index::new();
    let mut parents = std::collections::BTreeSet::new();
    if names.is_empty() || !crate::engine::can_retry(j) || !j.has(Kind::Baidu) {
        return Err("当前任务不能单独重试，请重新预览".into());
    }
    c.preview_stage("扫描本地", "只核对上次失败的文件");
    let mut normalized = String::new();
    let mut match_row = Vec::new();
    for name in names {
        c.check().map_err(err)?;
        if !crate::retry::valid_path(name)
            || j.skips_lock(name)
            || !filters.allows_with(Path::new(name), &mut normalized, &mut match_row)
        {
            return Err("重试文件超出当前任务范围，请重新预览".into());
        }
        let p = insert(&mut pairs, name, false)?;
        let path = paths::root(&root.join(name)).map_err(err)?;
        if !path.starts_with(root) {
            return Err(STALE.into());
        }
        if let Some(meta) = paths::metadata(&path).map_err(err)? {
            p.local = Some(Local::from(&meta)?);
            c.scan(1);
            c.preview_file("扫描本地", name, meta.len(), "待云端清单");
        }
        parents.insert(name.rsplit_once('/').map_or("", |(parent, _)| parent));
    }
    let base = remote.trim_end_matches('/');
    for parent in parents {
        c.check().map_err(err)?;
        let dir = if parent.is_empty() {
            remote.to_owned()
        } else {
            format!("{base}/{parent}")
        };
        c.preview_stage("扫描云端", &dir);
        let mut received_page = false;
        let result = cl.list_each(&dir, c, &mut |rows| {
            received_page = true;
            for row in rows {
                c.check().map_err(err)?;
                let rel = row
                    .path
                    .strip_prefix(base)
                    .and_then(|s| s.strip_prefix('/'))
                    .ok_or(STALE)?;
                let Some(p) = pairs.get_mut(&rel.to_uppercase()) else {
                    continue;
                };
                if p.name != rel || row.is_dir || p.cloud.is_some() {
                    return Err(format!(
                        "{rel} · 云端存在同名文件夹、重复文件或大小写冲突，请完整预览"
                    ));
                }
                p.cloud = Some(row.clone());
                c.scan(1);
                c.preview_file("扫描云端", rel, row.size, "待比较");
            }
            Ok(())
        });
        if let Err(e) = result {
            // A disappearing directory after page one is an incomplete scan.
            if received_page || !e.starts_with("百度网盘（-9）") {
                return Err(e);
            }
        }
    }
    pairs.retain(|_, pair| pair.local.is_some() || pair.cloud.is_some());
    Ok(pairs)
}

#[allow(clippy::too_many_arguments)]
fn scan(
    dir: &Path,
    cl: &dyn Drive,
    kind: Kind,
    j: &Job,
    c: &Control,
    stream_compare: bool,
    stream: Option<&StreamQueue>,
    retry: Option<&[String]>,
) -> Res<Plan> {
    if !j.has(kind) || j.source.kind == kind && j.target.kind == kind {
        return Err("原生网盘任务需要一个本机路径和一个云端路径".into());
    }
    let upload = j.target.kind == kind;
    let (local, remote) = if upload {
        (&j.source, &j.target)
    } else {
        (&j.target, &j.source)
    };
    let mut path = paths::root(Path::new(&local.path)).map_err(err)?;
    let mut folder = remote.path.trim_end_matches('/').to_owned();
    if folder.is_empty() {
        folder = "/".to_owned()
    }
    if upload || j.mode == JobMode::TwoWay {
        cl.validate_writable(&folder)?;
    }
    let mut all = Index::new();
    let filters = FilterRules::from_text(&j.include, &j.excludes());
    let matcher = filters.matcher();
    let single = if upload {
        paths::metadata(&path)
            .map_err(err)?
            .ok_or("找不到源文件夹或文件")?
            .is_file()
    } else {
        remote.file
    };
    let mut account = None;
    let mut cache_hits = 0;
    if let Some(names) = retry {
        if single || stream.is_some() {
            return Err("任务路径已变更，请重新预览".into());
        }
        all = retry_files(cl, &path, &folder, j, names, &matcher, c)?;
    } else if single {
        if matches!(j.mode, JobMode::Mirror | JobMode::TwoWay) {
            return Err("单文件仅适用增量或完整备份".into());
        }
        let (name, cloud) = if upload {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("无效文件名")?
                .to_owned();
            path.pop();
            let cloud = match cl.list(&folder, c) {
                Ok(v) => v.into_iter().find(|e| {
                    e.path
                        .rsplit('/')
                        .next()
                        .is_some_and(|x| x.to_uppercase() == name.to_uppercase())
                }),
                Err(e) if e == crate::native::MISSING || e.starts_with("百度网盘（-9）") => {
                    None
                }
                Err(e) => return Err(e),
            };
            if cloud
                .as_ref()
                .is_some_and(|e| e.is_dir || !e.path.ends_with(&format!("/{name}")))
            {
                return Err("云盘存在大小写冲突或同名文件夹".into());
            }
            (name, cloud)
        } else {
            let entry = lookup(cl, &folder, c)?;
            let (parent, name) = folder.rsplit_once('/').ok_or(STALE)?;
            let name = name.to_owned();
            folder = parent.to_owned();
            (name, Some(entry))
        };
        if !matcher.allows(Path::new(&name)) {
            return Err("所选文件被过滤规则排除".into());
        }
        let item = insert(&mut all, &name, false)?;
        let p = paths::root(&path.join(&name)).map_err(err)?;
        item.local = paths::metadata(&p)
            .map_err(err)?
            .as_ref()
            .map(Local::from)
            .transpose()?;
        item.cloud = cloud;
        c.scan(1);
        c.preview_file(
            if upload {
                "扫描本地"
            } else {
                "扫描云端"
            },
            &name,
            item.local
                .as_ref()
                .map_or_else(|| item.cloud.as_ref().map_or(0, |v| v.size), |v| v.size),
            if upload { "待校验" } else { "待校验" },
        );
    } else {
        local_tree(&mut all, &path, upload, &filters, j, c)?;
        let id = cl.account_id(c)?;
        account = Some(id);
        let cmp = stream_compare.then(|| Comparison {
            cl,
            ctrl: c,
            job: j,
            root: &path,
            upload,
            protect: false,
            cache: (kind == Kind::Baidu && j.mode == JobMode::TwoWay && j.verify)
                .then(|| cl.baidu_client())
                .flatten()
                .map(|client| verified::Cache::open(dir, id, client)),
        });
        let local_candidates = if stream.is_some()
            && (j.mode == JobMode::TwoWay || upload && j.mode == JobMode::Backup)
        {
            let mut by_parent = BTreeMap::<String, Vec<String>>::new();
            for (key, pair) in &all {
                if !pair.folder && pair.local.is_some() && pair.cloud.is_none() {
                    let parent = key.rsplit_once('/').map_or("", |(parent, _)| parent);
                    if let Some(files) = by_parent.get_mut(parent) {
                        files.push(key.clone());
                    } else {
                        by_parent.insert(parent.to_owned(), vec![key.clone()]);
                    }
                }
            }
            by_parent
        } else {
            BTreeMap::new()
        };
        let processed_local_parents = remote_tree(
            &mut all,
            cl,
            &folder,
            !upload,
            &filters,
            j,
            upload,
            cmp.as_ref(),
            stream,
            &local_candidates,
            c,
        )?;
        if let (Some(stream), Some(compare)) = (
            stream.filter(|_| j.mode == JobMode::TwoWay || upload && j.mode == JobMode::Backup),
            cmp.as_ref(),
        ) {
            // Remote traversal does not enter local-only directories. At this
            // point the complete remote inventory proves these source files absent.
            for (parent, keys) in &local_candidates {
                if !processed_local_parents.contains(parent) {
                    enqueue_local_files_for_directory(&mut all, keys, j, compare, stream, c)?;
                }
            }
        }
        cache_hits = cmp
            .as_ref()
            .and_then(|cmp| cmp.cache.as_ref())
            .map_or(0, |cache| cache.hits());
    }
    if j.mode == JobMode::Mirror
        && !all.values().any(|p| {
            if upload {
                p.local.is_some()
            } else {
                p.cloud.is_some()
            }
        })
    {
        return Err("源目录为空或已被全部过滤，拒绝镜像".into());
    }
    // Drop the entire pair on both sides, including during execution rechecks.
    // A lock appearing/disappearing cannot become an upload or orphan.
    let mut locks_skipped = 0;
    if kind == Kind::Baidu && j.ignore_locks {
        all.retain(|_, p| {
            if p.folder || !j.skips_lock(&p.name) {
                return true;
            }
            locks_skipped += 1;
            c.preview_file(
                COMPARE,
                &p.name,
                p.local
                    .as_ref()
                    .map_or_else(|| p.cloud.as_ref().map_or(0, |v| v.size), |v| v.size),
                LOCK,
            );
            false
        });
    }
    Ok(Plan {
        kind,
        contract: transfer_contract(j),
        listed_dirs: if stream_compare && j.mode != JobMode::Mirror {
            cl.baidu_client()
                .map(Client::listed_dirs)
                .transpose()?
                .unwrap_or_default()
        } else {
            HashSet::new()
        },
        retry: retry.map(<[String]>::to_vec),
        root: path,
        remote: folder,
        upload,
        account: match account {
            Some(id) => id,
            None => cl.account_id(c)?,
        },
        files: all,
        actions: vec![],
        streamed: vec![],
        streamed_bytes: 0,
        streamed_targets: BTreeMap::new(),
        conflicts: vec![],
        bytes: 0,
        overwrites: 0,
        isolates: 0,
        empty_skipped: 0,
        locks_skipped,
        protected: 0,
        cache_hits,
    })
}
fn decision(p: &Pair, mode: JobMode, upload: bool, equal: bool) -> Result<Option<Action>, ()> {
    use Action::*;
    let (left, right) = if upload {
        (p.local.is_some(), p.cloud.is_some())
    } else {
        (p.cloud.is_some(), p.local.is_some())
    };
    let forward = if upload { Upload } else { Download };
    Ok(match (left, right) {
        (true, true) if mode != JobMode::Full && equal => None,
        (true, true) if mode == JobMode::TwoWay => return Err(()),
        (true, _) => Some(forward),
        (_, true) if mode == JobMode::Mirror => {
            Some(if upload { IsolateRemote } else { IsolateLocal })
        }
        (_, true) if mode == JobMode::TwoWay => Some(if upload { Download } else { Upload }),
        _ => None,
    })
}
struct Comparison<'a> {
    cl: &'a dyn Drive,
    job: &'a Job,
    ctrl: &'a Control,
    root: &'a Path,
    upload: bool,
    cache: Option<verified::Cache<'a>>,
    protect: bool,
}

impl Comparison<'_> {
    fn check(&self, p: &Pair) -> Res<Finding> {
        let c = self.ctrl;
        let j = self.job;
        c.check().map_err(err)?;
        let bytes = p
            .local
            .as_ref()
            .map_or_else(|| p.cloud.as_ref().map_or(0, |v| v.size), |v| v.size);
        let uploadable = self.upload || j.mode == JobMode::TwoWay;
        let empty = p.local.as_ref().is_some_and(|l| l.size == 0);
        // Keep unsupported files paired. Never turn an empty local placeholder
        // into an upload, a reverse overwrite or a remote orphan.
        if empty
            && uploadable
            && (j.has(Kind::Baidu)
                || (self.upload
                    && j.skip_empty
                    && matches!(j.mode, JobMode::Backup | JobMode::Full)))
        {
            c.preview_file(COMPARE, &p.name, 0, EMPTY);
            return Ok(Finding::Empty);
        }
        let both = replaces(p);
        // insert validates each Windows path component. The local inventory
        // already rejected reparse points. Avoid canonicalizing every absent
        // file and its ancestors again for a read-only comparison. Plan::one
        // still checks the live path and prior state before every write.
        if j.mode == JobMode::Mirror && p.cloud.is_some() && !both {
            paths::root(&self.root.join(&p.name)).map_err(err)?;
        }
        let timestamp_order = match (&p.local, &p.cloud) {
            (Some(local), Some(remote)) if remote.modified > 0 => local
                .time
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|duration| duration.as_secs().cmp(&remote.modified)),
            _ => None,
        };
        let timestamp_equal = timestamp_order == Some(Ordering::Equal);
        let equal = match (&p.local, &p.cloud) {
            // Only a tie can require content verification. Missing times stay unresolved.
            _ if j.mode == JobMode::TwoWay && (!j.verify || !timestamp_equal) => timestamp_equal,
            (Some(l), Some(r)) if l.size == r.size && j.mode != JobMode::Full => {
                if j.verify || !j.has(Kind::Baidu) && !timestamp_equal && r.md5.len() == 40 {
                    c.preview_stage(COMPARE, &p.name);
                    c.current(&p.name);
                    let local =
                        paths::checked_path(self.root, Path::new(&p.name), false).map_err(err)?;
                    match &self.cache {
                        Some(cache) => cache.compare(r, &local, j.verify, c)?,
                        None => self.cl.compare(r, &local, c)?,
                    }
                } else {
                    timestamp_equal
                }
            }
            _ => false,
        };
        let selected = if j.mode == JobMode::TwoWay && both && !equal {
            match timestamp_order {
                Some(Ordering::Greater) => Ok(Some(Action::Upload)),
                Some(Ordering::Less) => Ok(Some(Action::Download)),
                Some(Ordering::Equal) | None => Err(()),
            }
        } else {
            decision(p, j.mode, self.upload, equal)
        };
        let (finding, label) = match selected {
            Ok(Some(a)) if a.isolate() && self.protect => (Finding::Protected, PROTECTED),
            Ok(Some(a)) => {
                if a == Action::Upload {
                    self.cl.validate_size(p.local.as_ref().unwrap().size)?;
                }
                (Finding::Action(a), a.label(both))
            }
            Err(()) => (Finding::Conflict, "冲突"),
            Ok(None) if both => (Finding::Equal, "一致"),
            Ok(None) => (Finding::Extra, "仅目标端"),
        };
        if self.job.mode == JobMode::Mirror
            && !self.protect
            && matches!(finding, Finding::Action(action) if action.isolate())
        {
            c.preview_file("初步比较", &p.name, bytes, "初步·待镜像保护核对");
        } else {
            c.preview_file(COMPARE, &p.name, bytes, label);
        }
        Ok(finding)
    }
}

pub fn preview(dir: &Path, j: &Job, c: &Control) -> Res<Plan> {
    let kind = if j.target.kind.native() {
        j.target.kind
    } else {
        j.source.kind
    };
    c.preview_stage("核对账号", kind.label());
    Vault::with_drive(dir, kind, c, |cl| {
        preview_with_drive(dir, j, c, cl, None, None)
    })
}

pub(crate) fn preview_retry(dir: &Path, j: &Job, names: &[String], c: &Control) -> Res<Plan> {
    Vault::with_drive(dir, Kind::Baidu, c, |cl| {
        preview_with_drive(dir, j, c, cl, None, Some(names))
    })
}

fn preview_with_drive(
    dir: &Path,
    j: &Job,
    c: &Control,
    cl: &dyn Drive,
    stream: Option<&StreamQueue>,
    retry: Option<&[String]>,
) -> Res<Plan> {
    let kind = if j.target.kind.native() {
        j.target.kind
    } else {
        j.source.kind
    };
    let mut plan = scan(dir, cl, kind, j, c, true, stream, retry)?;
    c.preview_stage(COMPARE, "正在按相对路径比较");
    // Even a directory containing only empty files must not empty a mirror.
    let protect = j.mode == JobMode::Mirror
        && !plan.files.values().any(|p| {
            if plan.upload {
                p.local
                    .as_ref()
                    .is_some_and(|v| kind != Kind::Baidu || v.size > 0)
            } else {
                p.cloud.is_some()
            }
        });
    // Most pairs were decided while their page was in flight. Only borrow
    // outstanding entries here, avoiding an extra full-size row table.
    let mut rows: Vec<_> = plan
        .files
        .values_mut()
        .filter(|p| !p.folder && p.finding.is_none())
        .collect();
    let needs_cache = kind == Kind::Baidu
        && j.mode == JobMode::TwoWay
        && j.verify
        && rows.iter().any(|p| {
            matches!((&p.local, &p.cloud), (Some(l), Some(r)) if l.size == r.size && l.size > 0)
        });
    let limit = c
        .worker_cap(c.policy().initial(j))
        .min(j.ceiling())
        .min(8)
        .max(1);
    let lanes = limit.min(rows.len()).max(1);
    // Active stream workers share this quota, even with no comparisons left.
    cl.set_workers(if stream.is_some() { limit } else { lanes });
    let cmp = Comparison {
        cl,
        ctrl: c,
        job: j,
        root: &plan.root,
        upload: plan.upload,
        protect,
        cache: needs_cache
            .then(|| cl.baidu_client())
            .flatten()
            .map(|client| verified::Cache::open(dir, plan.account, client)),
    };
    let stopped = std::sync::atomic::AtomicBool::new(false);
    let run = |items: &mut [&mut Pair]| -> Res<()> {
        for p in items {
            if stopped.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let finding = cmp.check(p).map_err(|e| {
                stopped.store(true, std::sync::atomic::Ordering::Relaxed);
                format!("{} · {e}", p.name)
            })?;
            p.finding = Some(finding);
        }
        Ok(())
    };
    if lanes == 1 {
        run(&mut rows)?;
    } else {
        // Fixed disjoint slices keep plan ordering deterministic without a
        // channel or a task per file. All workers share the account quota.
        std::thread::scope(|scope| -> Res<()> {
            let mut handles = vec![];
            let len = rows.len().div_ceil(lanes);
            for chunk in rows.chunks_mut(len) {
                let work = &run;
                handles.push(scope.spawn(move || {
                    c.tune_worker();
                    work(chunk)
                }));
            }
            for h in handles {
                h.join().map_err(|_| "网盘比较线程异常退出，请重新预览")??;
            }
            Ok(())
        })?;
    }
    plan.cache_hits += cmp.cache.as_ref().map_or(0, |cache| cache.hits());
    drop(cmp);
    drop(rows);
    for (k, p) in &mut plan.files {
        c.check().map_err(err)?;
        if p.folder {
            continue;
        }
        let result = p.finding.take().ok_or(STALE)?;
        match result {
            Finding::Action(a) if protect && a.isolate() => plan.protected += 1,
            Finding::Empty => plan.empty_skipped += 1,
            Finding::Protected => plan.protected += 1,
            Finding::Conflict => plan.conflicts.push(p.name.clone()),
            Finding::Action(a) => {
                plan.bytes += size(p, a);
                plan.isolates += a.isolate() as usize;
                plan.overwrites += replaces(p) as usize;
                plan.actions.push((k.clone(), a));
            }
            _ => {}
        }
    }
    Ok(plan)
}

pub fn preview_and_stream_new_files(dir: &Path, j: &Job, c: &Control) -> Res<Plan> {
    if !j.source.kind.native() && !j.target.kind.native()
        || !matches!(j.mode, JobMode::Backup | JobMode::TwoWay)
        || j.verify
    {
        return preview(dir, j, c);
    }
    let kind = if j.target.kind.native() {
        j.target.kind
    } else {
        j.source.kind
    };
    c.preview_stage("核对账号", kind.label());
    Vault::with_drive(dir, kind, c, |cl| {
        validate_stream_shape(j, kind)?;
        let upload = j.target.kind == kind;
        let (local, remote) = if upload {
            (&j.source, &j.target)
        } else {
            (&j.target, &j.source)
        };
        let root = paths::root(Path::new(&local.path)).map_err(err)?;
        if paths::metadata(&root)
            .map_err(err)?
            .is_some_and(|meta| meta.is_file())
        {
            return preview_with_drive(dir, j, c, cl, None, None);
        }
        let remote_root = if remote.path.trim_end_matches('/').is_empty() {
            "/".to_owned()
        } else {
            remote.path.trim_end_matches('/').to_owned()
        };
        let account = cl.account_id(c)?;
        let lanes = c
            .worker_cap(c.policy().initial(j))
            .min(j.ceiling())
            .min(8)
            .max(1);
        cl.set_workers(lanes);
        let state = dir.join("parts").join(account.to_string());
        let base = Plan {
            kind,
            contract: transfer_contract(j),
            listed_dirs: HashSet::new(),
            retry: None,
            root,
            remote: remote_root,
            upload,
            files: Index::new(),
            account,
            actions: vec![],
            streamed: vec![],
            streamed_bytes: 0,
            streamed_targets: BTreeMap::new(),
            conflicts: vec![],
            bytes: 0,
            overwrites: 0,
            isolates: 0,
            empty_skipped: 0,
            locks_skipped: 0,
            protected: 0,
            cache_hits: 0,
        };
        let (tx, rx) = mpsc::sync_channel::<StreamItem>(STREAM_QUEUE_CAPACITY);
        let stream = StreamQueue::new(tx, kind == Kind::Baidu && j.mode == JobMode::TwoWay);
        let receiver = Arc::new(Mutex::new(rx));
        std::thread::scope(|scope| -> Res<Plan> {
            let mut workers = Vec::with_capacity(lanes);
            let stream = &stream;
            let state = &state;
            for _ in 0..lanes {
                let receiver = receiver.clone();
                let base = &base;
                workers.push(scope.spawn(move || {
                    c.tune_worker();
                    loop {
                        let next = receiver.lock().unwrap().recv();
                        let Ok((key, action, pair)) = next else { break };
                        let bytes = size(&pair, action);
                        c.begin_action(&pair.name, bytes, action.label(replaces(&pair)));
                        match base.one(cl, action, &pair, now_stamp(), &state, false, c) {
                            Ok(()) => {
                                let target = match action {
                                    // Baidu already checked the final ID/size at commit
                                    // or the staged download before publishing.
                                    _ if kind == Kind::Baidu => StreamTarget::Unknown,
                                    Action::Upload => match lookup(
                                        cl,
                                        &format!(
                                            "{}/{}",
                                            base.remote.trim_end_matches('/'),
                                            pair.name
                                        ),
                                        c,
                                    ) {
                                        Ok(entry) => StreamTarget::Upload(entry),
                                        Err(error) => {
                                            c.fail(format!(
                                                "上传已完成，但无法读取目标版本：{error}"
                                            ));
                                            stream.errors.lock().unwrap().push(format!(
                                                "{}：上传后无法确认云端版本",
                                                pair.name
                                            ));
                                            continue;
                                        }
                                    },
                                    Action::Download => {
                                        match paths::metadata(&base.root.join(&pair.name))
                                            .map_err(err)
                                            .and_then(|metadata| {
                                                metadata
                                                    .as_ref()
                                                    .map(Local::from)
                                                    .transpose()
                                                    .map_err(err)
                                            }) {
                                            Ok(Some(local)) => StreamTarget::Download(local),
                                            Ok(None) => {
                                                c.fail("下载已完成，但目标文件无法确认".into());
                                                stream.errors.lock().unwrap().push(format!(
                                                    "{}：下载后无法确认本地文件",
                                                    pair.name
                                                ));
                                                continue;
                                            }
                                            Err(error) => {
                                                c.fail(format!(
                                                    "下载已完成，但无法读取目标文件：{error}"
                                                ));
                                                stream.errors.lock().unwrap().push(format!(
                                                    "{}：下载后无法确认本地文件",
                                                    pair.name
                                                ));
                                                continue;
                                            }
                                        }
                                    }
                                    _ => StreamTarget::Unknown,
                                };
                                c.done();
                                stream
                                    .completed
                                    .lock()
                                    .unwrap()
                                    .push((key, action, bytes, target));
                            }
                            Err(error) => {
                                c.clear_current();
                                c.record_activity(
                                    &pair.name,
                                    bytes,
                                    action.label(replaces(&pair)),
                                    "待重试",
                                    Some(&error),
                                );
                            }
                        }
                    }
                }));
            }
            let result = preview_with_drive(dir, j, c, cl, Some(&stream), None);
            stream.close();
            for worker in workers {
                worker
                    .join()
                    .map_err(|_| "网盘传输线程异常退出，请检查文件和连接")?;
            }
            let completed = stream.completed.lock().unwrap().clone();
            let stream_errors = stream.errors.lock().unwrap().clone();
            if !stream_errors.is_empty() {
                let completed_bytes = completed.iter().map(|(_, _, bytes, _)| *bytes).sum();
                return Err(format!(
                    "{}（已完成 {} 个流式传输，{}）",
                    stream_errors.join("；"),
                    completed.len(),
                    crate::core::format_bytes(completed_bytes),
                ));
            }
            match result {
                Ok(mut plan) => {
                    let completed_keys: HashSet<_> =
                        completed.iter().map(|(key, _, _, _)| key.clone()).collect();
                    plan.streamed = completed
                        .iter()
                        .map(|(key, action, _, _)| (key.clone(), *action))
                        .collect();
                    plan.streamed_bytes = completed.iter().map(|(_, _, bytes, _)| *bytes).sum();
                    plan.streamed_targets = completed
                        .iter()
                        .map(|(key, _, _, target)| (key.clone(), target.clone()))
                        .collect();
                    plan.actions
                        .retain(|(key, _)| !completed_keys.contains(key));
                    Ok(plan)
                }
                Err(error) if !completed.is_empty() => Err(format!(
                    "{error}（检查中已完成 {} 个文件、{}）",
                    completed.len(),
                    crate::core::format_bytes(
                        completed.iter().map(|(_, _, bytes, _)| *bytes).sum(),
                    )
                )),
                Err(error) => Err(error),
            }
        })
    })
}

fn validate_stream_shape(j: &Job, kind: Kind) -> Res<()> {
    if !j.has(kind) || j.source.kind == kind && j.target.kind == kind {
        return Err("原生网盘任务需要一个本机路径和一个云端路径".into());
    }
    Ok(())
}
fn replaces(p: &Pair) -> bool {
    p.local.is_some() && p.cloud.is_some()
}
fn size(p: &Pair, a: Action) -> u64 {
    match a {
        Action::Upload => p.local.as_ref().unwrap().size,
        Action::Download => p.cloud.as_ref().unwrap().size,
        _ => 0,
    }
}
impl Plan {
    pub(crate) fn is_retry(&self) -> bool {
        self.retry.is_some()
    }
    pub(crate) fn streamed_count(&self) -> usize {
        self.streamed.len()
    }
    pub fn summary(&self) -> String {
        let mut counts = Vec::new();
        for (label, n) in [
            ("排除锁文件", self.locks_skipped),
            ("不支持空文件", self.empty_skipped),
            ("保护目标", self.protected),
            ("复用校验", self.cache_hits),
        ] {
            if n > 0 {
                counts.push(format!("{label} {n}"));
            }
        }
        counts.join("  ·  ")
    }
    pub fn len(&self) -> usize {
        self.streamed.len() + self.actions.len()
    }
    pub fn row(&self, i: usize) -> (&str, &str, u64) {
        let (key, a) = if let Some(row) = self.streamed.get(i) {
            row
        } else {
            &self.actions[i - self.streamed.len()]
        };
        let p = &self.files[key];
        (a.label(replaces(p)), &p.name, size(p, *a))
    }
    pub fn resolve(&mut self, i: usize, forward: bool) {
        let key = self.conflicts.swap_remove(i).to_uppercase();
        let p = &self.files[&key];
        let op = if self.upload == forward {
            Action::Upload
        } else {
            Action::Download
        };
        self.overwrites += 1;
        self.bytes += size(p, op);
        self.actions.push((key, op))
    }
    fn one(
        &self,
        cl: &dyn Drive,
        op: Action,
        p: &Pair,
        stamp: u128,
        state: &Path,
        verify: bool,
        c: &Control,
    ) -> Res<()> {
        c.check().map_err(err)?;
        let remote = format!("{}/{}", self.remote.trim_end_matches('/'), p.name);
        let local = if op == Action::IsolateRemote {
            let path = paths::root(&self.root.join(&p.name)).map_err(err)?;
            if !path.starts_with(&self.root) {
                return Err(STALE.into());
            }
            path
        } else {
            paths::checked_path(&self.root, Path::new(&p.name), op == Action::Download)
                .map_err(err)?
        };
        if paths::metadata(&local)
            .map_err(err)?
            .as_ref()
            .map(Local::from)
            .transpose()?
            != p.local
        {
            return Err(STALE.into());
        }
        let previous = format!(".FileFlowTrash/{stamp}/{}", p.name);
        match op {
            Action::Upload | Action::IsolateRemote => {
                let mut input = local.as_path();
                let snapshot_path;
                let source_handle = if op == Action::Upload {
                    cl.validate_size(p.local.as_ref().unwrap().size)?;
                    let file = match paths::open_source(&local, c) {
                        Err(e) if crate::control::locked(&e) => {
                            snapshot_path = c.locked_source(&p.name)?;
                            input = &snapshot_path;
                            paths::open_source(input, c).map_err(crate::control::file_error)?
                        }
                        result => result.map_err(crate::control::file_error)?,
                    };
                    if Local::from(&file.metadata().map_err(err)?)? != *p.local.as_ref().unwrap() {
                        return Err(STALE.into());
                    }
                    Some(file)
                } else {
                    None
                };
                let old = format!("{}/{previous}", self.remote.trim_end_matches('/'));
                if let Some(before) = &p.cloud {
                    if &lookup(cl, &remote, c)? != before {
                        return Err(STALE.into());
                    }
                    let parent = old.rsplit_once('/').map(|x| x.0).unwrap_or("/");
                    cl.ensure_dir(parent, c)?;
                    cl.move_file(&remote, &old, c)?;
                }
                if op.isolate() {
                    return Ok(());
                }
                let upload = (|| {
                    let file = source_handle.as_ref().ok_or(STALE)?;
                    if Local::from(&file.metadata().map_err(err)?)?
                        != *p.local.as_ref().ok_or(STALE)?
                    {
                        return Err(STALE.to_owned());
                    }
                    cl.upload(input, &remote, state, c)
                })();
                if let Err(e) = upload {
                    if p.cloud.is_some()
                        && cl.move_file(&old, &remote, &Control::default()).is_err()
                    {
                        return Err(format!("{e}，旧文件保留在云端 {previous}"));
                    }
                    return Err(e);
                }
                if verify && !cl.compare(&lookup(cl, &remote, c)?, input, c)? {
                    return Err("上传后回读校验失败，请检查云端文件和版本区".into());
                }
            }
            Action::Download | Action::IsolateLocal => {
                if op == Action::Download {
                    if let Some(client) = cl.baidu_client() {
                        // The fs_id metadata query obtains the link and verifies
                        // the entry together. Do not send a second path-based POST.
                        let before = p.cloud.as_ref().ok_or(STALE)?;
                        if before.path != remote {
                            return Err(STALE.into());
                        }
                        if let Some(original) = &p.local {
                            let archive =
                                paths::checked_path(&self.root, Path::new(&previous), true)
                                    .map_err(err)?;
                            return client.download_to(
                                before,
                                &local,
                                c,
                                Some((&archive, original.size, original.time)),
                            );
                        }
                        return client.download(before, &local, c);
                    }
                }
                if let Some(before) = &p.cloud {
                    // A fresh stat immediately before download avoids publishing a stale cloud
                    // object if a remote user replaced it after the plan's full rescan.
                    if lookup(cl, &remote, c)? != *before {
                        return Err(STALE.into());
                    }
                }
                let mut old = None;
                if p.local.is_some() {
                    let dest =
                        paths::checked_path(&self.root, Path::new(&previous), true).map_err(err)?;
                    paths::publish(&local, &dest).map_err(crate::control::file_error)?;
                    old = Some(dest);
                }
                if op.isolate() {
                    return Ok(());
                }
                if let Err(e) = cl.download(p.cloud.as_ref().unwrap(), &local, c) {
                    if let Some(old) = old {
                        if paths::publish(&old, &local).is_err() {
                            return Err(format!("{e}，旧文件保留在本地 {previous}"));
                        }
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }
    pub fn execute(&self, dir: &Path, j: &Job, c: &Control) -> Res<()> {
        if !self.conflicts.is_empty() {
            return Err("请先解决冲突".into());
        }
        let targeted = self.kind == Kind::Baidu && j.mode != JobMode::Mirror;
        if targeted && self.contract != transfer_contract(j) {
            return Err("任务配置已变化，请重新核对".into());
        }
        if targeted && self.actions.is_empty() && !self.streamed.is_empty() {
            return c.check().map_err(err);
        }
        Vault::with_drive(dir, self.kind, c, |cl| {
            cl.set_workers(c.worker_cap(j.ceiling()));
            if targeted {
                // Reuse the read-only plan. Each mutation rechecks its exact
                // local path and remote version at the point of use in one().
                // A new remote upload uses rtype=0 (no overwrite).
                if cl.account_id(c)? != self.account {
                    return Err("百度账号已变化，请重新核对".into());
                }
                let local = if self.upload { &j.source } else { &j.target };
                let actual = paths::root(Path::new(&local.path)).map_err(err)?;
                if actual != self.root
                    && !(self.upload
                        && actual.parent() == Some(&self.root)
                        && self.files.len() == 1
                        && self
                            .files
                            .values()
                            .any(|p| self.root.join(&p.name) == actual))
                {
                    return Err(STALE.into());
                }
                if self.upload || j.mode == JobMode::TwoWay {
                    cl.validate_writable(&self.remote)?;
                }
                if let Some(client) = cl.baidu_client() {
                    client.reuse_listed_dirs(&self.listed_dirs)?;
                }
            } else {
                let mut check = scan(dir, cl, self.kind, j, c, false, None, self.retry.as_deref())?;
                for (key, action) in &self.streamed {
                    let pair = check.files.get_mut(key).ok_or(STALE)?;
                    if !streamed_target_matches(*action, self.streamed_targets.get(key), pair) {
                        return Err(STALE.into());
                    }
                    match action {
                        Action::Upload => pair.cloud = None,
                        Action::Download => pair.local = None,
                        _ => return Err(STALE.into()),
                    }
                }
                let mut streamed_upload_parents = HashSet::new();
                for (key, action) in &self.streamed {
                    if *action != Action::Upload {
                        continue;
                    }
                    let mut parent = key.as_str();
                    while let Some((ancestor, _)) = parent.rsplit_once('/') {
                        streamed_upload_parents.insert(ancestor.to_uppercase());
                        parent = ancestor;
                    }
                }
                for key in streamed_upload_parents {
                    if let (Some(before), Some(after)) =
                        (self.files.get(&key), check.files.get_mut(&key))
                    {
                        if before.folder && after.folder {
                            after.cloud = before.cloud.clone();
                        }
                    }
                }
                if check.files != self.files
                    || check.root != self.root
                    || check.account != self.account
                    || check.remote != self.remote
                {
                    return Err(STALE.into());
                }
                drop(check);
            }
            let state = dir.join("parts").join(self.account.to_string());
            let stamp = now_stamp();
            if self.actions.is_empty() {
                return Ok(());
            }
            if self.upload && self.kind != Kind::Baidu {
                cl.ensure_dir(&self.remote, c)?;
                for pair in self.files.values().filter(|pair| pair.folder) {
                    cl.ensure_dir(
                        &format!("{}/{}", self.remote.trim_end_matches('/'), pair.name),
                        c,
                    )?;
                }
            }
            if !self.upload {
                paths::prepare_root(&self.root).map_err(err)?;
            }
            for isolate in [false, true] {
                if isolate && self.isolates == 0 {
                    break;
                }
                if isolate && self.isolates > 0 {
                    let current = scan(dir, cl, self.kind, j, c, false, None, None)?;
                    if current.account != self.account
                        || current.files.iter().any(|(key, p)| {
                            let source = if self.upload {
                                p.local.is_some()
                            } else {
                                p.cloud.is_some()
                            };
                            source && !self.files.contains_key(key)
                        })
                        || self.files.iter().any(|(key, p)| {
                            if self.upload {
                                p.local.as_ref()
                                    != current.files.get(key).and_then(|q| q.local.as_ref())
                            } else {
                                p.cloud.as_ref()
                                    != current.files.get(key).and_then(|q| q.cloud.as_ref())
                            }
                        })
                    {
                        return Err(STALE.into());
                    }
                }
                c.parallel(
                    self.actions.len(),
                    j.ceiling(),
                    || (),
                    |i, _| {
                        let (key, a) = &self.actions[i];
                        if a.isolate() != isolate {
                            return None;
                        }
                        let p = &self.files[key];
                        c.begin_action(
                            &p.name,
                            size(p, *a),
                            a.label(p.local.is_some() && p.cloud.is_some()),
                        );
                        Some(self.one(cl, *a, p, stamp, &state, j.verify, c))
                    },
                )?;
                c.check().map_err(err)?;
                if c.progress().3 > 0 {
                    return Err("云盘任务有失败项，请查看明细并重新预览".into());
                }
            }
            Ok(())
        })
    }
}
