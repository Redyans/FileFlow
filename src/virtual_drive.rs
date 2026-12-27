//! 同一 Windows 登录会话中的目录别名。任务始终使用原始路径。
use crate::{
    core::paths,
    store::{End, Job, Kind, Res},
};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf, Prefix},
};
use windows_sys::Win32::{
    Foundation::{GetLastError, ERROR_FILE_NOT_FOUND},
    Storage::FileSystem::{
        DefineDosDeviceW, GetDriveTypeW, QueryDosDeviceW, DDD_EXACT_MATCH_ON_REMOVE,
        DDD_RAW_TARGET_PATH, DDD_REMOVE_DEFINITION,
    },
    UI::{
        Shell::{SHChangeNotify, ShellExecuteW, SHCNE_DRIVEADD, SHCNE_DRIVEREMOVED, SHCNF_PATHW},
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Mapping {
    pub enabled: bool,
    pub letter: char,
    pub source: bool,
}

impl Default for Mapping {
    fn default() -> Self {
        Self {
            enabled: false,
            letter: 'V',
            source: true,
        }
    }
}

pub fn mapping(job: &Job) -> Option<&Mapping> {
    job.virtual_drive.as_ref().filter(|m| m.enabled)
}

impl Mapping {
    pub fn letter(&self) -> char {
        self.letter.to_ascii_uppercase()
    }
    pub fn end<'a>(&self, job: &'a Job) -> &'a End {
        if self.source {
            &job.source
        } else {
            &job.target
        }
    }
}

fn drive_letter(path: &Path) -> Option<char> {
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        if let Prefix::Disk(d) | Prefix::VerbatimDisk(d) = prefix.kind() {
            return d
                .is_ascii_alphabetic()
                .then_some(d.to_ascii_uppercase() as char);
        }
    }
    None
}

pub fn local_folder(end: &End) -> bool {
    let path = Path::new(&end.path);
    end.kind == Kind::Local && !end.file && path.is_absolute() && drive_letter(path).is_some()
}

fn uses(job: &Job, letter: char) -> bool {
    [&job.source, &job.target]
        .iter()
        .any(|end| end.kind == Kind::Local && drive_letter(Path::new(&end.path)) == Some(letter))
}

fn valid_letter(letter: char) -> bool {
    matches!(letter.to_ascii_uppercase(), 'D'..='Z')
}

// A task referring to its own or another FileFlow alias can bypass path-based
// watch cycle detection. Check both directions, including missing endpoints.
pub fn validate_paths(jobs: &[Job]) -> Res<()> {
    let mut letters = BTreeMap::new();
    for job in jobs {
        let Some(m) = mapping(job) else { continue };
        let letter = m.letter();
        if !valid_letter(letter) {
            return Err("虚拟盘符请选择 D: 至 Z:，A:、B:、C: 保留".into());
        }
        if !local_folder(m.end(job)) {
            return Err("虚拟盘仅支持本机文件夹，请选择本地源目录或目标目录。".into());
        }
        if let Some(other) = jobs.iter().find(|j| uses(j, letter)) {
            return Err(format!(
                "「{}」使用了 {letter}: 作为任务路径，请填写原始路径或换一个虚拟盘符。",
                other.name
            ));
        }
        let path = Path::new(&m.end(job).path);
        if let Some(prior) = letters.insert(letter, path) {
            if prior != path {
                return Err(format!("{letter}: 已分配给其他目录，请选择不同盘符。"));
            }
        }
    }
    Ok(())
}

