use super::*;
use std::collections::{btree_map::Entry, BTreeMap};
mod changed;
pub(crate) use changed::build_changed_plan;
pub(super) use changed::local_disk;

const COMPARE: &str = "比较差异";
fn scan_stage(left: bool) -> &'static str {
    if left {
        "扫描源目录"
    } else {
        "扫描目标目录"
    }
}

struct Pair {
    relative: PathBuf,
    dir: bool,
    left: Option<Snapshot>,
    right: Option<Snapshot>,
}

struct Scan<'a> {
    ctrl: &'a Control,
    filters: FilterMatcher,
    entries: BTreeMap<String, Pair>,
    files: usize,
    mode: JobMode,
    preview: bool,
    filter_normalized: String,
    filter_row: Vec<bool>,
}

impl Scan<'_> {
    fn insert(&mut self, relative: PathBuf, meta: &fs::Metadata, left: bool) -> io::Result<()> {
        let dir = meta.is_dir();
        if !dir
            && !self.filters.allows_with(
                &relative,
                &mut self.filter_normalized,
                &mut self.filter_row,
            )
        {
            if self.preview {
                self.ctrl.preview_file(
                    scan_stage(left),
                    &relative.to_string_lossy(),
                    meta.len(),
                    "跳过",
                );
            }
            return Ok(());
        }
        let pair = match self.entries.entry(key(&relative)?) {
            Entry::Occupied(entry) => {
                let item = entry.into_mut();
                if item.relative != relative || item.dir != dir {
                    return Err(invalid(format!(
                        "文件与目录同名或大小写冲突，请检查 {}",
                        relative.display()
                    )));
                }
                item
            }
            Entry::Vacant(slot) => slot.insert(Pair {
                relative,
                dir,
                left: None,
                right: None,
            }),
        };
        if !dir {
            let item = if left {
                &mut pair.left
            } else {
                &mut pair.right
            };
            if item.is_some() {
                return Err(invalid("发现重名文件，请确认扫描期间未修改文件夹"));
            }
            *item = Some(Snapshot::new(meta)?);
            self.files += 1;
            self.ctrl.scan(1);
            if self.preview {
                self.ctrl.preview_file(
                    scan_stage(left),
                    &pair.relative.to_string_lossy(),
                    meta.len(),
                    "已扫描",
                );
            }
        }
        Ok(())
    }

    // Hash only filtered source metadata in the same sorted order on both
    // scans. A mount replaced by an empty directory must not empty the backup.
    fn signature(&self) -> io::Result<blake3::Hash> {
        let mut hash = blake3::Hasher::new();
        for pair in self.entries.values() {
            self.ctrl.check()?;
            if let Some(state) = &pair.left {
                let name = pair.relative.as_os_str().as_encoded_bytes();
                let stamp = state
                    .modified
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default();
                hash.update(&(name.len() as u64).to_le_bytes())
                    .update(name)
                    .update(&state.size.to_le_bytes())
                    .update(&stamp.as_nanos().to_le_bytes());
            }
        }
        Ok(hash.finalize())
    }
    fn folder(&mut self, root: &Path, left: bool) -> io::Result<()> {
        let root_only = self.filters.excludes_all();
        walk::tree(
            root,
            self.ctrl,
            self.preview.then(|| scan_stage(left)),
            |e| e,
            |relative, meta| {
                if root_only && meta.is_dir() {
                    return Ok(false);
                }
                if is_link(meta) || !(meta.is_dir() || meta.is_file()) {
                    if matches!(self.mode, JobMode::Mirror | JobMode::TwoWay) {
                        return Err(invalid(format!(
                            "同步目录含链接或特殊文件，已阻止同步：{}",
                            relative.display()
                        )));
                    }
                    if self.preview && meta.is_file() {
                        self.ctrl.preview_file(
                            scan_stage(left),
                            &relative.to_string_lossy(),
                            meta.len(),
                            "跳过",
                        );
                    }
                    return Ok(false);
                }
                self.insert(relative, meta, left)?;
                Ok(meta.is_dir())
            },
        )
    }
}

fn fingerprint(
    root: &Path,
    rel: &Path,
    state: &mut Snapshot,
    buffer: &mut [u8],
    ctrl: &Control,
) -> io::Result<()> {
    ctrl.current(&rel.to_string_lossy());
    let (mut f, meta) = paths::open_source_meta(&checked_path(root, rel, false)?, ctrl)?;
    state.check(&meta)?;
    state.digest = Some(Box::new(digest(&mut f, buffer, ctrl)?));
    state.check(&f.metadata()?)
}

