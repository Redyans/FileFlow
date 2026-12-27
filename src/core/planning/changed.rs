//! A settled batch of regular-file changes can only create forward copies.
//! Uncertain notifications are handed back to the full planner before any write.
use super::*;
use std::{ffi::OsString, path::Component};

#[cfg(windows)]
pub(in crate::core) fn local_disk(path: &Path) -> bool {
    use std::path::Prefix;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: NUL-terminated drive root, no user-controlled directory components.
    path.is_absolute() && matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3)
}

#[cfg(not(windows))]
pub(in crate::core) fn local_disk(path: &Path) -> bool {
    path.is_absolute()
}

// Group changed names by parent. A BTreeMap visits every parent before its
// descendants, so a link or a case change in an ancestor aborts the whole batch.
type Names = BTreeMap<String, (OsString, bool)>;
type Parents = BTreeMap<PathBuf, Names>;

fn group(changed: &[PathBuf], ctrl: &Control) -> io::Result<Parents> {
    let mut groups = Parents::new();
    for relative in changed {
        ctrl.check()?;
        if reserved(relative)
            || relative
                .to_str()
                .is_none_or(|s| s.split(['/', '\\']).any(|s| matches!(s, "" | "." | "..")))
        {
            return Err(stale());
        }
        let mut parent = PathBuf::new();
        let mut parts = relative.components().peekable();
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(stale());
            };
            check_name(name)?;
            let dir = parts.peek().is_some();
            let names = groups.entry(parent.clone()).or_default();
            let saved = names
                .entry(key(Path::new(name))?)
                .or_insert_with(|| (name.to_owned(), dir));
            if saved.0.as_os_str() != name || saved.1 != dir {
                return Err(stale());
            }
            parent.push(name);
        }
    }
    Ok(groups)
}

// Looking up a path directly on NTFS can silently select a different spelling
// or an 8.3 alias. Compare actual directory names, at most once per parent.
fn collect(
    base: &Path,
    groups: &Parents,
    source: bool,
    ctrl: &Control,
) -> io::Result<Vec<(PathBuf, fs::Metadata)>> {
    let mut files = Vec::new();
    for (parent, names) in groups {
        ctrl.check()?;
        ctrl.preview_stage(
            scan_stage(source),
            parent
                .to_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("根目录"),
        );
        let path = base.join(parent);
        check_dir(&path, false)?;
        let mut seen = std::collections::HashSet::new();
        for item in fs::read_dir(&path)? {
            ctrl.check()?;
            let item = item?;
            let name = item.file_name();
            let Some((expected, dir)) = names.get(&key(Path::new(&name))?) else {
                continue;
            };
            if expected != &name || !seen.insert(expected) {
                return Err(stale());
            }
            let meta = crate::snapshot::entry_metadata(&item)?;
            if is_link(&meta)
                || (if *dir {
                    !meta.is_dir()
                } else {
                    !meta.is_file()
                })
            {
                return Err(stale());
            }
            if !*dir {
                let relative = parent.join(name);
                let (file, opened) =
                    paths::open_source_meta(&checked_path(base, &relative, false)?, ctrl)?;
                check_single_link(&file)?;
                Snapshot::new(&meta)?.check(&opened)?;
                files.push((relative, meta));
            }
        }
        for (name, dir) in names.values() {
            // Only a genuinely new destination file may be absent.
            if !seen.contains(name) && (source || *dir || metadata(&path.join(name))?.is_some()) {
                return Err(stale());
            }
        }
    }
    Ok(files)
}

pub(crate) fn build_changed_plan(
    source: &Path,
    target: &Path,
    mode: JobMode,
    filters: &FilterRules,
    verify: bool,
    ctrl: &Control,
    changed: &[PathBuf],
) -> io::Result<Option<Plan>> {
    ctrl.check()?;
    if changed.is_empty()
        || !matches!(mode, JobMode::Backup | JobMode::Mirror)
        || !local_disk(source)
        || !local_disk(target)
    {
        return Ok(None);
    }
    let prepare = || -> io::Result<_> {
        let (source, target, meta, exists) = roots(source, target)?;
        if !exists
            || !meta.is_dir()
            || source.parent().is_none()
            || target.parent().is_none()
            || reserved(&source)
            || !local_disk(&source)
            || !local_disk(&target)
        {
            return Err(stale());
        }
        let groups = group(changed, ctrl)?;
        let left = collect(&source, &groups, true, ctrl)?;
        let right = collect(&target, &groups, false, ctrl)?;
        Ok((source, target, left, right))
    };
    let Ok((source, target, left, right)) = prepare() else {
        ctrl.check()?;
        return Ok(None);
    };
    // Force the common comparison stage into forward-only mode. No partial
    // plan can include removals, isolation signatures or reverse transfers.
    let mut scan = Scan {
        ctrl,
        preview: true,
        filters: filters.matcher(),
        entries: BTreeMap::new(),
        files: 0,
        mode: JobMode::Backup,
        filter_normalized: String::new(),
        filter_row: Vec::new(),
    };
    for (path, meta) in left {
        ctrl.check()?;
        scan.insert(path, &meta, true)?;
    }
    let source_files = scan.files;
    for (path, meta) in right {
        ctrl.check()?;
        scan.insert(path, &meta, false)?;
    }
    let plan = Plan {
        source,
        target,
        verify,
        source_files,
        target_files: scan.files - source_files,
        ..Plan::default()
    };
    finish(scan, plan).map(Some)
}
