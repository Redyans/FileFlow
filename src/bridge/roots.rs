//! Resolve wrapper backing stores before handing any endpoint to rclone.
//! No general backend syntax, arbitrary options or shell commands are accepted.
use super::*;

const BAD_BACKING: &str = "请选择已存在的本地或 NAS 专用子目录，或填写「连接名称:专用子目录」";
const OVERLAP: &str = "源、目标与加密或压缩底层目录不能相同或互相包含，请使用相互独立的目录";
const UNRESOLVED: &str = "无法核对底层目录，请检查连接依赖、设备和访问权限";
const UNSUPPORTED: &str = "连接配置异常或服务类型不受支持，请重新添加连接";

#[derive(Default)]
pub(super) struct Connections(BTreeMap<String, Store>);
#[derive(Default)]
struct Store {
    kind: String,
    backing: String,
    fxp: Option<String>,
    alias: Option<&'static str>,
}

impl Client {
    pub(super) fn connections(&self, ctrl: &Control) -> Result<Connections, String> {
        let mut accounts = Connections::default();
        if !self.config.try_exists().map_err(|_| "无法读取连接配置")? {
            return Ok(accounts);
        }
        let mut section = String::new();
        // Parse only the section, provider and fixed backing field from the
        // bundled version's redacted output. Never retain other options.
        self.run(ctrl, &["config", "redacted"], &[], None, |line| {
            if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                if !accounts::valid_name(name)
                    || accounts.0.insert(name.into(), Store::default()).is_some()
                {
                    return Err(UNSUPPORTED.into());
                }
                section = name.into();
            } else if let Some((key, value)) = line.split_once(" = ") {
                let store = accounts.0.get_mut(&section).ok_or(UNSUPPORTED)?;
                match key {
                    "type" => store.kind = value.to_string(),
                    "description" if value.starts_with("FileFlow-FXP-") => {
                        store.fxp = value.strip_prefix("FileFlow-FXP-").map(str::to_owned);
                    }
                    "remote" => store.backing = value.to_string(),
                    "provider" if value == "Alibaba" => store.alias = Some("oss"),
                    "provider" if value == "TencentCOS" => store.alias = Some("cos"),
                    "tls" if value == "true" => store.alias = Some("ftps"),
                    "explicit_tls" if value == "true" => store.alias = Some("ftpes"),
                    "url" if value == "https://dav.jianguoyun.com/dav/" => {
                        store.alias = Some("jianguoyun")
                    }
                    _ => {}
                }
            }
            Ok(())
        })?;
        for store in accounts.0.values() {
            match store.kind.as_str() {
                "crypt" | "compress" if !store.backing.is_empty() => {}
                "webdav" | "ftp" | "sftp" | "s3" | "onedrive" | "drive" | "dropbox"
                | "huaweidrive" | "box" | "pcloud" | "yandex"
                    if store.backing.is_empty() => {}
                _ => return Err(UNSUPPORTED.into()),
            }
        }
        Ok(accounts)
    }

    pub(super) fn check_store(&self, base: &str, ctrl: &Control) -> Result<PathBuf, String> {
        use std::path::{Component, Prefix};
        let path = Path::new(base);
        let first = path.components().next();
        let ordinary = matches!(first,Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)|Prefix::UNC(_,_)));
        if !ordinary
            || !path.is_absolute()
            || path.parent().is_none()
            || paths::reserved(path)
            || base.contains(['\r', '\n', '\0'])
        {
            return Err(BAD_BACKING.into());
        }
        let root = paths::root(path).map_err(err)?;
        paths::check_dir(&root, false).map_err(err)?;
        let data = paths::root(self.config.parent().ok_or(UNRESOLVED)?).map_err(err)?;
        disjoint(&root, &data)?;
        // crypt masks the physical path of a child. Scan the physical tree
        // before allowing it to be used so a junction cannot redirect writes.
        let mut dirs = vec![root.clone()];
        while let Some(dir) = dirs.pop() {
            ctrl.check().map_err(err)?;
            paths::check_dir(&dir, false).map_err(err)?;
            for item in fs::read_dir(dir).map_err(|_| UNRESOLVED)? {
                ctrl.check().map_err(err)?;
                let item = item.map_err(|_| UNRESOLVED)?;
                let meta = item.metadata().map_err(|_| UNRESOLVED)?;
                if paths::is_link(&meta) {
                    return Err("加密或压缩的底层目录包含目录联接或链接，已阻止访问".into());
                }
                if meta.is_dir() {
                    dirs.push(item.path());
                }
            }
        }
        Ok(root)
    }
}

