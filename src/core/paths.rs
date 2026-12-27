use super::*;
use std::path::Component;
pub(crate) fn check_name(name: &std::ffi::OsStr) -> io::Result<()> {
    let name = name
        .to_str()
        .ok_or_else(|| invalid("文件名不能表示为 Unicode"))?;
    let base = name.split('.').next().unwrap_or_default().trim_end();
    let device = match base.len() {
        3 => ["CON", "PRN", "AUX", "NUL"]
            .iter()
            .any(|s| base.eq_ignore_ascii_case(s)),
        4 | 5 => base.get(..3).is_some_and(|prefix| {
            (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
                && matches!(
                    &base[3..],
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
        }),
        6 => base.eq_ignore_ascii_case("CONIN$"),
        7 => base.eq_ignore_ascii_case("CONOUT$"),
        _ => false,
    };
    if device
        || name.ends_with(['.', ' '])
        || name.bytes().any(|c| {
            matches!(
                c,
                0..=31 | b':' | b'*' | b'?' | b'"' | b'<' | b'>' | b'|' | b'\\' | b'/'
            )
        })
    {
        return Err(invalid(format!("Windows 文件名无效或含保留名称：{name}")));
    }
    Ok(())
}

pub(crate) fn reserved(relative: &Path) -> bool {
    relative.components().any(|c| {
        let name = c.as_os_str();
        name.eq_ignore_ascii_case(TRASH) || name.eq_ignore_ascii_case(PARTS)
    })
}

pub(crate) fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FileType::is_symlink alone misses junctions and other reparse points.
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

pub(crate) fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if is_link(&meta) => Err(invalid("路径包含符号链接或目录联接，已停止以防越界")),
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

// Inspect each component before canonicalizing. Never create directories during preview.
pub(crate) fn root(path: &Path) -> io::Result<PathBuf> {
    if let Some(result) = crate::snapshot::resolve(path) {
        return result;
    }
    if path.as_os_str().is_empty() {
        return Err(invalid("请选择源路径和目标目录"));
    }
    let abs = std::path::absolute(path)?;
    let mut existing = PathBuf::new();
    let mut tail = PathBuf::new();
    for component in abs.components() {
        let part = component.as_os_str();
        if let Component::Normal(name) = component {
            check_name(name)?;
        }
        #[cfg(windows)]
        if let Component::Prefix(prefix) = component {
            use std::path::Prefix;
            if matches!(prefix.kind(), Prefix::DeviceNS(_) | Prefix::Verbatim(_)) {
                return Err(invalid("不支持设备命名空间路径"));
            }
        }
        if matches!(component, Component::ParentDir) {
            return Err(invalid("请使用不含 .. 的完整路径"));
        }
        if !tail.as_os_str().is_empty() {
            tail.push(part);
        } else {
            existing.push(part);
            if matches!(component, Component::Normal(_)) && metadata(&existing)?.is_none() {
                existing.pop();
                tail.push(part);
            }
        }
    }
    let mut resolved = fs::canonicalize(existing)?;
    if !tail.as_os_str().is_empty() {
        resolved.push(tail);
    }
    Ok(resolved)
}

pub(crate) fn key(path: &Path) -> io::Result<String> {
    Ok(path
        .to_str()
        .ok_or_else(|| invalid("文件名不能表示为 Unicode，已停止预览"))?
        .to_uppercase())
}

pub(crate) fn check_dir(path: &Path, create: bool) -> io::Result<()> {
    match metadata(path)? {
        Some(meta) if meta.is_dir() => Ok(()),
        Some(_) => Err(invalid("路径中存在同名文件，无法作为文件夹使用")),
        None if create => {
            if let Err(error) = fs::create_dir(path) {
                // Concurrent workers may create the same directory.
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
            check_dir(path, false)
        }
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "目录已消失或设备已断开，请重新预览",
        )),
    }
}

pub(crate) fn prepare_root(path: &Path) -> io::Result<()> {
    if root(path)? != path {
        return Err(stale());
    }
    let mut missing = Vec::new();
    let mut current = path;
    while metadata(current)?.is_none() {
        missing.push(current);
        current = current
            .parent()
            .ok_or_else(|| invalid("找不到可用的目标目录"))?;
    }
    check_dir(current, false)?;
    for dir in missing.into_iter().rev() {
        check_dir(dir, true)?;
    }
    Ok(())
}

pub(crate) fn checked_path(root: &Path, relative: &Path, create: bool) -> io::Result<PathBuf> {
    check_dir(root, false)?;
    let mut path = root.to_path_buf();
    let mut parts = relative.components().peekable();
    if parts.peek().is_none() {
        return Err(invalid("相对文件路径不能为空"));
    }
    while let Some(part) = parts.next() {
        let Component::Normal(part) = part else {
            return Err(invalid("文件的相对路径无效"));
        };
        check_name(part)?;
        path.push(part);
        if parts.peek().is_some() {
            check_dir(&path, create)?;
        }
    }
    Ok(path)
}

#[cfg(windows)]
pub(crate) fn publish(path: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let from = wide(path);
    let to = wide(destination);
    // SAFETY: NUL-terminated buffers live until the call returns. No replace and
    // no cross-volume fallback, so a newly created destination always wins.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub(crate) fn publish(path: &Path, destination: &Path) -> io::Result<()> {
    fs::hard_link(path, destination)?;
    fs::remove_file(path)
}

pub(crate) fn check_single_link(file: &File) -> io::Result<()> {
    #[cfg(windows)]
    let links = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file owns a valid handle and info is writable.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        info.nNumberOfLinks
    };
    #[cfg(not(windows))]
    let links = {
        use std::os::unix::fs::MetadataExt;
        file.metadata()?.nlink()
    };
    if links != 1 {
        return Err(invalid("发现临时文件硬链接，已停止续传"));
    }
    Ok(())
}

