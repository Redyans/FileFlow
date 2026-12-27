//! Fast publication of small new files on local NTFS volumes only.
//! The complete source fits in a worker's existing buffer. During the write the
//! destination has no sharing rights and is already marked for deletion. Closing
//! the handle early (including on cancellation) discards the incomplete file.
use super::*;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use windows_sys::Win32::Storage::FileSystem::{
    FileDispositionInfo, GetDriveTypeW, GetVolumeInformationW, SetFileInformationByHandle, DELETE,
    FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
};

pub(super) fn available(root: &Path) -> bool {
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = root.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    let drive = [letter as u16, b':' as u16, b'\\' as u16, 0];
    let mut name = [0u16; 32];
    const REMOVABLE: u32 = 2;
    const FIXED: u32 = 3;
    // SAFETY: drive is NUL terminated. Only name receives output.
    unsafe {
        if !matches!(GetDriveTypeW(drive.as_ptr()), REMOVABLE | FIXED) {
            return false;
        }
        if GetVolumeInformationW(
            drive.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        ) == 0
        {
            return false;
        }
    }
    name.starts_with(&[b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0])
}

fn pending(file: &File, value: bool) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: value };
    // SAFETY: we own the exclusive handle, with DELETE permission. The structure
    // remains live throughout this synchronous operation.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::addr_of!(info).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn exclusive(path: &Path) -> io::Result<File> {
    create_marked(path, |file| pending(file, true))
}

fn create_marked(path: &Path, mark: impl FnOnce(&File) -> io::Result<()>) -> io::Result<File> {
    let file = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .access_mode(DELETE | FILE_GENERIC_READ | FILE_GENERIC_WRITE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if let Err(error) = mark(&file) {
        // No source bytes were written. Retry via the still-exclusive handle.
        // Never unlink by name after the handle closes; it may already be a new file.
        if pending(&file, true).is_err() {
            return Err(invalid(format!(
                "无法为新文件设置自动清理标记（{error}），已停止，目标可能留有空文件"
            )));
        }
        return Err(error);
    }
    Ok(file)
}

pub(super) fn copy_new(
    input: &mut File,
    target: &Path,
    entry: &FileEntry,
    buffer: &mut [u8],
    verify: bool,
    ctrl: &Control,
) -> io::Result<()> {
    let len = entry.file.size as usize;
    input.read_exact(&mut buffer[..len])?;
    entry.file.check(&input.metadata()?)?;
    ctrl.check()?;
    // Pace before exclusive creation so a slow worker never leaves a newly
    // visible locked file waiting for its rate-limit budget.
    ctrl.pace_local(entry.file.size)?;
    let path = checked_path(target, &entry.relative, true)?;
    let out = exclusive(&path)?;
    write_new(out, &entry.file, buffer, verify, ctrl)
}

fn write_new(
    mut out: File,
    state: &Snapshot,
    buffer: &mut [u8],
    verify: bool,
    ctrl: &Control,
) -> io::Result<()> {
    let len = state.size as usize;
    let hash = (verify || state.digest.is_some()).then(|| blake3::hash(&buffer[..len]));
    if state
        .digest
        .as_deref()
        .is_some_and(|expected| Some(expected) != hash.as_ref())
    {
        return Err(stale());
    }
    out.write_all(&buffer[..len])?;
    out.flush()?;
    if out.metadata()?.len() != state.size {
        return Err(invalid("文件大小校验失败"));
    }
    if let Some(hash) = hash.filter(|_| verify) {
        out.rewind()?;
        if digest(&mut out, buffer, ctrl)? != hash {
            return Err(invalid("BLAKE3 内容校验失败"));
        }
    }
    ctrl.check()?;
    // Set the source timestamp only after all bytes and optional verification
    // have succeeded. A premature loss of power must not fake a completed copy.
    out.set_modified(state.modified)?;
    pending(&out, false)?;
    ctrl.add(state.size);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_write_and_failed_initial_mark_leave_no_output() {
        let dir = std::env::temp_dir();
        if !available(&dir) {
            return;
        }
        let path = dir.join(format!(
            "FileFlow cancelled NTFS {}-{}.tmp",
            std::process::id(),
            now_stamp()
        ));
        assert!(create_marked(&path, |_| Err(io::Error::other("simulated failure"))).is_err());
        assert!(!path.exists());
        let meta = Snapshot {
            size: 1024,
            modified: SystemTime::now() - Duration::from_secs(30),
            digest: None,
        };
        let ctrl = Control::default();
        ctrl.cancel();
        for verify in [false, true] {
            let out = exclusive(&path).unwrap();
            let e = write_new(out, &meta, &mut [17; 1024], verify, &ctrl).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::Interrupted);
            assert!(!path.exists());
            assert_eq!(ctrl.progress().1, 0);
        }
        let ctrl = Control::default();
        let out = exclusive(&path).unwrap();
        write_new(out, &meta, &mut [42; 1024], true, &ctrl).unwrap();
        meta.check(&fs::metadata(&path).unwrap()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), [42u8; 1024]);
        assert_eq!(ctrl.progress().1, 1024);
        fs::remove_file(&path).unwrap();
    }
    #[test]
    fn fast_path_refuses_remote_or_relative_paths() {
        for p in [
            r"\\some-host\shared\file",
            r"\\?\UNC\some-host\shared\file",
            r"\\.\pipe\file",
            r"relative\file",
        ] {
            assert!(!available(Path::new(p)));
        }
    }

    #[test]
    fn exclusive_write_drops_on_error_and_never_opens_existing_files() {
        let dir = std::env::temp_dir();
        if !available(&dir) {
            return;
        }
        let path = dir.join(format!(
            "FileFlow NTFS {}-{}.tmp",
            std::process::id(),
            now_stamp()
        ));
        {
            let mut out = exclusive(&path).unwrap();
            out.write_all(b"partial").unwrap();
            assert!(File::open(&path).is_err());
            assert!(exclusive(&path).is_err());
        }
        assert!(!path.exists());
        fs::write(&path, b"existing").unwrap();
        assert!(exclusive(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"existing");
        fs::remove_file(&path).unwrap();
    }
}