impl Connections {
    pub(super) fn fxp(&self, name: &str) -> Option<&str> {
        let store = self.0.get(name)?;
        if store.kind != "ftp" || store.alias.is_some() {
            return None;
        }
        store
            .fxp
            .as_deref()
            .filter(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    }

    pub(super) fn profiles(&self) -> Vec<(String, &'static str)> {
        self.0
            .iter()
            .map(|(name, store)| {
                let kind = match store.alias {
                    Some(alias) => alias,
                    None => store.kind.as_str(),
                };
                (name.clone(), Form::label(kind))
            })
            .collect()
    }
    pub(super) fn names(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }
    pub(super) fn used(&self, name: &str) -> bool {
        self.0
            .values()
            .any(|s| s.backing.split_once(':').is_some_and(|(n, _)| n == name))
    }
    // Resolve every wrapper, including a compressed layer over an encrypted
    // layer. A loop, unsupported remote or missing underlying account fails shut.
    pub(super) fn resolve(&self, endpoint: &str) -> Result<(String, bool), String> {
        let names = self.names();
        let mut current = endpoint;
        let mut wrapped = false;
        let mut visited = BTreeSet::new();
        while !Path::new(current).is_absolute() {
            let (name, _) = parse_remote(current, &names)?;
            if !visited.insert(name.to_string()) {
                return Err("连接的底层目录形成循环引用".into());
            }
            let store = self.0.get(name).ok_or(UNRESOLVED)?;
            if store.backing.is_empty() {
                break;
            }
            current = &store.backing;
            wrapped = true;
        }
        Ok((current.to_owned(), wrapped))
    }
    pub(super) fn validate(
        &self,
        client: &Client,
        ctrl: &Control,
        endpoints: &[&str],
    ) -> Result<(), String> {
        let mut disk = Vec::<PathBuf>::new();
        let mut remote = Vec::new();
        for input in endpoints {
            let (root, wrapped) = self.resolve(input)?;
            if Path::new(&root).is_absolute() {
                let checked = if wrapped {
                    client.check_store(&root, ctrl)?
                } else {
                    paths::root(Path::new(&root)).map_err(err)?
                };
                if let Some(previous) = disk.first() {
                    disjoint(previous, &checked)?;
                }
                disk.push(checked);
            } else {
                let (name, path) = root.split_once(':').ok_or(INVALID)?;
                let key = format!("{name}:/{}/", path.trim_matches('/'))
                    .replace("//", "/")
                    .to_uppercase();
                if remote
                    .iter()
                    .any(|r: &String| key.starts_with(r) || r.starts_with(&key))
                {
                    return Err(OVERLAP.into());
                }
                remote.push(key);
            }
        }
        Ok(())
    }
}

fn disjoint(a: &Path, b: &Path) -> Result<(), String> {
    let a_path = crate::snapshot::live_path(a);
    let b_path = crate::snapshot::live_path(b);
    let a = a_path.as_path();
    let b = b_path.as_path();
    let ak = paths::key(a).map_err(err)?;
    let bk = paths::key(b).map_err(err)?;
    if Path::new(&ak).starts_with(&bk) || Path::new(&bk).starts_with(&ak) {
        return Err(OVERLAP.into());
    }
    // Drive mappings, alternate UNC names and short aliases can name the same
    // directory. Compare its filesystem identity with the other path's parents.
    for (base, other) in [(a, b), (b, a)] {
        if paths::metadata(base).map_err(err)?.is_none() {
            continue;
        }
        let id = identity(base)?;
        for ancestor in other.ancestors() {
            if paths::metadata(ancestor).map_err(err)?.is_some() && id == identity(ancestor)? {
                return Err(OVERLAP.into());
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn identity(path: &Path) -> Result<(u32, u32, u32), String> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let handle = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| UNRESOLVED)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The open directory handle is live and info is a valid output.
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0
        || (info.nFileIndexHigh == 0 && info.nFileIndexLow == 0)
    {
        return Err(UNRESOLVED.into());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

#[cfg(not(windows))]
fn identity(_path: &Path) -> Result<(u32, u32, u32), String> {
    Err(UNRESOLVED.into())
}