pub(crate) fn open_read(path: &Path) -> io::Result<File> {
    open_read_meta(path).map(|(f, _)| f)
}

pub(super) fn open_read_meta(path: &Path) -> io::Result<(File, fs::Metadata)> {
    open_read_policy(path, true)
}

/// Only task input handles honor the sharing option. Temporary files,
/// archived destinations and version checks keep their strict sharing policy.
pub(crate) fn open_source(path: &Path, ctrl: &Control) -> io::Result<File> {
    open_source_meta(path, ctrl).map(|(f, _)| f)
}

pub(crate) fn open_source_meta(path: &Path, ctrl: &Control) -> io::Result<(File, fs::Metadata)> {
    open_read_policy(path, ctrl.deny_write())
}

fn open_read_policy(path: &Path, deny_write: bool) -> io::Result<(File, fs::Metadata)> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        // Never allow a delete/rename under a live read handle. Sharing
        // writes cannot override an editor's exclusive sharing mode.
        let share = if deny_write {
            FILE_SHARE_READ
        } else {
            FILE_SHARE_READ | FILE_SHARE_WRITE
        };
        opts.share_mode(share)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let f = opts.open(path)?;
    let meta = f.metadata()?;
    if is_link(&meta) {
        return Err(stale());
    }
    Ok((f, meta))
}

#[cfg(all(test, windows))]
mod sharing_tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn task_source_allows_opt_in_writers_but_respects_exclusive_handles() {
        let path = std::env::temp_dir().join(format!(
            "FileFlow 共享读取 {:016x}.bin",
            getrandom::u64().unwrap()
        ));
        let writer = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .unwrap();
        let ctrl = Control::default();
        assert!(ctrl.deny_write());
        assert!(crate::control::locked(
            &open_source(&path, &ctrl).unwrap_err()
        ));
        ctrl.configure(
            &Default::default(),
            &crate::store::Job {
                deny_write: false,
                ..Default::default()
            },
        );
        let input = open_source(&path, &ctrl).unwrap();
        assert!(open_read(&path).is_err());
        drop(writer);
        let other_writer = OpenOptions::new().write(true).open(&path).unwrap();
        assert!(fs::remove_file(&path).is_err());
        drop(other_writer);
        drop(input);
        let exclusive = OpenOptions::new()
            .write(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(crate::control::locked(
            &open_source(&path, &ctrl).unwrap_err()
        ));
        drop(exclusive);
        let strict = open_source(&path, &Control::default()).unwrap();
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        drop(strict);
        fs::remove_file(&path).unwrap();
    }
}
