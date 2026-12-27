//! Reviewed, bounded remote transfers. No free-form command or URL is run as an endpoint.
mod accounts;
mod fxp;
mod index;
mod process;
mod roots;
#[cfg(test)]
mod tests;
use crate::{
    core::{now_stamp, paths, FilterMatcher, FilterRules, JobMode},
    Control,
};
pub use accounts::Form;
use serde::Deserialize;
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};
#[cfg(test)]
pub(crate) use tests::engine_fixture;

const STALE: &str = "文件或目录已发生变化，请重新预览";
const NO_DIR: &str = "找不到远端目录，请检查连接和路径";
const INVALID: &str = "路径无效，请使用本机绝对路径或「已建连接名:目录」";
const FWD: &str = "传到目标";
const BACK: &str = "传回源端";
const MOVE: &str = "隔离";
const SCAN: [&str; 2] = ["扫描源目录", "扫描目标目录"];
const COMPARE: &str = "比较差异";
const PROTECTED: &str = "源目录为空或过滤后无文件，已阻止镜像清空目标";
const UNKNOWN: &str = "清单中存在不兼容的文件名、同名文件或目录，请先处理";
const DIR_ERR: &str = "读取目录失败，请检查路径或权限";
const VERIFY_ERR: &str = "逐字节校验失败，请检查网络及文件状态，重新预览后重试";

// Backing stores matter for crypt/compress: both endpoints may be on disk.
// One process handles one transfer direction, or downloads both sides for
// comparison. Remote-to-remote streaming is constrained by both ceilings.
fn bandwidth(ctrl: &Control, from_disk: bool, to_disk: bool, check: bool) -> Option<String> {
    let p = ctrl.policy();
    let rate = match (from_disk, to_disk) {
        (true, true) => p.local_mib,
        _ if check => p.download_mib,
        (true, false) => p.upload_mib,
        (false, true) => p.download_mib,
        (false, false) => match (p.upload_mib, p.download_mib) {
            (0, n) | (n, 0) => n,
            (a, b) => a.min(b),
        },
    };
    (rate > 0).then(|| format!("--bwlimit={rate}Mi"))
}

#[derive(Clone, Debug)]
pub struct Job {
    pub source: String,
    pub target: String,
    pub mode: JobMode,
    pub workers: usize,
    pub verify: bool,
    pub include: String,
    pub exclude: String,
    pub file: bool,
}

pub struct Client {
    exe: process::Bundled,
    config: PathBuf,
    password: String,
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub items: Vec<(String, String, u64)>,
    pub total_bytes: u64,
    pub quarantines: usize,
    pub overwrites: usize,
    pub conflicts: Vec<String>,
    job: Job,
    signature: blake3::Hash,
    single: Option<String>,
    sizes: BTreeMap<String, (u64, u64)>,
}

impl Plan {
    pub fn resolve(&mut self, index: usize, to_target: bool) {
        if index >= self.conflicts.len() {
            return;
        }
        let name = self.conflicts.remove(index);
        let (a, b) = self.sizes[&name];
        self.add(
            if to_target { FWD } else { BACK },
            name,
            if to_target { a } else { b },
            true,
        );
    }
    fn add(&mut self, action: &str, name: String, size: u64, overwrites: bool) {
        self.items.push((action.into(), name, size));
        self.total_bytes = self.total_bytes.saturating_add(size);
        self.quarantines += usize::from(action == MOVE);
        self.overwrites += usize::from(overwrites);
    }
}

