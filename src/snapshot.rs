//! Windows VSS read-only views used for occupied-file backups.
use crate::{
    core::{paths, JobMode},
    store::{err, Job, Kind, Res},
    Control,
};
use std::{
    fs, io,
    path::{Component, Path, PathBuf, Prefix},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
        Arc, Mutex, MutexGuard, TryLockError,
    },
    time::{Duration, Instant},
};

const DEVICE: &str = r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy";
const BAD_SOURCE: &str = "VSS 仅支持本机固定磁盘上的文件或子目录，请关闭快照或更换源路径";
const STALE: &str = "VSS 快照已失效或路径越界，请重新预览";
const TIMEOUT: &str = "创建 VSS 快照超时，请检查系统卷影复制服务和可用空间";
const STEP: Duration = Duration::from_millis(80);
const LIMIT: Duration = Duration::from_secs(180);

#[derive(Clone)]
struct Mapping {
    image: PathBuf,
    live: PathBuf,
    file: bool,
}
impl Mapping {
    fn original(&self, path: &Path) -> Option<PathBuf> {
        if self.file {
            if path == self.image {
                return Some(self.live.clone());
            }
            return (Some(path) == self.image.parent())
                .then(|| self.live.parent().map(Path::to_owned))
                .flatten();
        }
        let rest = path.strip_prefix(&self.image).ok()?;
        if rest
            .components()
            .any(|p| !matches!(p, Component::Normal(_)))
        {
            return None;
        }
        Some(if rest.as_os_str().is_empty() {
            self.live.clone()
        } else {
            self.live.join(rest)
        })
    }
}
static ACTIVE: Mutex<Vec<Mapping>> = Mutex::new(Vec::new());
static COUNT: AtomicUsize = AtomicUsize::new(0);
fn active() -> MutexGuard<'static, Vec<Mapping>> {
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner())
}
fn image_path(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .starts_with(DEVICE.as_bytes())
}
/// Resolve an active view to its original path for overlap checks.
pub(crate) fn live_path(path: &Path) -> PathBuf {
    if image_path(path) {
        if let Some(original) = active().iter().find_map(|m| m.original(path)) {
            return original;
        }
    }
    path.to_owned()
}
/// VSS directory entries may have a stale enumeration size while a writer is
/// active. Re-stat the object through the snapshot device before copying.
pub(crate) fn entry_metadata(entry: &fs::DirEntry) -> io::Result<fs::Metadata> {
    // Keep ordinary NTFS enumeration free of additional path allocations.
    if COUNT.load(Ordering::Acquire) != 0 {
        let path = entry.path();
        if image_path(&path) {
            return fs::symlink_metadata(path);
        }
    }
    entry.metadata()
}
fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, STALE)
}
/// Resolve only paths issued by a currently held FileFlow snapshot. A device
/// path from another process is rejected.
pub(crate) fn resolve(path: &Path) -> Option<io::Result<PathBuf>> {
    if !image_path(path) {
        return None;
    }
    let mapping = active()
        .iter()
        .find(|m| m.original(path).is_some())
        .cloned();
    Some((|| {
        let m = mapping.ok_or_else(invalid)?;
        if m.file {
            // File and its parent were checked before publishing this view.
            if paths::metadata(&m.image)?.is_none() {
                return Err(invalid());
            }
        } else {
            let mut current = m.image.clone();
            paths::check_dir(&current, false)?;
            for part in path
                .strip_prefix(&m.image)
                .map_err(|_| invalid())?
                .components()
            {
                let Component::Normal(name) = part else {
                    return Err(invalid());
                };
                paths::check_name(name)?;
                current.push(name);
                // Remote-only files may be absent locally during preview.
                paths::metadata(&current)?;
            }
        }
        Ok(path.to_owned())
    })())
}