fn roots(source: &Path, target: &Path) -> io::Result<(PathBuf, PathBuf, fs::Metadata, bool)> {
    let source = root(source)?;
    let target = root(target)?;
    let source_key = PathBuf::from(key(&source)?);
    let target_key = PathBuf::from(key(&target)?);
    if target_key.starts_with(&source_key) || source_key.starts_with(&target_key) {
        return Err(invalid("源路径与目标目录不能相同或互相包含"));
    }
    if target
        .components()
        .any(|c| reserved(Path::new(c.as_os_str())))
    {
        return Err(invalid("请选择隔离区与临时文件夹以外的目标"));
    }
    let source_meta = metadata(&source)?.ok_or_else(|| invalid("找不到源路径，请检查设备连接"))?;
    let target_exists = match metadata(&target)? {
        Some(meta) if !meta.is_dir() => return Err(invalid("请选择文件夹作为目标路径")),
        other => other.is_some(),
    };
    Ok((source, target, source_meta, target_exists))
}

pub fn build_plan_cancelable(
    source: &Path,
    target: &Path,
    mode: JobMode,
    filters: &FilterRules,
    verify: bool,
    ctrl: &Control,
) -> io::Result<Plan> {
    ctrl.check()?;
    ctrl.preview_stage(scan_stage(true), "正在检查本地目录");
    let (source, target, source_meta, target_exists) = roots(source, target)?;
    let mut scan = Scan {
        mode,
        preview: true,
        filters: filters.matcher(),
        ctrl,
        entries: BTreeMap::new(),
        files: 0,
        filter_normalized: String::new(),
        filter_row: Vec::new(),
    };
    let mut plan = Plan {
        verify,
        source: source.clone(),
        target: target.clone(),
        ..Plan::default()
    };
    if source_meta.is_file() {
        if matches!(mode, JobMode::Mirror | JobMode::TwoWay) {
            return Err(invalid("单个文件仅支持增量备份或完整备份"));
        }
        let name = PathBuf::from(source.file_name().ok_or_else(|| invalid("源文件名无效"))?);
        if reserved(&name) {
            return Err(invalid("源文件名与程序保留目录冲突"));
        }
        plan.source.pop();
        ctrl.preview_stage(scan_stage(true), &name.to_string_lossy());
        scan.insert(name.clone(), &source_meta, true)?;
        plan.source_files = scan.files;
        ctrl.preview_stage(scan_stage(false), &name.to_string_lossy());
        if let Some(meta) = metadata(&target.join(&name))? {
            scan.insert(name, &meta, false)?;
        }
    } else {
        scan.folder(&source, true)?;
        plan.source_files = scan.files;
        if target_exists {
            scan.folder(&target, false)?;
        } else {
            ctrl.preview_stage(scan_stage(false), "目标目录尚未创建");
        }
    }
    ctrl.preview_stage(COMPARE, "正在整理目录清单");
    plan.target_files = scan.files - plan.source_files;
    if mode == JobMode::Mirror && plan.source_files == 0 && plan.target_files > 0 {
        return Err(invalid(
            "筛选后源目录为空，已阻止镜像清空目标。请检查设备和过滤规则",
        ));
    }
    if mode == JobMode::Mirror && plan.target_files > 0 {
        plan.mirror_source = Some((filters.clone(), scan.signature()?));
    }
    finish(scan, plan)
}

/// Rebuild the same comparisons as a full preview, but stat only the selected
/// paths. A partial inventory must never authorize a mirror or delete.
pub(crate) fn build_retry_plan(
    source: &Path,
    target: &Path,
    mode: JobMode,
    filters: &FilterRules,
    verify: bool,
    names: &[String],
    ctrl: &Control,
) -> io::Result<Plan> {
    let (source, target, meta, _) = roots(source, target)?;
    if !meta.is_dir() || mode == JobMode::Mirror || names.is_empty() {
        return Err(invalid("此任务需要完整预览"));
    }
    let mut scan = Scan {
        mode,
        preview: true,
        filters: filters.matcher(),
        ctrl,
        entries: BTreeMap::new(),
        files: 0,
        filter_normalized: String::new(),
        filter_row: Vec::new(),
    };
    let mut counts = [0, 0];
    for (side, base) in [&source, &target].into_iter().enumerate() {
        ctrl.preview_stage(scan_stage(side == 0), "只核对上次失败的文件");
        for name in names {
            ctrl.check()?;
            if !crate::retry::valid_path(name) || !scan.filters.allows(Path::new(name)) {
                return Err(invalid("重试文件超出当前任务范围，请重新预览"));
            }
            let relative = PathBuf::from(name.replace('/', "\\"));
            let file = root(&base.join(&relative))?;
            if !file.starts_with(base) {
                return Err(stale());
            }
            if let Some(m) = metadata(&file)? {
                if !m.is_file() {
                    return Err(stale());
                }
                scan.insert(relative, &m, side == 0)?;
                counts[side] += 1;
            }
        }
    }
    finish(
        scan,
        Plan {
            retry: true,
            source,
            target,
            verify,
            source_files: counts[0],
            target_files: counts[1],
            ..Plan::default()
        },
    )
}

