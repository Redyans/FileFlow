//! 原生网盘 API 的传输契约。令牌只保存在 DPAPI 保护的连接仓库中。
use crate::{baidu::Entry, core::paths, store::Res, Control};
use sha1::Digest as _;
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    time::UNIX_EPOCH,
};

pub(crate) mod ali;
pub(crate) mod p115;

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Auth {
    pub client_id: String,
    pub client_secret: String,
    pub access_token: String,
    pub refresh_token: String,
    pub redirect_uri: String,
    pub expires_at: u64,
}

#[derive(Clone)]
pub(crate) struct Qr {
    pub payload: String,
    pub state: serde_json::Value,
}

pub(crate) const MISSING: &str = "云盘目录不存在";

pub(crate) fn id(value: &str) -> u64 {
    let hash = blake3::hash(value.as_bytes());
    u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap()).max(1)
}

pub(crate) fn client(
    kind: crate::store::Kind,
    auth: std::sync::Arc<std::sync::Mutex<Auth>>,
) -> Res<Box<dyn Drive>> {
    match kind {
        crate::store::Kind::AliPan => Ok(Box::new(ali::Client::new(auth)?)),
        crate::store::Kind::P115 => Ok(Box::new(p115::Client::new(auth)?)),
        _ => Err("请选择已支持的原生网盘".into()),
    }
}

pub(crate) trait Drive: Sync {
    fn baidu_client(&self) -> Option<&crate::baidu::Client> {
        None
    }
    fn account_id(&self, c: &Control) -> Res<u64>;
    fn list(&self, path: &str, c: &Control) -> Res<Vec<Entry>>;
    /// Enumerate a directory page by page. Older connectors use one callback.
    fn list_each(
        &self,
        path: &str,
        c: &Control,
        consume: &mut dyn FnMut(&[Entry]) -> Res<()>,
    ) -> Res<()> {
        let rows = self.list(path, c)?;
        consume(&rows)
    }
    fn stat(&self, path: &str, c: &Control) -> Res<Entry>;
    fn move_file(&self, from: &str, to: &str, c: &Control) -> Res<()>;
    fn ensure_dir(&self, path: &str, c: &Control) -> Res<()>;
    fn upload(&self, local: &Path, remote: &str, state_dir: &Path, c: &Control) -> Res<()>;
    fn validate_size(&self, size: u64) -> Res<()>;
    fn validate_writable(&self, path: &str) -> Res<()>;
    fn stream(&self, entry: &Entry, c: &Control) -> Res<reqwest::blocking::Response>;

    fn set_workers(&self, _workers: usize) {}