fn reserved(s: &str) -> bool {
    s.split('/').any(|p| {
        p.eq_ignore_ascii_case(".FileFlowTrash") || p.eq_ignore_ascii_case(".FileFlowParts")
    })
}
fn safe_name(s: &str) -> bool {
    s.split('/').all(|c| {
        let base = c
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end()
            .to_ascii_uppercase();
        let device = matches!(
            base.as_str(),
            "CON" | "PRN" | "NUL" | "AUX" | "CONIN$" | "CONOUT$"
        ) || ((base.starts_with("COM") || base.starts_with("LPT"))
            && matches!(
                &base[3..],
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            ));
        !device
            && !c.is_empty()
            && !c.ends_with(['.', ' '])
            && !c.chars().any(|ch| ch < ' ' || r#":*?"<>|\"#.contains(ch))
    })
}
fn parse_remote<'a>(s: &'a str, remotes: &[String]) -> Result<(&'a str, &'a str), String> {
    let (name, path) = s.split_once(':').ok_or(INVALID)?;
    if !accounts::valid_name(name) || !remotes.iter().any(|n| n == name) {
        return Err("未找到指定连接，请先添加账号".into());
    }
    let inner = path.trim_matches('/');
    if !inner.is_empty() && !safe_name(inner) {
        return Err(INVALID.into());
    }
    Ok((name, path))
}
fn child(root: &str, name: &str) -> String {
    let sep = if root.ends_with([':', '/', '\\']) {
        ""
    } else {
        "/"
    };
    format!("{root}{sep}{name}")
}
fn manifest(names: &[&str]) -> Vec<u8> {
    let mut input = vec![];
    for name in names {
        input.extend_from_slice(name.as_bytes());
        input.push(b'\n');
    }
    input
}
fn err(e: impl ToString) -> String {
    e.to_string()
}