fn finish(scan: Scan<'_>, mut plan: Plan) -> io::Result<Plan> {
    let (ctrl, mode, verify) = (scan.ctrl, scan.mode, plan.verify);
    ctrl.preview_stage(
        COMPARE,
        if verify {
            "正在校验文件内容"
        } else if mode == JobMode::TwoWay {
            "正在比较修改时间"
        } else {
            "正在比较文件信息"
        },
    );
    let mut buffer = if verify {
        vec![0u8; BUFFER]
    } else {
        Vec::new()
    };
    for Pair {
        relative,
        left,
        right,
        ..
    } in scan.entries.into_values()
    {
        ctrl.check()?;
        let before = plan.operations.len();
        match (left, right) {
            (Some(file), None) => plan.push(Operation::Copy(FileEntry {
                relative,
                file,
                previous: None,
            })),
            (None, Some(file)) if mode == JobMode::TwoWay => {
                plan.push(Operation::CopyBack(FileEntry {
                    relative,
                    file,
                    previous: None,
                }))
            }
            (None, Some(mut file)) if mode == JobMode::Mirror => {
                if verify {
                    fingerprint(&plan.target, &relative, &mut file, &mut buffer, ctrl)?;
                }
                plan.push(Operation::Delete(FileEntry {
                    relative,
                    file,
                    previous: None,
                }));
            }
            (Some(mut file), Some(mut old)) => {
                if verify {
                    fingerprint(&plan.source, &relative, &mut file, &mut buffer, ctrl)?;
                    fingerprint(&plan.target, &relative, &mut old, &mut buffer, ctrl)?;
                }
                let same_time = file.modified == old.modified;
                let same = match mode {
                    JobMode::TwoWay => same_time && (!verify || file.digest == old.digest),
                    JobMode::Full => false,
                    _ if verify => file.size == old.size && file.digest == old.digest,
                    _ => file.size == old.size && same_time,
                };
                if same {
                    plan.skipped_files += 1;
                    ctrl.preview_file(COMPARE, &relative.to_string_lossy(), file.size, "一致");
                } else if mode == JobMode::TwoWay && same_time {
                    ctrl.preview_file(COMPARE, &relative.to_string_lossy(), file.size, "冲突");
                    plan.conflicts.push(relative);
                    plan.choices.push((file, old));
                } else if mode == JobMode::TwoWay && file.modified < old.modified {
                    plan.push(Operation::CopyBack(FileEntry {
                        relative,
                        file: old,
                        previous: Some(file),
                    }));
                } else {
                    plan.push(Operation::Copy(FileEntry {
                        relative,
                        file,
                        previous: Some(old),
                    }));
                }
            }
            (None, Some(file)) => {
                ctrl.preview_file(COMPARE, &relative.to_string_lossy(), file.size, "跳过")
            }
            (None, None) => (),
        }
        if let Some(op) = plan.operations.get(before) {
            ctrl.preview_file(
                COMPARE,
                &op.relative().to_string_lossy(),
                op.size(),
                op.label(),
            );
        }
    }
    if mode == JobMode::Mirror && plan.quarantine_count() > 0 {
        ctrl.preview_stage(COMPARE, "正在核对改名和移动");
        renames::identify(&mut plan, ctrl, &mut buffer)?;
    }
    Ok(plan)
}

pub(super) fn confirm_mirror(plan: &Plan, ctrl: &Control) -> io::Result<()> {
    let (filters, expected) = plan.mirror_source.as_ref().ok_or_else(stale)?;
    let mut scan = Scan {
        mode: JobMode::Mirror,
        preview: false,
        ctrl,
        filters: filters.matcher(),
        entries: BTreeMap::new(),
        files: 0,
        filter_normalized: String::new(),
        filter_row: Vec::new(),
    };
    scan.folder(&plan.source, true)?;
    if scan.files == 0 || &scan.signature()? != expected {
        return Err(stale());
    }
    Ok(())
}
