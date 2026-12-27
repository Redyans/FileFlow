use crate::store::{err, Res};
use std::{
    fs, io,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, FILETIME, HANDLE, SYSTEMTIME,
    },
    Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    },
    System::{
        SystemInformation::GetLocalTime,
        Threading::CreateMutexW,
        Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    },
};
use winreg::{
    enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE},
    RegKey,
};
pub fn protect(bytes: &[u8], save: bool) -> Res<Vec<u8>> {
    if bytes.is_empty() || bytes.len() > 4 * 1024 * 1024 {
        return Err("无效的连接数据".into());
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut _,
    };
    let mut blob = CRYPT_INTEGER_BLOB::default();
    // DPAPI 使用当前用户身份，禁止在工作线程上弹出凭据窗口。
    unsafe {
        let ok = if save {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut blob,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut blob,
            )
        };
        if ok == 0 {
            return Err(
                "无法保护或读取连接。请使用原 Windows 账户，或备份连接文件并重新授权".into(),
            );
        }
        let result = std::slice::from_raw_parts(blob.pbData, blob.cbData as usize).to_vec();
        LocalFree(blob.pbData.cast());
        Ok(result)
    }
}
pub struct Instance(HANDLE, fs::File);
impl Instance {
    pub fn acquire(dir: &Path) -> Res<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        #[cfg(not(feature = "validation"))]
        let id = "Local\\FileFlow.Singleton.v1\0";
        #[cfg(feature = "validation")]
        let id = "Local\\FileFlow.Validation.Singleton.v1\0";
        let name: Vec<u16> = id.encode_utf16().collect();
        unsafe {
            let h = CreateMutexW(null(), 0, name.as_ptr());
            if h.is_null() {
                return Err(err(io::Error::last_os_error()));
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(h);
                return Err("FileFlow 已在运行".into());
            }
            match fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(0)
                .open(dir.join("instance.lock"))
            {
                Ok(file) => Ok(Self(h, file)),
                Err(_) => {
                    CloseHandle(h);
                    Err("数据目录正在使用，请检查后台服务".into())
                }
            }
        }
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
        let _ = &self.1;
    }
}
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub enum Startup {
    Off,
    On,
    Moved,
}
fn startup_at(key: &str, exe: &Path, change: Option<bool>) -> io::Result<Startup> {
    let hk = RegKey::predef(HKEY_CURRENT_USER);
    let command = format!("\"{}\" --autostart", exe.display());
    if change == Some(true) {
        hk.create_subkey(key)?.0.set_value("FileFlow", &command)?;
    }
    let read = || -> io::Result<String> {
        hk.open_subkey_with_flags(key, KEY_READ)?
            .get_value("FileFlow")
    };
    match read() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Startup::Off),
        Err(e) => Err(e),
        Ok(_) if change == Some(false) => {
            hk.open_subkey_with_flags(key, KEY_SET_VALUE)?
                .delete_value("FileFlow")?;
            Ok(Startup::Off)
        }
        Ok(text) if text.eq_ignore_ascii_case(&command) => Ok(Startup::On),
        Ok(_) => Ok(Startup::Moved),
    }
}
pub fn startup(change: Option<bool>) -> Res<Startup> {
    startup_at(RUN, &std::env::current_exe().map_err(err)?, change).map_err(err)
}
pub fn now() -> SYSTEMTIME {
    let mut t = SYSTEMTIME::default();
    unsafe { GetLocalTime(&mut t) };
    t
}

// Keep one immutable, demand-paged copy of the system font across GUI sessions.
// The open file allows Windows to replace the font but denies in-place writes.
pub(crate) struct FontView {
    _file: fs::File,
    view: windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
}
// SAFETY: this struct owns the read-only view, has no thread affinity and
// exposes only shared slices whose lifetimes are tied to the view.
unsafe impl Send for FontView {}
unsafe impl Sync for FontView {}
impl FontView {
    pub fn open(path: &Path) -> Option<Self> {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::{
            Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ},
            System::Memory::{CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY},
        };
        let file = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(path)
            .ok()?;
        let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
        if !(1..=128 * 1024 * 1024).contains(&len) {
            return None;
        }
        // SAFETY: the live file is read-only. The view holds the section
        // reference independently of the temporary mapping handle.
        unsafe {
            let map = CreateFileMappingW(file.as_raw_handle(), null(), PAGE_READONLY, 0, 0, null());
            if map.is_null() {
                return None;
            }
            let view = MapViewOfFile(map, FILE_MAP_READ, 0, 0, len);
            CloseHandle(map);
            if view.Value.is_null() {
                return None;
            }
            Some(Self {
                _file: file,
                view,
                len,
            })
        }
    }
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: valid read-only mapping of exactly len bytes until drop.
        unsafe { std::slice::from_raw_parts(self.view.Value.cast(), self.len) }
    }
}
impl Drop for FontView {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::Memory::UnmapViewOfFile(self.view);
        }
    }
}