#[derive(Default)]
struct Pair {
    name: String,
    dir: bool,
    files: [Option<(u64, String)>; 2],
}
type Tree = BTreeMap<String, Pair>;
fn insert(
    tree: &mut Tree,
    side: usize,
    name: &str,
    file: Option<(u64, String)>,
) -> Result<(), String> {
    if !safe_name(name) {
        return Err(format!("{UNKNOWN}。{name}"));
    }
    let pair = tree.entry(name.to_uppercase()).or_insert_with(|| Pair {
        name: name.to_string(),
        dir: file.is_none(),
        ..Default::default()
    });
    if pair.name != name || pair.dir != file.is_none() || pair.files[side].is_some() {
        return Err(format!("{UNKNOWN}。{name}"));
    }
    pair.files[side] = file;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Item {
    path: String,
    is_dir: bool,
    size: i64,
    mod_time: Option<String>,
}

// Local scans store Unix nanoseconds. lsjson specifies the backend's time
// resolution through the number of fractional digits in its RFC 3339 value.
fn mtime_order(left: &str, right: &str, local: [bool; 2]) -> Option<Ordering> {
    let parse = |s: &str, local: bool| {
        let (ns, resolution) = if local {
            (s.parse::<u128>().ok()?, 100) // Windows FILETIME ticks
        } else {
            let (time, resolution) = crate::mtime::rfc3339(s)?;
            (time.as_nanos(), resolution)
        };
        // lsjson is explicitly configured to represent unavailable times by zero.
        (ns > 0).then_some((ns, resolution))
    };
    let (a, da) = parse(left, local[0])?;
    let (b, db) = parse(right, local[1])?;
    let unit = u128::from(da.max(db));
    Some((a / unit).cmp(&(b / unit)))
}

fn local(
    tree: &mut Tree,
    side: usize,
    base: &str,
    filter: &FilterMatcher,
    ctrl: &Control,
    single: Option<&str>,
    preview: bool,
) -> Result<(), String> {
    let root = paths::root(Path::new(base)).map_err(err)?;
    let Some(meta) = paths::metadata(&root).map_err(err)? else {
        return if side == 0 {
            Err("本地源路径不存在".into())
        } else {
            Ok(())
        };
    };
    if !meta.is_dir() {
        return Err("目标路径必须为目录".into());
    }
    let single = single.map(str::to_uppercase);
    let mut normalized = String::new();
    let mut match_row = Vec::new();
    crate::core::walk::tree(
        &root,
        ctrl,
        preview.then_some(SCAN[side]),
        |e| {
            if e.kind() == std::io::ErrorKind::Interrupted {
                err(e)
            } else {
                DIR_ERR.into()
            }
        },
        |rel, m| {
            let name = rel.to_str().ok_or(UNKNOWN)?.replace('\\', "/");
            if single.as_ref().is_some_and(|s| *s != name.to_uppercase()) {
                return Ok(false);
            }
            if paths::is_link(m) {
                return Err(format!("检测到目录联接或链接，请改用普通文件夹。{name}"));
            }
            if m.is_dir() {
                insert(tree, side, &name, None)?;
                return Ok(true);
            } else if m.is_file() && filter.allows_with(&rel, &mut normalized, &mut match_row) {
                let t = m
                    .modified()
                    .map_err(|_| DIR_ERR)?
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default();
                insert(tree, side, &name, Some((m.len(), t.to_string())))?;
                ctrl.scan(1);
                if preview {
                    ctrl.preview_file(SCAN[side], &name, m.len(), "已扫描");
                }
            } else if preview && m.is_file() {
                ctrl.preview_file(SCAN[side], &name, m.len(), "跳过");
            }
            Ok(false)
        },
    )
}

impl Client {
    pub(crate) fn backing(&self, endpoint: &str, c: &Control) -> Result<String, String> {
        // Only queue::claims calls this, on a fresh Work thread for this job.
        self.exe.pin_for_job();
        self.connections(c)?.resolve(endpoint).map(|(root, _)| root)
    }
    pub fn new(data_dir: &Path, password: &str) -> Result<Self, String> {
        if password.trim().is_empty() || password.contains(['\r', '\n', '\0']) {
            return Err("请先初始化独立连接配置".into());
        }
        fs::create_dir_all(data_dir).map_err(|_| "无法写入连接配置目录")?;
        Ok(Self {
            exe: process::bundled()?,
            config: data_dir.join("remotes.conf"),
            password: password.into(),
        })
    }

    fn ls(
        &self,
        ctrl: &Control,
        root: &str,
        recurse: bool,
        mut receive: impl FnMut(Item) -> Result<(), String> + Send,
    ) -> Result<bool, String> {
        let mut args = if !recurse {
            vec!["lsjson", root]
        } else {
            vec![
                "lsjson",
                root,
                "-R",
                "--exclude",
                "**/.FileFlowTrash/**",
                "--exclude",
                "**/.FileFlowParts/**",
                "--exclude",
                "/.FileFlowTrash/**",
                "--exclude",
                "/.FileFlowParts/**",
                "--ignore-case",
            ]
        };
        let checkers = ctrl.worker_cap(8).to_string();
        args.extend([
            "--checkers",
            checkers.as_str(),
            "--no-mimetype",
            "--default-time=1970-01-01T00:00:00Z",
        ]);
        let mut closed = false;
        let mut entries = 0;
        let code = self.run(ctrl, &args, &[], None, |line| {
            ctrl.check().map_err(err)?;
            match line.trim() {
                "[" | "" => {}
                "]" => closed = true,
                item => {
                    let row: Item = serde_json::from_str(item.trim_end_matches(','))
                        .map_err(|_| "无法解析服务返回的清单")?;
                    entries += 1;
                    receive(row)?;
                }
            }
            Ok(())
        })?;
        if code == 3 && entries == 0 {
            return Ok(false);
        }
        if !closed || code != 0 {
            return Err("目录清单不完整，请检查网络和权限".into());
        }
        Ok(true)
    }

    pub fn list(&self, path: &str, ctrl: &Control) -> Result<Vec<(String, bool, u64)>, String> {
        let accounts = self.connections(ctrl)?;
        parse_remote(path, &accounts.names())?;
        accounts.validate(self, ctrl, &[path])?;
        let mut names = vec![];
        if !self.ls(ctrl, path, false, |item| {
            if !item.path.contains('/') && safe_name(&item.path) {
                names.push((item.path, item.is_dir, item.size.max(0) as u64));
            }
            Ok(())
        })? {
            return Err(NO_DIR.into());
        }
        names.sort();
        Ok(names)
    }

    fn assert_directory(&self, path: &str, required: bool, ctrl: &Control) -> Result<(), String> {
        let mut data = String::new();
        let code = self.run(ctrl, &["lsjson", path, "--stat"], &[], None, |line| {
            data.push_str(line);
            Ok(())
        })?;
        if code == 3 {
            return if required { Err(NO_DIR.into()) } else { Ok(()) };
        }
        let item: Item = serde_json::from_str(&data).map_err(|_| NO_DIR)?;
        if !item.is_dir {
            return Err("所选路径是单个文件，不能当作目录使用，请使用浏览按钮选择文件".into());
        }
        Ok(())
    }
    #[cfg(test)]
    pub fn list_dirs(&self, path: &str, ctrl: &Control) -> Result<Vec<String>, String> {
        Ok(self
            .list(path, ctrl)?
            .into_iter()
            .filter_map(|(name, dir, _)| dir.then_some(name))
            .collect())
    }

    // --download compares bytes even when SFTP, WebDAV or an encrypted backend
    // has no shared checksum algorithm. The report must cover exactly our manifest.
    fn compare(
        &self,
        ctrl: &Control,
        from: &str,
        to: &str,
        names: &[&str],
        workers: usize,
        disks: [bool; 2],
        preview: Option<(&Tree, JobMode)>,
    ) -> Result<BTreeSet<String>, String> {
        let mut changed = BTreeSet::new();
        if names.is_empty() {
            return Ok(changed);
        }
        let mut todo: BTreeSet<_> = names.iter().copied().collect();
        if preview.is_some() {
            ctrl.preview_stage(COMPARE, "正在等待远端逐字节比对结果");
        }
        ctrl.current("正在逐字节比对…");
        let jobs = ctrl.limit(workers.clamp(1, 32)).to_string();
        let rate = bandwidth(ctrl, disks[0], disks[1], true);
        let mut args = vec![
            "check",
            from,
            to,
            "--download",
            "--one-way",
            "--combined",
            "-",
            "--files-from-raw",
            "-",
            "--checkers",
            &jobs,
            "--retries=1",
        ];
        if let Some(rate) = &rate {
            args.push(rate);
        }
        let code = self.run(ctrl, &args, &manifest(names), None, |line| {
            ctrl.check().map_err(err)?;
            let (diff, name) = line.split_once(' ').ok_or(VERIFY_ERR)?;
            if !todo.remove(name) {
                return Err(VERIFY_ERR.into());
            }
            match diff {
                "=" => {}
                "*" => {
                    changed.insert(name.to_owned());
                }
                _ => return Err(VERIFY_ERR.into()),
            }
            if let Some((tree, mode)) = preview {
                let size = tree[&name.to_uppercase()].files[0].as_ref().unwrap().0;
                let action = if diff == "=" {
                    "一致"
                } else if mode == JobMode::TwoWay {
                    "冲突"
                } else {
                    FWD
                };
                ctrl.preview_file(COMPARE, name, size, action);
            }
            Ok(())
        })?;
        if !todo.is_empty() || (code != 0 && changed.is_empty()) {
            return Err(VERIFY_ERR.into());
        }
        Ok(changed)
    }

    fn inventory(
        &self,
        job: &Job,
        ctrl: &Control,
        single: Option<&str>,
        preview: bool,
    ) -> Result<(Tree, blake3::Hash, [bool; 2]), String> {
        let accounts = self.connections(ctrl)?;
        accounts.validate(self, ctrl, &[&job.source, &job.target])?;
        if ctrl.fxp() {
            fxp::Pair::load(self, &accounts, job)?;
        }
        let disk = |path| {
            accounts
                .resolve(path)
                .map(|(root, _)| Path::new(&root).is_absolute())
        };
        let disks = [disk(&job.source)?, disk(&job.target)?];
        let remotes = accounts.names();
        let mut tree = Tree::new();
        let filter = FilterRules::from_text(&job.include, &job.exclude);
        let matcher = filter.matcher();
        let mut remote_count = 0;
        for (i, s) in [&job.source, &job.target].into_iter().enumerate() {
            if preview {
                ctrl.preview_stage(
                    SCAN[i],
                    if Path::new(s).is_absolute() {
                        "正在检查本地目录"
                    } else {
                        "正在等待远端目录清单"
                    },
                );
            }
            if Path::new(s).is_absolute() {
                local(&mut tree, i, s, &matcher, ctrl, single, preview)?;
            } else {
                let (_, path) = parse_remote(s, &remotes)?;
                if i == 1
                    && (reserved(path)
                        || (job.mode == JobMode::Mirror && path.trim_matches('/').is_empty()))
                {
                    return Err("请选择普通子目录，不能向隔离区写入或镜像到账号根目录".into());
                }
                remote_count += 1;
                if matches!(job.mode, JobMode::Mirror | JobMode::TwoWay) {
                    self.assert_directory(s, i == 0, ctrl)?;
                }
                let mut normalized = String::new();
                let mut match_row = Vec::new();
                let found = self.ls(ctrl, s, single.is_none(), |row| {
                    if single.is_some_and(|s| s.to_uppercase() != row.path.to_uppercase()) {
                        return Ok(());
                    }
                    if reserved(&row.path) {
                        return Ok(());
                    }
                    if row.is_dir {
                        insert(&mut tree, i, &row.path, None)?;
                        if preview {
                            ctrl.preview_stage(SCAN[i], &row.path);
                        }
                    } else if matcher.allows_with(
                        Path::new(&row.path),
                        &mut normalized,
                        &mut match_row,
                    ) {
                        let size = u64::try_from(row.size)
                            .map_err(|_| "服务无法提供准确文件大小，请检查云端格式")?;
                        insert(
                            &mut tree,
                            i,
                            &row.path,
                            Some((size, row.mod_time.unwrap_or_default())),
                        )?;
                        ctrl.scan(1);
                        if preview {
                            ctrl.preview_file(SCAN[i], &row.path, size, "已扫描");
                        }
                    } else if preview {
                        ctrl.preview_file(SCAN[i], &row.path, row.size.max(0) as u64, "跳过");
                    }
                    Ok(())
                })?;
                if !found && i == 0 {
                    return Err(NO_DIR.into());
                }
            }
        }
        if let Some(name) = single {
            if !tree
                .get(&name.to_uppercase())
                .is_some_and(|p| p.name == name && p.files[0].is_some())
            {
                return Err("所选源文件不存在或被规则排除".into());
            }
        }
        if remote_count == 0 {
            return Err("本机目录请使用本地任务".into());
        }
        if remote_count == 2 {
            let path = |s: &str| {
                let (n, p) = s.split_once(':').unwrap();
                format!("{n}:/{}/", p.trim_matches('/'))
                    .replace("//", "/")
                    .to_uppercase()
            };
            let a = path(&job.source);
            let b = path(&job.target);
            if a.starts_with(&b) || b.starts_with(&a) {
                return Err("源和目标不能相同或互相包含".into());
            }
        }
        if preview {
            ctrl.preview_stage(COMPARE, "正在整理目录清单");
        }
        let mut hash = blake3::Hasher::new();
        for p in tree.values() {
            hash.update(p.name.as_bytes()).update(&[0]);
            for file in &p.files {
                if let Some((n, time)) = file {
                    hash.update(&[1])
                        .update(&n.to_le_bytes())
                        .update(time.as_bytes());
                }
                hash.update(&[0]);
            }
        }
        Ok((tree, hash.finalize(), disks))
    }

    pub fn preview(&self, job: &Job, ctrl: &Control) -> Result<Plan, String> {
        ctrl.preview_stage(SCAN[0], "正在检查连接和目录");
        let mut job = job.clone();
        let source = Path::new(&job.source);
        let single = if job.file
            || (source.is_absolute()
                && paths::metadata(&paths::root(source).map_err(err)?)
                    .map_err(err)?
                    .is_some_and(|s| s.is_file()))
        {
            if !matches!(job.mode, JobMode::Backup | JobMode::Full) {
                return Err("单文件仅适用增量或完整备份".into());
            }
            let (base, name) = if source.is_absolute() {
                (
                    source
                        .parent()
                        .and_then(|p| p.to_str())
                        .ok_or(INVALID)?
                        .to_string(),
                    source
                        .file_name()
                        .and_then(|s| s.to_str())
                        .ok_or(INVALID)?
                        .to_owned(),
                )
            } else {
                let (account, path) = job.source.split_once(':').ok_or(INVALID)?;
                let offset = path.rfind('/').map_or(0, |pos| pos + 1);
                (
                    format!("{account}:{}", &path[..offset]),
                    path[offset..].to_string(),
                )
            };
            if !safe_name(&name)
                || !FilterRules::from_text(&job.include, &job.exclude).allows(Path::new(&name))
            {
                return Err("所选文件名无效或被过滤规则排除".into());
            }
            job.source = base;
            Some(name)
        } else {
            None
        };
        let (tree, signature, disks) = self.inventory(&job, ctrl, single.as_deref(), true)?;
        // Time-only matches do not prove content equality for a later backup.
        let cache = (job.mode != JobMode::TwoWay).then(|| index::Cache::new(self, &job));
        let local = [&job.source, &job.target].map(|path| Path::new(path).is_absolute());
        let mut plan = Plan {
            job: job.clone(),
            signature,
            single,
            items: vec![],
            total_bytes: 0,
            quarantines: 0,
            overwrites: 0,
            conflicts: vec![],
            sizes: BTreeMap::new(),
        };
        let mut check = vec![];
        let mut source_files = 0;
        for p in tree.values().filter(|p| !p.dir) {
            ctrl.check().map_err(err)?;
            if p.files[0].is_some() {
                source_files += 1;
            }
            let action = match &p.files {
                [Some((n, _)), None] => {
                    plan.add(FWD, p.name.clone(), *n, false);
                    FWD
                }
                [None, Some((n, _))] if job.mode == JobMode::TwoWay => {
                    plan.add(BACK, p.name.clone(), *n, false);
                    BACK
                }
                [None, Some(_)] if job.mode == JobMode::Mirror => {
                    plan.add(MOVE, p.name.clone(), 0, false);
                    MOVE
                }
                [Some((a, t)), Some((b, u))] if job.mode == JobMode::TwoWay => {
                    match mtime_order(t, u, local) {
                        Some(Ordering::Greater) => {
                            plan.add(FWD, p.name.clone(), *a, true);
                            FWD
                        }
                        Some(Ordering::Less) => {
                            plan.add(BACK, p.name.clone(), *b, true);
                            BACK
                        }
                        Some(Ordering::Equal) if !job.verify => "一致",
                        Some(Ordering::Equal) if a == b => {
                            check.push(p.name.as_str());
                            continue;
                        }
                        Some(Ordering::Equal) | None => {
                            plan.sizes.insert(p.name.clone(), (*a, *b));
                            plan.conflicts.push(p.name.clone());
                            "冲突"
                        }
                    }
                }
                [Some((a, t)), Some((b, u))] if job.mode != JobMode::Full && a == b => {
                    if job.verify || (t != u && !cache.as_ref().is_some_and(|c| c.matches(p))) {
                        check.push(p.name.as_str());
                        // The comparison report will supply the single final action.
                        continue;
                    }
                    "一致"
                }
                [Some((n, _)), Some(_)] => {
                    plan.add(FWD, p.name.clone(), *n, true);
                    FWD
                }
                _ => "跳过",
            };
            let size = p.files[usize::from(action == BACK)]
                .as_ref()
                .or(p.files[1].as_ref())
                .map_or(0, |f| f.0);
            ctrl.preview_file(COMPARE, &p.name, size, action);
        }
        if plan.quarantines > 0 && source_files == 0 {
            return Err(PROTECTED.into());
        }
        for name in self.compare(
            ctrl,
            &job.source,
            &job.target,
            &check,
            job.workers,
            disks,
            Some((&tree, job.mode)),
        )? {
            let size = tree[&name.to_uppercase()].files[0].as_ref().unwrap().0;
            if job.mode == JobMode::TwoWay {
                plan.sizes.insert(name.clone(), (size, size));
                plan.conflicts.push(name);
            } else {
                plan.add(FWD, name, size, true);
            }
        }
        if let Some(cache) = cache {
            if plan.items.is_empty() && plan.conflicts.is_empty() && plan.single.is_none() {
                cache.save(&tree);
            }
        }
        Ok(plan)
    }

    // Never invoke a wildcard sync/delete. Revalidate the source and each pending
    // target before isolation. Also verify the actual results after all batches.
    fn recheck(
        &self,
        plan: &Plan,
        before: &Tree,
        done: &BTreeSet<&str>,
        ctrl: &Control,
    ) -> Result<Tree, String> {
        let (after, _, _) = self.inventory(&plan.job, ctrl, plan.single.as_deref(), false)?;
        let actions: BTreeMap<_, _> = plan
            .items
            .iter()
            .map(|(op, name, _)| (name.as_str(), op.as_str()))
            .collect();
        for (k, old) in before.iter().filter(|(_, p)| !p.dir) {
            ctrl.check().map_err(err)?;
            let current = after.get(k).filter(|p| !p.dir);
            if !done.contains(old.name.as_str()) {
                if !current.is_some_and(|p| p.name == old.name && p.files == old.files) {
                    return Err(STALE.into());
                }
                continue;
            }
            let op = actions[old.name.as_str()];
            if op == MOVE {
                if current.is_some() {
                    return Err("隔离未完成或源目录发生变化，请重新预览".into());
                }
                continue;
            }
            let from = usize::from(op == BACK);
            let p = current.ok_or(STALE)?;
            if p.name != old.name
                || p.files[from] != old.files[from]
                || !matches!(&p.files,[Some((a,_)),Some((b,_))] if a==b)
            {
                return Err(STALE.into());
            }
        }
        if after
            .iter()
            .any(|(k, p)| !p.dir && !before.get(k).is_some_and(|q| !q.dir))
        {
            return Err(STALE.into());
        }
        Ok(after)
    }

    pub fn execute(&self, plan: &Plan, ctrl: &Control) -> Result<(), String> {
        if !plan.conflicts.is_empty() {
            return Err("请先处理所有冲突再执行".into());
        }
        let job = &plan.job;
        let (tree, sig, disks) = self.inventory(job, ctrl, plan.single.as_deref(), false)?;
        if sig != plan.signature {
            return Err(STALE.into());
        }
        if plan.items.is_empty() {
            return Ok(());
        }
        let mut files = 0u64;
        let mut bytes = 0u64;

        let policy = ctrl.policy();
        let reduced = policy.max_workers != 0 || policy.parallel_jobs() < 3;
        let checkers = if reduced {
            ctrl.worker_cap(job.workers)
        } else {
            (job.workers.saturating_mul(2)).clamp(4, 48)
        }
        .to_string();
        let generation = format!(".FileFlowTrash/{}", now_stamp());
        let direct = if ctrl.fxp() {
            Some(fxp::Pair::load(self, &self.connections(ctrl)?, job)?)
        } else {
            None
        };
        let mut done = BTreeSet::new();
        let mut local_target_generation = false;
        for action in [FWD, BACK, MOVE] {
            let (src, dst) = if action == BACK {
                (&job.target, &job.source)
            } else {
                (&job.source, &job.target)
            };
            let trash = child(dst, &generation);
            let isolate = action == MOVE;
            let rate = match action {
                BACK => bandwidth(ctrl, disks[1], disks[0], false),
                MOVE => bandwidth(ctrl, disks[1], disks[1], false),
                _ => bandwidth(ctrl, disks[0], disks[1], false),
            };
            let (from, to) = if isolate { (dst, &trash) } else { (src, dst) };
            let mut work = plan
                .items
                .iter()
                .filter(|(op, _, _)| op == action)
                .collect::<std::collections::VecDeque<_>>();
            if work.is_empty() {
                continue;
            }
            let local = if Path::new(dst).is_absolute() {
                let root = paths::root(Path::new(dst)).map_err(err)?;
                paths::prepare_root(&root).map_err(err)?;
                let trash = paths::root(Path::new(&trash)).map_err(err)?;
                if !trash.starts_with(&root)
                    || (paths::metadata(&trash).map_err(err)?.is_some()
                        && !(isolate && local_target_generation))
                {
                    return Err(STALE.into());
                }
                if action == FWD {
                    local_target_generation = true;
                }
                Some(root)
            } else {
                None
            };
            // Replaying the whole batch with --ignore-times would overwrite the
            // backup generation after a partial failure. Retry only individual I/O.
            let mut args = vec![
                if isolate { "move" } else { "copy" },
                from,
                to,
                "--files-from-raw",
                "-",
                "--checkers",
                &checkers,
                "--buffer-size=2Mi",
                if reduced {
                    "--multi-thread-streams=0"
                } else {
                    "--multi-thread-streams=4"
                },
                "--multi-thread-cutoff=128Mi",
                "--retries=1",
            ];
            if let Some(rate) = &rate {
                args.push(rate);
            }
            if isolate {
                args.push("--ignore-existing");
            } else {
                args.extend_from_slice(&["--ignore-times", "--backup-dir", &trash]);
            }

            let mut retry = std::collections::VecDeque::new();
            let mut round = 0usize;
            let src_local = if !isolate && Path::new(src).is_absolute() {
                Some(paths::root(Path::new(src)).map_err(err)?)
            } else {
                None
            };
            while !work.is_empty() || !retry.is_empty() {
                let mut resumed = ctrl.paused();
                if work.is_empty() {
                    ctrl.wait_locks(round)?;
                    round += 1;
                    std::mem::swap(&mut work, &mut retry);
                    resumed = true;
                }
                ctrl.check().map_err(err)?;
                if isolate || resumed {
                    self.recheck(plan, &tree, &done, ctrl)?;
                }
                let mut size = 0u64;
                let mut names = vec![];
                let mut readers = vec![];
                let cap = ctrl.limit(job.workers.clamp(1, 32));
                let limit = if isolate { 4096 } else { cap * 32 };
                while let Some(item @ (_, name, n)) = work.front().copied() {
                    if names.len() >= limit
                        || (names.len() >= cap && size.saturating_add(*n) > 256 * 1024 * 1024)
                    {
                        break;
                    }
                    work.pop_front();
                    ctrl.check().map_err(err)?;
                    let p = tree.get(&name.to_uppercase()).ok_or(STALE)?;
                    if p.name != *name || p.files[usize::from(action != FWD)].is_none() {
                        return Err(STALE.into());
                    }
                    if let Some(root) = &local {
                        let path =
                            paths::checked_path(root, Path::new(name), !isolate).map_err(err)?;
                        paths::metadata(&path).map_err(err)?;
                    }
                    let preflight = (|| -> std::io::Result<()> {
                        if let Some(base) = &src_local {
                            let p = paths::checked_path(base, Path::new(name), false)?;
                            let f = paths::open_read(&p)?;
                            let m = f.metadata()?;
                            let t = m
                                .modified()?
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_nanos()
                                .to_string();
                            if tree[&name.to_uppercase()].files[usize::from(action == BACK)]
                                .as_ref()
                                != Some(&(m.len(), t))
                            {
                                return Err(std::io::Error::other(STALE));
                            }
                            readers.push(f);
                        }
                        #[cfg(windows)]
                        if let Some(root) = &local {
                            use std::os::windows::fs::OpenOptionsExt;
                            let path = root.join(name);
                            if paths::metadata(&path)?.is_some() {
                                // Test DELETE sharing without changing the file.
                                fs::OpenOptions::new()
                                    .access_mode(0x10000)
                                    .custom_flags(0x00200000)
                                    .open(path)?;
                            }
                        }
                        Ok(())
                    })();
                    if let Err(e) = preflight {
                        if crate::control::locked(&e) {
                            if round < ctrl.delay_budget() {
                                ctrl.defer();
                                retry.push_back(item);
                            } else {
                                ctrl.fail(format!("{name} · {}", crate::control::LOCKED));
                            }
                            continue;
                        }
                        return Err(err(e));
                    }
                    size = size.saturating_add(*n);
                    names.push(name.as_str());
                }
                if names.is_empty() {
                    continue;
                }
                ctrl.current(if isolate {
                    "正在隔离多余文件…"
                } else {
                    "正在准备并发传输…"
                });
                let batch = process::Batch {
                    action,
                    files,
                    bytes,
                    count: names.len() as u64,
                    size,
                };
                let mut command = args.clone();
                let workers = cap.to_string();
                command.extend(["--transfers", &workers]);
                let record_batch = |status: &str, error: Option<&str>| {
                    for name in &names {
                        let size = tree
                            .get(&name.to_uppercase())
                            .and_then(|pair| pair.files[usize::from(action != FWD)].as_ref())
                            .map_or(0, |entry| entry.0);
                        ctrl.record_activity(name, size, action, status, error);
                    }
                };
                let result = if let Some(pair) = direct.as_ref().filter(|_| !isolate) {
                    pair.transfer(&tree, &names, action == BACK, &generation, cap, ctrl)
                } else {
                    self.run(ctrl, &command, &manifest(&names), Some(batch), |_| Ok(()))
                };
                drop(readers);
                if let Err(error) = result {
                    record_batch(
                        "结果待复核",
                        Some("连接器批次未完整确认，请重新检查任务结果"),
                    );
                    return Err(error);
                }
                if !isolate
                    && job.verify
                    && !self
                        .compare(ctrl, from, to, &names, job.workers, disks, None)?
                        .is_empty()
                {
                    record_batch("校验失败", Some("目标内容与源内容不一致"));
                    return Err(VERIFY_ERR.into());
                }
                record_batch("已完成", None);
                done.extend(names);
                files += batch.count;
                bytes += size;
                ctrl.set(files, bytes);
            }
            if ctrl.progress().3 > 0 {
                return Err("部分文件仍在使用，已停止后续隔离，请检查失败明细".into());
            }
        }
        ctrl.current("正在核对传输结果…");
        let synced = self.recheck(plan, &tree, &done, ctrl)?;
        if plan.single.is_none() && job.mode != JobMode::TwoWay {
            index::Cache::new(self, job).save(&synced);
        }
        Ok(())
    }
}