fn directory(end: &End) -> Res<PathBuf> {
    let path = Path::new(&end.path);
    let disk = drive_letter(path).ok_or("请选择本机文件夹")?;
    let root = wide(&format!("{disk}:\\"));
    // SAFETY: root is a NUL-terminated drive root. Reject network drives before any I/O.
    if !matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3) {
        return Err("请选择已就绪的本机磁盘，网络共享不能映射为虚拟盘。".into());
    }
    let full = paths::root(path).map_err(|_| "无法访问映射目录，请检查权限和目录联接。")?;
    if drive_letter(&full) != Some(disk) || full.parent().is_none() || paths::reserved(&full) {
        return Err("请选择原始磁盘上的普通子目录，不能映射整盘、其他虚拟盘或版本区。".into());
    }
    paths::check_dir(&full, false)
        .map_err(|_| "请先创建映射目录并确认有权访问，不能映射单个文件。")?;
    Ok(full)
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn query(letter: char) -> Res<Option<String>> {
    let name = wide(&format!("{letter}:"));
    let mut buffer = vec![0u16; 32768];
    // SAFETY: name is NUL-terminated, count is in UTF-16 units.
    let count = unsafe { QueryDosDeviceW(name.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
    if count == 0 {
        // SAFETY: read the calling thread's error immediately on failure.
        return if unsafe { GetLastError() } == ERROR_FILE_NOT_FOUND {
            Ok(None)
        } else {
            Err(format!("无法确认 {letter}: 是否空闲，请换一个盘符。"))
        };
    }
    let end = buffer[..count as usize]
        .iter()
        .position(|&v| v == 0)
        .unwrap_or(count as usize);
    Ok(Some(String::from_utf16_lossy(&buffer[..end])))
}

fn notify_shell(letter: char, added: bool) {
    let root = wide(&format!("{letter}:\\"));
    let event = if added {
        SHCNE_DRIVEADD
    } else {
        SHCNE_DRIVEREMOVED
    };
    // SAFETY: SHCNF_PATHW takes a NUL-terminated UTF-16 path and no second item.
    unsafe {
        SHChangeNotify(
            event as i32,
            SHCNF_PATHW,
            root.as_ptr().cast(),
            std::ptr::null(),
        )
    };
}

struct Mount {
    target: String,
    owned: bool,
}

impl Mount {
    fn current(&self, letter: char) -> Res<bool> {
        Ok(query(letter)?.as_ref() == Some(&self.target))
    }

    fn remove(&self, letter: char) -> Res<()> {
        if !self.owned || !self.current(letter)? {
            return Ok(());
        }
        let name = wide(&format!("{letter}:"));
        let target = wide(&self.target);
        // SAFETY: remove only the exact definition we created, never just the top name.
        let ok = unsafe {
            DefineDosDeviceW(
                DDD_REMOVE_DEFINITION | DDD_EXACT_MATCH_ON_REMOVE | DDD_RAW_TARGET_PATH,
                name.as_ptr(),
                target.as_ptr(),
            )
        };
        if ok == 0 {
            return Err(format!(
                "未能解除 {letter}: 虚拟盘，请关闭使用该盘的程序再重试。"
            ));
        }
        notify_shell(letter, false);
        Ok(())
    }

    fn create(letter: char, target: String) -> Res<Self> {
        if let Some(existing) = query(letter)? {
            if existing == target {
                return Ok(Self {
                    target,
                    owned: false,
                });
            }
            return Err(format!(
                "{letter}: 已有其他磁盘或映射，未更改它。请换一个盘符。"
            ));
        }
        if !free(crate::platform::drives(), letter) {
            return Err(format!("{letter}: 无法确认空闲，请换一个盘符。"));
        }
        let name = wide(&format!("{letter}:"));
        let target_wide = wide(&target);
        // SAFETY: both inputs remain NUL-terminated for this call.
        if unsafe { DefineDosDeviceW(DDD_RAW_TARGET_PATH, name.as_ptr(), target_wide.as_ptr()) }
            == 0
        {
            return Err(format!(
                "Windows 拒绝创建 {letter}:，请检查目录权限和盘符。"
            ));
        }
        notify_shell(letter, true);
        Ok(Self {
            target,
            owned: true,
        })
    }
}

pub fn free(mask: u32, letter: char) -> bool {
    mask != 0
        && valid_letter(letter)
        && mask & (1u32 << (letter.to_ascii_uppercase() as u8 - b'A')) == 0
}

pub fn occupied_mask(jobs: &[Job]) -> u32 {
    let mut mask = crate::platform::drives();
    if mask == 0 {
        return 0;
    }
    for j in jobs {
        for end in [&j.source, &j.target] {
            if end.kind == Kind::Local {
                if let Some(d) = drive_letter(Path::new(&end.path)) {
                    mask |= 1 << (d as u8 - b'A');
                }
            }
        }
        if let Some(m) = mapping(j).filter(|m| valid_letter(m.letter())) {
            mask |= 1 << (m.letter() as u8 - b'A');
        }
    }
    mask
}

pub fn suggest(mask: u32) -> Option<char> {
    std::iter::once('V')
        .chain(('D'..='Z').rev())
        .find(|&l| free(mask, l))
}

#[derive(Default)]
pub(crate) struct Session {
    mounts: BTreeMap<char, Mount>,
    unavailable: Vec<char>,
}

impl Session {
    #[cfg(test)]
    pub fn sync(&mut self, jobs: &[Job]) -> Vec<String> {
        self.reconcile(jobs, &crate::Control::default())
    }

    pub fn reconcile(&mut self, jobs: &[Job], ctrl: &crate::Control) -> Vec<String> {
        let mut warnings = Vec::new();
        let mut requested = BTreeMap::new();
        if let Err(e) = validate_paths(jobs) {
            warnings.push(e);
        } else {
            for job in jobs {
                if ctrl.cancelled() {
                    return vec![];
                }
                let Some(m) = mapping(job) else { continue };
                let letter = m.letter();
                match directory(m.end(job)) {
                    Ok(path) => {
                        let s = path.to_string_lossy();
                        requested.insert(
                            letter,
                            format!(r"\??\{}", s.strip_prefix(r"\\?\").unwrap_or(&s)),
                        );
                    }
                    Err(e) => warnings.push(format!("「{}」{letter}: 未映射。{e}", job.name)),
                }
            }
        }
        if ctrl.cancelled() {
            return vec![];
        }
        self.unavailable.clear();
        self.mounts.retain(|&letter, mount| {
            if requested.get(&letter) == Some(&mount.target) {
                match mount.current(letter) {
                    Ok(true) => return true,
                    Ok(false) => return false,
                    Err(e) => {
                        warnings.push(e);
                        self.unavailable.push(letter);
                        return true;
                    }
                }
            }
            if let Err(e) = mount.remove(letter) {
                warnings.push(e);
                self.unavailable.push(letter);
                return true;
            }
            false
        });
        for (letter, target) in requested {
            if ctrl.cancelled() {
                break;
            }
            if let std::collections::btree_map::Entry::Vacant(entry) = self.mounts.entry(letter) {
                match Mount::create(letter, target) {
                    Ok(m) => {
                        entry.insert(m);
                    }
                    Err(e) => warnings.push(e),
                }
            }
        }
        warnings
    }

    pub fn is_empty(&self) -> bool {
        self.mounts.is_empty()
    }

    pub fn is_ready(&self, letter: char) -> bool {
        self.mounts.contains_key(&letter) && !self.unavailable.contains(&letter)
    }

    pub fn open(&self, letter: char) -> Res<()> {
        let root = format!("{letter}:\\");
        let mount = self
            .mounts
            .get(&letter)
            .ok_or("虚拟盘未连接，请在设置中重新映射。")?;
        if !mount.current(letter)? || !Path::new(&root).is_dir() {
            return Err(format!("{letter}: 映射已变化或目录离线，请重新映射。"));
        }
        let path = wide(&root);
        // SAFETY: only a validated drive root can be opened. No shell command is constructed.
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                std::ptr::null(),
                path.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if (result as isize) <= 32 {
            return Err(format!("无法打开 {root}，请检查资源管理器和目录权限。"));
        }
        Ok(())
    }

    pub fn clear(&mut self) -> Vec<String> {
        self.reconcile(&[], &crate::Control::default())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_non_system_drive_letters_are_allowed() {
        for letter in ['d', 'D', 'Z', 'z'] {
            assert!(valid_letter(letter));
        }
        for letter in ['A', 'B', 'C', '1', ':', 'a'] {
            assert!(!valid_letter(letter));
        }
        assert_eq!(suggest(0), None);
        assert_eq!(suggest(1), Some('V'));
        assert_eq!(suggest(1 | (1 << 21)), Some('Z'));
    }

    #[test]
    fn reject_recursive_and_conflicting_paths_before_mount() {
        let mut first = Job {
            source: End::local(r"C:\文 稿".into()),
            target: End::local(r"D:\备份".into()),
            virtual_drive: Some(Mapping {
                enabled: true,
                letter: 'v',
                source: true,
            }),
            ..Default::default()
        };
        let mut second = first.clone();
        assert!(validate_paths(&[first.clone(), second.clone()]).is_ok());
        second.source.path = r"D:\照片".into();
        assert!(validate_paths(&[first.clone(), second.clone()]).is_err());
        second.virtual_drive = None;
        second.target.path = r"\\?\V:\同盘".into();
        assert!(validate_paths(&[first.clone(), second]).is_err());
        first.target.path = r"V:\嵌套".into();
        assert!(validate_paths(&[first.clone()]).is_err());
        first.source.path = r"\\server\share".into();
        assert!(!local_folder(&first.source));
        first.source = End::local(r"C:\文件.txt".into());
        first.source.file = true;
        assert!(!local_folder(&first.source));
    }

    #[test]
    #[ignore = "在空闲盘符测试不同会话对象的映射所有权"]
    fn release_only_our_definition_and_recover_removed_drive() {
        let letter = suggest(crate::platform::drives()).expect("需要空闲测试盘符");
        assert!(query(letter).unwrap().is_none());
        let dir =
            std::env::temp_dir().join(format!("FileFlow 映射 {:x}", getrandom::u64().unwrap()));
        std::fs::create_dir(&dir).unwrap();
        let sub = dir.join("目标");
        std::fs::create_dir(&sub).unwrap();
        let mut job = Job {
            source: End::local(dir.display().to_string()),
            target: End::local(sub.display().to_string()),
            virtual_drive: Some(Mapping {
                enabled: true,
                letter,
                source: false,
            }),
            ..Default::default()
        };
        let mut owner = Session::default();
        let mut observer = Session::default();
        assert!(owner.sync(std::slice::from_ref(&job)).is_empty());
        let original = query(letter).unwrap().unwrap();
        assert_eq!(
            std::fs::canonicalize(format!(r"{letter}:\")).unwrap(),
            std::fs::canonicalize(&sub).unwrap()
        );
        assert!(observer.sync(std::slice::from_ref(&job)).is_empty());
        assert!(observer.clear().is_empty());
        assert_eq!(query(letter).unwrap().as_ref(), Some(&original));
        job.virtual_drive.as_mut().unwrap().source = true;
        assert!(!observer.sync(std::slice::from_ref(&job)).is_empty());
        assert_eq!(query(letter).unwrap().as_ref(), Some(&original));
        owner.mounts[&letter].remove(letter).unwrap();
        assert!(query(letter).unwrap().is_none());
        assert!(owner.sync(std::slice::from_ref(&job)).is_empty());
        assert!(owner.is_ready(letter));
        assert_ne!(query(letter).unwrap().unwrap(), original);
        job.virtual_drive = None;
        assert!(owner.sync(&[job]).is_empty());
        assert!(query(letter).unwrap().is_none());
        std::fs::remove_dir(sub).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