    /// 安全下载到同目录临时文件，完成尺寸和可用摘要核验后再原子发布。
    /// 已存在文件绝不覆盖。服务端支持分片续传时由连接器在 stream/upload 层实现。
    fn download(&self, entry: &Entry, local: &Path, c: &Control) -> Res<()> {
        c.check().map_err(crate::store::err)?;
        if entry.is_dir || entry.size > i64::MAX as u64 {
            return Err("请选择有效的云端文件".into());
        }
        let target = paths::root(local).map_err(crate::store::err)?;
        if paths::metadata(&target)
            .map_err(crate::store::err)?
            .is_some()
        {
            return Err("本地已存在同名文件，未覆盖，请重新预览".into());
        }
        let parent = target.parent().ok_or("无法确定目标目录")?;
        paths::prepare_root(parent).map_err(crate::store::err)?;
        let parts = parent.join(".FileFlowParts");
        fs::create_dir_all(&parts).map_err(crate::store::err)?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(crate::store::err)?;
        let suffix = random
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect::<String>();
        let temporary = parts.join(format!("{}.{}.part", id(&entry.path), suffix));
        let result = (|| -> Res<()> {
            let mut response = self.stream(entry, c)?;
            if !response.status().is_success() {
                return Err("云盘下载请求失败，请稍后重试".into());
            }
            let mut output = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .map_err(crate::store::err)?;
            let mut hasher = sha1::Sha1::new();
            let mut bytes = 0u64;
            let mut buffer = vec![0u8; 1024 * 1024];
            loop {
                c.check().map_err(crate::store::err)?;
                let n = response
                    .read(&mut buffer)
                    .map_err(|_| "云盘连接中断，临时数据已保留")?;
                if n == 0 {
                    break;
                }
                bytes = bytes.checked_add(n as u64).ok_or("文件大小超出支持范围")?;
                if bytes > entry.size {
                    return Err("云盘返回的文件大小与清单不符".into());
                }
                c.pace_download(n as u64)?;
                output.write_all(&buffer[..n]).map_err(crate::store::err)?;
                hasher.update(&buffer[..n]);
                c.add(n as u64);
            }
            output.sync_all().map_err(crate::store::err)?;
            if bytes != entry.size {
                return Err("下载未完成，文件大小与清单不符".into());
            }
            let digest = format!("{:x}", hasher.finalize());
            if entry.md5.len() == 40 && !entry.md5.eq_ignore_ascii_case(&digest) {
                return Err("下载校验失败，云端文件可能已变化".into());
            }
            c.check().map_err(crate::store::err)?;
            paths::publish(&temporary, &target).map_err(crate::store::err)?;
            if entry.modified > 0 {
                if let Some(stamp) =
                    UNIX_EPOCH.checked_add(std::time::Duration::from_secs(entry.modified))
                {
                    if let Ok(file) = fs::OpenOptions::new().write(true).open(&target) {
                        let _ = file.set_modified(stamp);
                    }
                }
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    fn compare(&self, entry: &Entry, local: &Path, c: &Control) -> Res<bool> {
        let path = paths::root(local).map_err(crate::store::err)?;
        let meta = match paths::metadata(&path).map_err(crate::store::err)? {
            Some(m) if m.is_file() => m,
            _ => return Ok(false),
        };
        if meta.len() != entry.size {
            return Ok(false);
        }
        let mut file = paths::open_source(&path, c).map_err(crate::control::file_error)?;
        if entry.md5.len() == 40 || entry.md5.len() == 32 {
            let mut hash = sha1::Sha1::new();
            let mut md5 = md5::Md5::new();
            let mut buf = vec![0; 1024 * 1024];
            loop {
                c.check().map_err(crate::store::err)?;
                let n = file.read(&mut buf).map_err(crate::store::err)?;
                if n == 0 {
                    break;
                }
                if entry.md5.len() == 40 {
                    hash.update(&buf[..n]);
                } else {
                    md5.update(&buf[..n]);
                }
            }
            let local_hash = if entry.md5.len() == 40 {
                format!("{:x}", hash.finalize())
            } else {
                format!("{:x}", md5.finalize())
            };
            return Ok(entry.md5.eq_ignore_ascii_case(&local_hash));
        }

        // Providers without a trusted content hash still get exact verification when
        // requested by deep-check. Compare bounded chunks and
        // do not persist the remote bytes to disk.
        let mut response = self.stream(entry, c)?;
        if !response.status().is_success() {
            return Err("云盘内容校验请求失败，请稍后重试".into());
        }
        let mut local_buf = vec![0u8; 128 * 1024];
        let mut remote_buf = vec![0u8; 128 * 1024];
        let mut remaining = entry.size;
        while remaining > 0 {
            c.check().map_err(crate::store::err)?;
            let count = remaining.min(local_buf.len() as u64) as usize;
            file.read_exact(&mut local_buf[..count])
                .map_err(|_| "本地文件在校验期间发生变化，请重新预览")?;
            let mut received = 0;
            while received < count {
                let n = response
                    .read(&mut remote_buf[received..count])
                    .map_err(|_| "云盘连接中断，内容校验未完成")?;
                if n == 0 {
                    return Ok(false);
                }
                c.pace_download(n as u64)?;
                received += n;
            }
            if local_buf[..count] != remote_buf[..count] {
                return Ok(false);
            }
            remaining -= count as u64;
        }
        let mut extra = [0u8; 1];
        if response
            .read(&mut extra)
            .map_err(|_| "云盘连接中断，内容校验未完成")?
            != 0
        {
            return Ok(false);
        }
        if file.read(&mut extra).map_err(crate::store::err)? != 0 {
            return Ok(false);
        }
        Ok(true)
    }
}