/// Only used on dedicated, short-lived scan or copy threads. Windows resets
/// their scheduling priorities when the thread terminates.
pub(crate) fn lower_worker_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
    };
    // SAFETY: pseudo-handle for this worker only. Unsupported priority is optional.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Pressure {
    ticks: Option<(u64, u64)>,
}
impl Pressure {
    fn busy(&mut self, idle: u64, total: u64, memory: u32) -> bool {
        let last = self.ticks.replace((idle, total));
        memory >= 90
            || last.is_some_and(|(i, t)| {
                total > t && idle >= i && (idle - i).saturating_mul(10) < total - t
            })
    }
    pub fn sample(&mut self) -> bool {
        use windows_sys::Win32::System::{
            SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
            Threading::GetSystemTimes,
        };
        let [mut idle, mut kernel, mut user] = [FILETIME::default(); 3];
        let mut mem = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: caller provides correctly sized output structs.
        unsafe {
            if GetSystemTimes(&mut idle, &mut kernel, &mut user) == 0 {
                return false;
            }
            GlobalMemoryStatusEx(&mut mem);
        }
        let ticks = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
        self.busy(ticks(idle), ticks(kernel) + ticks(user), mem.dwMemoryLoad)
    }
}

#[test]
fn pressure_uses_intervals_and_valid_counters() {
    let mut p = Pressure::default();
    assert!(!p.busy(15, 100, 40));
    assert!(p.busy(19, 200, 40));
    assert!(!p.busy(50, 300, 40));
    assert!(p.busy(95, 400, 91));
    assert!(!p.busy(0, 0, 42));
}
pub fn display_time(ms: u64) -> String {
    let t = ms.saturating_mul(10_000).saturating_add(116444736000000000);
    let ft = FILETIME {
        dwHighDateTime: (t >> 32) as u32,
        dwLowDateTime: t as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    if unsafe {
        FileTimeToSystemTime(&ft, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(null(), &utc, &mut local) == 0
    } {
        return ms.to_string();
    }
    format!(
        "{:04}-{:02}-{:02}  {:02}:{:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
    )
}
pub fn drives() -> u32 {
    unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() }
}
pub fn pick(file: bool) -> Option<PathBuf> {
    let d = rfd::FileDialog::new();
    if file {
        d.pick_file()
    } else {
        d.pick_folder()
    }
}
pub fn notice(message: &str) {
    rfd::MessageDialog::new()
        .set_title("FileFlow")
        .set_description(message)
        .show();
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn read_only_view_matches_file_and_releases_it() {
        let path = std::env::temp_dir().join(format!(
            "FileFlow 字体视图 {}.bin",
            getrandom::u64().unwrap()
        ));
        fs::write(&path, b"example").unwrap();
        let view = FontView::open(&path).unwrap();
        assert_eq!(view.bytes(), b"example");
        assert!(fs::OpenOptions::new().write(true).open(&path).is_err());
        drop(view);
        fs::write(&path, b"").unwrap();
        assert!(FontView::open(&path).is_none());
        fs::remove_file(path).unwrap();
    }
    #[test]
    fn dpapi_round_trip() {
        let plain = b"fileflow-test-dummy";
        let mut stored = protect(plain, true).unwrap();
        assert_ne!(stored, plain);
        assert_eq!(protect(&stored, false).unwrap(), plain);
        stored[0] ^= 1;
        assert!(protect(&stored, false).is_err());
    }
    #[test]
    fn isolated_startup() {
        let key = format!(r"Software\FileFlow\Test-{}", std::process::id());
        let a = Path::new(r"G:\目录 1\FileFlow.exe");
        let b = Path::new(r"D:\工具\FileFlow.exe");
        assert_eq!(startup_at(&key, a, Some(true)).unwrap(), Startup::On);
        assert_eq!(startup_at(&key, b, None).unwrap(), Startup::Moved);
        assert_eq!(startup_at(&key, b, Some(true)).unwrap(), Startup::On);
        assert_eq!(startup_at(&key, a, Some(false)).unwrap(), Startup::Off);
        RegKey::predef(HKEY_CURRENT_USER)
            .delete_subkey(&key)
            .unwrap();
    }
}