pub(crate) struct Snapshot {
    source: String,
    _release: mpsc::Sender<()>,
}
impl Drop for Snapshot {
    fn drop(&mut self) {
        let mut list = active();
        list.retain(|m| m.image != Path::new(&self.source));
        COUNT.store(list.len(), Ordering::Release);
    }
}
fn source_parts(source: &Path) -> Res<(u8, PathBuf)> {
    let mut parts = source.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(BAD_SOURCE.into());
    };
    let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
        return Err(BAD_SOURCE.into());
    };
    if parts.next() != Some(Component::RootDir)
        || parts.as_path().as_os_str().is_empty()
        || parts.clone().any(|p| !matches!(p, Component::Normal(_)))
    {
        return Err(BAD_SOURCE.into());
    }
    Ok((drive, parts.as_path().to_owned()))
}
fn check_target(source: &Path, target: &Path) -> Res<()> {
    let a = PathBuf::from(paths::key(source).map_err(err)?);
    let b = PathBuf::from(paths::key(target).map_err(err)?);
    if a.starts_with(&b) || b.starts_with(&a) {
        return Err("VSS 源和目标不能相同或互相包含，请选择独立目录".into());
    }
    Ok(())
}
fn check_device(value: &str) -> Res<PathBuf> {
    let value = value.strip_suffix('\\').unwrap_or(value);
    let number = value.strip_prefix(DEVICE).ok_or(STALE)?;
    if number.is_empty() || !number.bytes().all(|c| c.is_ascii_digit()) {
        return Err(STALE.into());
    }
    Ok(PathBuf::from(format!(r"{value}\")))
}
impl Snapshot {
    pub(crate) fn source(&self) -> &str {
        &self.source
    }
    pub(crate) fn create(job: &Job, ctrl: &Control) -> Res<Self> {
        ctrl.check().map_err(err)?;
        if job.source.kind != Kind::Local || !matches!(job.mode, JobMode::Backup | JobMode::Full) {
            return Err("VSS 仅可用于本机源的增量备份或完整备份".into());
        }
        source_parts(Path::new(&job.source.path))?;
        let live = paths::root(Path::new(&job.source.path)).map_err(err)?;
        let (disk, tail) = source_parts(&live)?;
        if job.target.kind == Kind::Local {
            let target = paths::root(Path::new(&job.target.path)).map_err(err)?;
            check_target(&live, &target)?;
        }
        let file = paths::metadata(&live)
            .map_err(err)?
            .ok_or(BAD_SOURCE)?
            .is_file();
        let volume = native::volume(disk)?;
        let (device, release) =
            request(ctrl.cancel_flag(), move |flag| native::create(volume, flag))?;
        ctrl.check().map_err(err)?;
        let base = check_device(&device)?;
        let image = paths::checked_path(&base, &tail, false).map_err(err)?;
        let meta = paths::metadata(&image).map_err(err)?.ok_or(STALE)?;
        if meta.is_file() != file || !file && !meta.is_dir() {
            return Err(STALE.into());
        }
        let source = image.to_str().ok_or(STALE)?.to_owned();
        let mut list = active();
        if list.iter().any(|m| m.image == image) {
            return Err(STALE.into());
        }
        list.push(Mapping { image, live, file });
        COUNT.store(list.len(), Ordering::Release);
        Ok(Self {
            source,
            _release: release,
        })
    }
}
fn check(cancel: &AtomicBool, start: Instant) -> Res<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消".into());
    }
    if start.elapsed() >= LIMIT {
        return Err(TIMEOUT.into());
    }
    Ok(())
}
static CREATING: Mutex<()> = Mutex::new(());
// Keep all COM references on the same MTA worker for their lifetime, without
// blocking the UI on cleanup. Only snapshot creation needs serialization.
fn request<T>(
    cancel: Arc<AtomicBool>,
    acquire: impl FnOnce(&AtomicBool) -> Res<(String, T)> + Send + 'static,
) -> Res<(String, mpsc::Sender<()>)> {
    let started = Instant::now();
    let (tx, rx) = mpsc::sync_channel(1);
    let (release, end) = mpsc::channel();
    let flag = cancel.clone();
    std::thread::Builder::new()
        .name("FileFlow-VSS".into())
        .spawn(move || {
            let create = || {
                let _serial = loop {
                    check(&flag, started)?;
                    match CREATING.try_lock() {
                        Ok(g) => break g,
                        Err(TryLockError::Poisoned(e)) => break e.into_inner(),
                        Err(TryLockError::WouldBlock) => std::thread::sleep(STEP),
                    }
                };
                acquire(&flag)
            };
            match create() {
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
                Ok((name, _held)) => {
                    if tx.send(Ok(name)).is_ok() {
                        let _ = end.recv();
                    }
                }
            }
        })
        .map_err(|_| "无法启动 VSS 后台线程")?;
    loop {
        check(&cancel, started)?;
        match rx.recv_timeout(STEP) {
            Ok(response) => return Ok((response?, release)),
            Err(RecvTimeoutError::Disconnected) => return Err("VSS 线程异常退出".into()),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(not(windows))]
mod native {
    use super::*;
    pub(super) fn volume(_: u8) -> Res<String> {
        Err("当前系统没有 Windows VSS".into())
    }
    pub(super) fn create(_: String, _: &AtomicBool) -> Res<(String, ())> {
        Err("当前系统没有 Windows VSS".into())
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::{
        ffi::c_void,
        mem::{offset_of, size_of},
        ptr::{null, null_mut},
    };
    use windows_sys::{
        core::GUID,
        Win32::{
            Foundation::{FreeLibrary, HMODULE},
            Storage::FileSystem::{GetDriveTypeW, GetVolumeNameForVolumeMountPointW},
        },
    };

    // IVssBackupComponents has no windows-sys binding. These are the public
    // SDK interfaces in vsbackup.h (IVssBackupComponents : IUnknown) and vss.h.
    // Skipped slots are opaque pointers, never called. The context creates a
    // temporary, auto-release volume view without application writer callbacks.
    type Hr = i32;
    type Raw = *mut c_void;
    type Factory = unsafe extern "system" fn(*mut Raw) -> Hr;
    type FreeProps = unsafe extern "system" fn(*mut Prop);
    const VSS_CTX_FILE_SHARE_BACKUP: i32 = 0x10;
    const VSS_BT_COPY: i32 = 5;
    const VSS_SS_CREATED: i32 = 12;
    const PENDING: Hr = 0x42309;
    const FINISHED: Hr = 0x4230a;
    const CANCELLED: Hr = 0x4230b;
    #[repr(C)]
    struct BackupTable {
        _unknown: [Raw; 2],
        release: unsafe extern "system" fn(Raw) -> u32,
        _writer_getters: [Raw; 2],
        initialize: unsafe extern "system" fn(Raw, *const u16) -> Hr,
        set_state: unsafe extern "system" fn(Raw, bool, bool, i32, bool) -> Hr,
        _restore_writers_and_xml: [Raw; 28],
        set_context: unsafe extern "system" fn(Raw, i32) -> Hr,
        start_set: unsafe extern "system" fn(Raw, *mut GUID) -> Hr,
        add_volume: unsafe extern "system" fn(Raw, *mut u16, GUID, *mut GUID) -> Hr,
        do_snapshot: unsafe extern "system" fn(Raw, *mut Raw) -> Hr,
        _management: [Raw; 3],
        properties: unsafe extern "system" fn(Raw, GUID, *mut Prop) -> Hr,
    }
    #[repr(C)]
    struct AsyncTable {
        _unknown: [Raw; 2],
        release: unsafe extern "system" fn(Raw) -> u32,
        cancel: unsafe extern "system" fn(Raw) -> Hr,
        _wait: Raw,
        query_status: unsafe extern "system" fn(Raw, *mut Hr, *mut i32) -> Hr,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Prop {
        id: GUID,
        set: GUID,
        count: i32,
        device: *const u16,
        original: *const u16,
        _other_names: [*const u16; 4],
        provider: GUID,
        attributes: i32,
        timestamp: i64,
        status: i32,
    }
    const _: () = {
        let p = size_of::<Raw>();
        assert!(offset_of!(BackupTable, initialize) == 5 * p);
        assert!(offset_of!(BackupTable, set_context) == 35 * p);
        assert!(offset_of!(BackupTable, properties) == 42 * p);
        assert!(offset_of!(AsyncTable, query_status) == 5 * p);
        if p == 8 {
            assert!(offset_of!(Prop, device) == 40);
            assert!(offset_of!(Prop, status) == 120);
            assert!(size_of::<Prop>() == 128);
        }
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: Raw, flags: u32) -> HMODULE;
        fn GetProcAddress(module: HMODULE, name: *const u8) -> Raw;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(reserved: Raw, model: u32) -> Hr;
        fn CoUninitialize();
    }

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: only created on a successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
    struct Api(HMODULE);
    impl Drop for Api {
        fn drop(&mut self) {
            // SAFETY: matched to one successful LoadLibraryExW.
            unsafe { FreeLibrary(self.0) };
        }
    }
    pub(super) struct Session {
        raw: Raw,
        _api: Api,
        _apartment: Apartment,
    }
    impl Session {
        fn table(&self) -> &BackupTable {
            // SAFETY: this is a live IVssBackupComponents returned by the
            // documented CreateVssBackupComponents inline wrapper's entry point.
            unsafe { &**self.raw.cast::<*const BackupTable>() }
        }
    }
    impl Drop for Session {
        fn drop(&mut self) {
            // Releasing this requester frees only this nonpersistent view.
            // SAFETY: the factory gave us one reference on this same thread.
            unsafe { (self.table().release)(self.raw) };
        }
    }
    struct Operation(Raw);
    impl Operation {
        fn table(&self) -> &AsyncTable {
            // SAFETY: DoSnapshotSet returns a live IVssAsync reference.
            unsafe { &**self.0.cast::<*const AsyncTable>() }
        }
        fn wait(&self, flag: &AtomicBool) -> Res<()> {
            let start = Instant::now();
            loop {
                if let Err(e) = check(flag, start) {
                    // SAFETY: this operation belongs to the current request.
                    unsafe { (self.table().cancel)(self.0) };
                    return Err(e);
                }
                let mut status = PENDING;
                // SAFETY: the status output is writable, pReserved must be null.
                hr(unsafe { (self.table().query_status)(self.0, &mut status, null_mut()) })?;
                match status {
                    FINISHED | 0 => return Ok(()),
                    CANCELLED => return Err("VSS 已取消创建快照".into()),
                    PENDING => std::thread::sleep(STEP),
                    value => {
                        hr(value)?;
                        return Err(STALE.into());
                    }
                }
            }
        }
    }
    impl Drop for Operation {
        fn drop(&mut self) {
            // SAFETY: owned reference, released once.
            unsafe { (self.table().release)(self.0) };
        }
    }

    fn hr(result: Hr) -> Res<()> {
        if result >= 0 {
            return Ok(());
        }
        let hint = match result as u32 {
            0x80070005 | 0x80070522 => "请使用管理员权限运行，或关闭任务的 VSS 快照",
            0x8004230c | 0x8004230e => "所选卷不支持快照，请更换源或关闭 VSS",
            0x80042316 => "另一个程序正在创建快照，请稍后重新预览",
            0x8004231f => "快照空间不足，请检查系统卷与源卷的可用空间",
            0x80042317 => "已达到系统快照数量上限，请联系管理员检查",
            _ => "请检查 Windows 卷影复制服务、卷格式和访问权限",
        };
        Err(format!("VSS 创建失败（0x{:08X}），{hint}", result as u32))
    }

    pub(super) fn volume(drive: u8) -> Res<Vec<u16>> {
        let mount = [drive as u16, b':' as u16, b'\\' as u16, 0];
        let mut volume = vec![0; 64];
        // SAFETY: the mount point is a NUL-terminated drive root. Require a
        // fixed disk with a real mount point and obtain its stable volume ID.
        unsafe {
            if GetDriveTypeW(mount.as_ptr()) != 3
                || GetVolumeNameForVolumeMountPointW(
                    mount.as_ptr(),
                    volume.as_mut_ptr(),
                    volume.len() as u32,
                ) == 0
            {
                return Err(BAD_SOURCE.into());
            }
        }
        Ok(volume)
    }

    unsafe fn wide(p: *const u16) -> Res<String> {
        if p.is_null() {
            return Err(STALE.into());
        }
        // SAFETY: the SDK guarantees a NUL-terminated string for these fields
        // until VssFreeSnapshotProperties is called on the parent structure.
        unsafe {
            for n in 0..512 {
                if *p.add(n) == 0 {
                    return String::from_utf16(std::slice::from_raw_parts(p, n))
                        .map_err(|_| STALE.into());
                }
            }
        }
        Err(STALE.into())
    }

    fn same(a: GUID, b: GUID) -> bool {
        a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
    }
    pub(super) fn create(mut volume: Vec<u16>, flag: &AtomicBool) -> Res<(String, Session)> {
        let start = Instant::now();
        // SAFETY: use MTA on this private thread. VSS is loaded only when
        // selected, from System32 (LOAD_LIBRARY_SEARCH_SYSTEM32). Resolve
        // exactly the two Windows SDK entry points declared in vsbackup.h.
        let (api, apartment, factory, free) = unsafe {
            hr(CoInitializeEx(null_mut(), 0))?;
            let apartment = Apartment;
            let library: Vec<_> = "vssapi.dll\0".encode_utf16().collect();
            let raw = LoadLibraryExW(library.as_ptr(), null_mut(), 0x800);
            if raw.is_null() {
                return Err("系统缺少 VSS 组件，请检查 Windows 卷影复制服务".into());
            }
            let api = Api(raw);
            let factory = GetProcAddress(raw, b"CreateVssBackupComponentsInternal\0".as_ptr());
            let free = GetProcAddress(raw, b"VssFreeSnapshotPropertiesInternal\0".as_ptr());
            if factory.is_null() || free.is_null() {
                return Err("此 Windows 版本缺少 VSS 接口".into());
            }
            (
                api,
                apartment,
                std::mem::transmute::<Raw, Factory>(factory),
                std::mem::transmute::<Raw, FreeProps>(free),
            )
        };
        let mut raw = null_mut();
        // SAFETY: valid IVssBackupComponents** output.
        hr(unsafe { factory(&mut raw) })?;
        if raw.is_null() {
            return Err(STALE.into());
        }
        let session = Session {
            raw,
            _api: api,
            _apartment: apartment,
        };
        let table = session.table();
        let mut set = GUID::default();
        let mut id = GUID::default();
        let mut pending = null_mut();
        check(flag, start)?;
        // SAFETY: all calls use the same valid backup interface on this MTA
        // thread. Volume is a writable NUL-terminated GUID path with trailing
        // separator from GetVolumeNameForVolumeMountPointW. No writer callbacks.
        unsafe {
            hr((table.initialize)(raw, null()))?;
            hr((table.set_context)(raw, VSS_CTX_FILE_SHARE_BACKUP))?;
            hr((table.set_state)(raw, false, false, VSS_BT_COPY, false))?;
            hr((table.start_set)(raw, &mut set))?;
            hr((table.add_volume)(
                raw,
                volume.as_mut_ptr(),
                GUID::default(),
                &mut id,
            ))?;
            check(flag, start)?;
            hr((table.do_snapshot)(raw, &mut pending))?;
        }
        if pending.is_null() {
            return Err(STALE.into());
        }
        Operation(pending).wait(flag)?;
        let mut prop = Prop::default();
        // SAFETY: the SDK allocates the strings on success, freed exactly
        // once here even if a provider returns unexpected properties.
        let device = unsafe {
            hr((table.properties)(raw, id, &mut prop))?;
            let valid = same(prop.id, id)
                && same(prop.set, set)
                && prop.count == 1
                && prop.status == VSS_SS_CREATED
                && prop.attributes & (0x01 | 0x08) == 0
                && wide(prop.original).is_ok_and(|value| {
                    String::from_utf16_lossy(&volume)
                        .trim_end_matches('\0')
                        .eq_ignore_ascii_case(&value)
                });
            let result = if valid {
                wide(prop.device)
            } else {
                Err(STALE.into())
            };
            free(&mut prop);
            result?
        };
        Ok((device, session))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[repr(C)]
        struct Stub {
            table: *const AsyncTable,
            pending: bool,
            cancelled: bool,
            released: bool,
        }
        unsafe extern "system" fn cancel(p: Raw) -> Hr {
            unsafe { (*p.cast::<Stub>()).cancelled = true };
            0
        }
        unsafe extern "system" fn release(p: Raw) -> u32 {
            unsafe { (*p.cast::<Stub>()).released = true };
            0
        }
        unsafe extern "system" fn query(p: Raw, hr: *mut Hr, _: *mut i32) -> Hr {
            let stub = unsafe { &mut *p.cast::<Stub>() };
            unsafe { *hr = if stub.pending { PENDING } else { FINISHED } };
            stub.pending = false;
            0
        }

        #[test]
        fn async_snapshot_poll_release_and_cancel() {
            let table = AsyncTable {
                _unknown: [null_mut(); 2],
                release,
                cancel,
                _wait: null_mut(),
                query_status: query,
            };
            for is_cancelled in [false, true] {
                let mut stub = Stub {
                    table: &table,
                    pending: true,
                    cancelled: false,
                    released: false,
                };
                let result = Operation(std::ptr::addr_of_mut!(stub).cast())
                    .wait(&AtomicBool::new(is_cancelled));
                assert_eq!(result.is_err(), is_cancelled);
                assert_eq!(stub.pending, is_cancelled);
                assert_eq!(stub.cancelled, is_cancelled);
                assert!(stub.released);
            }
        }

        #[test]
        fn useful_errors_on_deny_and_low_storage() {
            assert!(hr(0x80070005u32 as i32).unwrap_err().contains("管理员"));
            assert!(hr(0x8004231fu32 as i32).unwrap_err().contains("空间"));
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn mount_paths_and_unauthorized_device_rejection() {
        for value in [r"C:\我的 数据\素材", r"\\?\C:\我的 数据\素材"] {
            let (drive, tail) = source_parts(Path::new(value)).unwrap();
            assert_eq!(drive, b'C');
            assert_eq!(tail, Path::new(r"我的 数据\素材"));
        }
        for bad in [
            r"C:\",
            r"\\server\share\素材",
            r"\\.\C:\目录",
            r"C:\x\..\a",
            "C:dir",
            "目录",
        ] {
            assert!(source_parts(Path::new(bad)).is_err(), "{bad}");
        }
        let valid = format!("{DEVICE}42");
        assert!(check_device(&valid).is_ok());
        assert!(check_device(&format!(r"{valid}\")).is_ok());
        for value in [
            DEVICE,
            r"\\?\GLOBALROOT\Device\Harddisk0",
            &format!(r"{valid}\Other"),
        ] {
            assert!(check_device(value).is_err());
        }
        // No real device is queried when an active lease is missing.
        assert!(resolve(Path::new(&valid)).unwrap().is_err());
        assert!(resolve(Path::new(r"C:\x")).is_none());
        assert!(check_target(Path::new(r"C:\DATA"), Path::new(r"C:\data\子目录")).is_err());
        assert!(check_target(Path::new(r"C:\DATA"), Path::new(r"C:\DATA2")).is_ok());
    }

    #[test]
    fn mapping_allows_only_source_and_selected_file_parent() {
        let base = check_device(&format!("{DEVICE}9645321")).unwrap();
        let m = Mapping {
            image: base.join(r"素材\源"),
            live: PathBuf::from(r"\\?\C:\素材\源"),
            file: false,
        };
        assert_eq!(
            m.original(&m.image.join(r"子目录\音效.wav")),
            Some(m.live.join(r"子目录\音效.wav"))
        );
        assert!(m.original(&base.join(r"素材\源2")).is_none());
        assert!(m.original(&base.join(r"素材\源\..\越界")).is_none());
        let file = Mapping { file: true, ..m };
        assert_eq!(
            file.original(file.image.parent().unwrap()),
            Some(file.live.parent().unwrap().to_owned())
        );
        assert!(file
            .original(&file.image.with_file_name("其他.txt"))
            .is_none());
        assert!(file.original(&file.image.join("其他.txt")).is_none());
        let (release, disconnected) = mpsc::channel();
        let view = Snapshot {
            source: file.image.to_str().unwrap().to_string(),
            _release: release,
        };
        active().push(file.clone());
        assert_eq!(live_path(&file.image), file.live);
        drop(view);
        assert!(disconnected.recv().is_err());
        assert_eq!(live_path(&file.image), file.image);
        assert!(resolve(&file.image).unwrap().is_err());
    }

    #[test]
    fn rejects_unsupported_requests_before_contacting_vss() {
        let mut job = Job::default();
        let ctrl = Control::default();
        for mode in [JobMode::Mirror, JobMode::TwoWay] {
            job.mode = mode;
            assert!(Snapshot::create(&job, &ctrl)
                .err()
                .unwrap()
                .contains("增量备份"));
        }
        job.mode = JobMode::Full;
        job.source.kind = Kind::Remote;
        assert!(Snapshot::create(&job, &ctrl)
            .err()
            .unwrap()
            .contains("本机源"));
        job.source.kind = Kind::Local;
        job.source.path = r"\\server\share".into();
        assert_eq!(Snapshot::create(&job, &ctrl).err().unwrap(), BAD_SOURCE);
        ctrl.cancel();
        assert_eq!(Snapshot::create(&job, &ctrl).err().unwrap(), "已取消");
    }

    #[test]
    fn isolated_occupied_source_with_frozen_preview_and_release() {
        use crate::{engine, store::End};
        use std::os::windows::fs::OpenOptionsExt;
        // Hold the live file with zero sharing. The snapshot provider is
        // simulated by a second directory. Never activate VSS in a test.
        let base = std::env::temp_dir().join(format!(
            "FileFlow VSS 模拟-{}-{}",
            std::process::id(),
            crate::core::now_stamp()
        ));
        fs::create_dir(&base).unwrap();
        let data = base.join("data");
        let live = base.join("live");
        let image = base.join("view");
        let target = base.join("target");
        for p in [&data, &live, &image] {
            fs::create_dir(p).unwrap();
        }
        let name = "写入 中文.txt";
        let locked_path = live.join(name);
        let frozen_path = image.join(name);
        fs::write(&locked_path, b"new").unwrap();
        fs::write(&frozen_path, b"frozen").unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&locked_path)
            .unwrap();
        let local = |p: &Path| End::local(p.to_str().unwrap().to_owned());
        let job = Job {
            source: local(&locked_path),
            target: local(&target),
            verify: true,
            vss: true,
            ..Default::default()
        };
        assert!(paths::open_read(&locked_path).is_err());
        engine::validate(&data, &job).unwrap();
        let canonical = paths::root(&locked_path).unwrap();
        source_parts(&canonical).unwrap();
        assert!(paths::metadata(&canonical).unwrap().unwrap().is_file());

        let (release, done) = mpsc::channel();
        let snapshot = Snapshot {
            source: frozen_path.to_str().unwrap().into(),
            _release: release,
        };
        let mut preview = job.clone();
        preview.vss = false;
        preview.source.path = snapshot.source().into();
        let ctrl = Control::default();
        let frozen = engine::preview(&data, &preview, &ctrl).unwrap();
        let plan = engine::Plan::Snapshot(snapshot, Box::new(frozen));
        assert!(plan.scan_summary().contains("VSS"));
        assert_eq!(plan.totals().count, 1);
        engine::run(&data, &job, Some(plan), &ctrl).unwrap();
        assert_eq!(done.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert_eq!(fs::read(target.join(name)).unwrap(), b"frozen");
        drop(lock);
        assert_eq!(fs::read(locked_path).unwrap(), b"new");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn preview_owns_requester_on_worker_through_execution() {
        // A non-Send marker simulates a thread-bound COM reference.
        struct Held(mpsc::Sender<std::thread::ThreadId>, std::rc::Rc<()>);
        impl Drop for Held {
            fn drop(&mut self) {
                let _ = self.0.send(std::thread::current().id());
                assert_eq!(std::rc::Rc::strong_count(&self.1), 1);
            }
        }
        let make = || {
            let (tx, rx) = mpsc::channel();
            let (_, keep) = request(Arc::new(AtomicBool::new(false)), move |_| {
                tx.send(std::thread::current().id()).unwrap();
                Ok(("temporary".into(), Held(tx, std::rc::Rc::new(()))))
            })
            .unwrap();
            let worker = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_ne!(worker, std::thread::current().id());
            (keep, worker, rx)
        };
        let (first, first_worker, one) = make();
        let (second, second_worker, two) = make();
        assert!(one.try_recv().is_err());
        drop(first);
        assert_eq!(
            one.recv_timeout(Duration::from_secs(5)).unwrap(),
            first_worker
        );
        assert!(two.try_recv().is_err());
        drop(second);
        assert_eq!(
            two.recv_timeout(Duration::from_secs(5)).unwrap(),
            second_worker
        );
        assert!(request(Arc::new(AtomicBool::new(true)), |_| Ok((String::new(), ()))).is_err());
        assert_eq!(
            request::<()>(Arc::new(AtomicBool::new(false)), |_| Err("模拟拒绝".into()))
                .unwrap_err(),
            "模拟拒绝"
        );
    }
}
