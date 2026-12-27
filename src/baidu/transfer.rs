use super::*;
use crate::core::paths;
use md5::{Digest, Md5};
use reqwest::{blocking::multipart, header, StatusCode};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::Instant,
};

mod segments;

const MIB: u64 = 1024 * 1024;
const GIB: u64 = MIB * 1024;
const CHECKPOINT: u64 = MIB;
const LOCAL: &str = "无法读写本地文件，请检查权限、剩余空间和文件占用情况";
const CHANGED: &str = "传输期间文件已变化，请重新预览";
const UNTRUSTED: &str = "网盘返回了不受信任的传输地址，已停止以保护授权信息";

pub(super) fn validate_upload_size(size: u64) -> Result<()> {
    if size == 0 {
        return Err("百度网盘开放平台不支持上传空文件，请排除该文件".into());
    }
    if size > 20 * GIB {
        return Err("文件超过百度网盘开放平台单文件 20 GB 上限".into());
    }
    Ok(())
}

fn block_size(size: u64) -> u64 {
    if size <= 4 * GIB {
        4 * MIB
    } else if size <= 10 * GIB {
        16 * MIB
    } else {
        32 * MIB
    }
}

fn block_hashes(file: &File, size: u64, ctrl: &Control) -> Result<Vec<String>> {
    let mut buffer = vec![0; size.min(256 * 1024) as usize];
    let mut blocks = vec![];
    let mut remaining = size;
    let mut input = file;
    while remaining > 0 {
        let mut hash = Md5::new();
        let mut count = remaining.min(block_size(size));
        remaining -= count;
        while count > 0 {
            check(ctrl)?;
            let n = count.min(buffer.len() as u64) as usize;
            input.read_exact(&mut buffer[..n]).map_err(|_| LOCAL)?;
            hash.update(&buffer[..n]);
            count -= n as u64;
        }
        blocks.push(format!("{:x}", hash.finalize()));
    }
    Ok(blocks)
}

pub(super) struct UploadPermit<'a> {
    slots: &'a (std::sync::Mutex<usize>, std::sync::Condvar),
}
impl Drop for UploadPermit<'_> {
    fn drop(&mut self) {
        let (used, wake) = self.slots;
        let mut used = used.lock().unwrap_or_else(|e| e.into_inner());
        *used = used.saturating_sub(1);
        wake.notify_one();
    }
}
fn acquire<'a>(
    slots: &'a (std::sync::Mutex<usize>, std::sync::Condvar),
    limit: impl Fn() -> usize,
    ctrl: &Control,
) -> Result<UploadPermit<'a>> {
    loop {
        check(ctrl)?;
        let (used, wake) = slots;
        let mut used = used.lock().map_err(|_| LOCAL)?;
        if *used < limit().max(1) {
            *used += 1;
            return Ok(UploadPermit { slots });
        }
        drop(
            wake.wait_timeout(used, Duration::from_millis(50))
                .map_err(|_| LOCAL)?,
        );
    }
}

// 使用限长流，避免并发上传时每个线程保留一整个 32 MiB 分片。
struct FileRange {
    source: Arc<File>,
    offset: u64,
    left: u64,
}
impl Read for FileRange {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let limit = (buf.len() as u64).min(self.left) as usize;
        #[cfg(windows)]
        let n = {
            use std::os::windows::fs::FileExt;
            self.source.seek_read(&mut buf[..limit], self.offset)?
        };
        #[cfg(unix)]
        let n = {
            use std::os::unix::fs::FileExt;
            self.source.read_at(&mut buf[..limit], self.offset)?
        };
        #[cfg(not(any(windows, unix)))]
        let n = {
            let mut f = self.source.as_ref();
            f.seek(SeekFrom::Start(self.offset))?;
            f.read(&mut buf[..limit])?
        };
        self.offset = self.offset.saturating_add(n as u64);
        self.left -= n as u64;
        Ok(n)
    }
}

struct Progress<'a> {
    ctrl: &'a Control,
    owner: std::thread::ThreadId,
    bytes: u64,
}
impl<'a> Progress<'a> {
    fn new(ctrl: &'a Control) -> Self {
        Self {
            ctrl,
            owner: std::thread::current().id(),
            bytes: 0,
        }
    }
    fn add(&mut self, n: u64) {
        self.ctrl.add_for(self.owner, n);
        self.bytes += n;
    }
    fn reset(&mut self) {
        self.ctrl.sub_for(self.owner, self.bytes);
        self.bytes = 0;
    }
    fn commit(mut self) {
        self.bytes = 0;
    }
}
impl Drop for Progress<'_> {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.reset();
        }
    }
}

fn prepare(directory: &Path) -> Result<PathBuf> {
    let path = paths::root(directory).map_err(|_| LOCAL)?;
    paths::prepare_root(&path).map_err(|_| LOCAL)?;
    Ok(path)
}

fn state_file(path: &Path) -> Result<File> {
    if paths::metadata(path)
        .map_err(|_| LOCAL)?
        .is_some_and(|m| !m.is_file())
    {
        return Err(LOCAL.into());
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0).custom_flags(0x00200000);
    }
    let file = opts.open(path).map_err(|_| LOCAL)?;
    if paths::is_link(&file.metadata().map_err(|_| LOCAL)?) {
        return Err(LOCAL.into());
    }
    paths::check_single_link(&file).map_err(|_| LOCAL)?;
    Ok(file)
}

fn state_key(value: Value) -> String {
    blake3::hash(value.to_string().as_bytes())
        .to_hex()
        .to_string()
}

fn valid_upload_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 4096 && id.bytes().all(|c| c.is_ascii_graphic())
}

fn missing_blocks(v: &Value, count: usize) -> Result<Vec<usize>> {
    let mut missing = vec![];
    let mut seen = HashSet::new();
    for item in v.as_array().ok_or(INVALID)? {
        let index = integer(item).filter(|n| *n < count as u64).ok_or(INVALID)? as usize;
        if !seen.insert(index) {
            return Err(INVALID.into());
        }
        missing.push(index);
    }
    // 官方预上传接口注明空数组等价于 [0]。
    if missing.is_empty() {
        missing.push(0);
    }
    Ok(missing)
}

fn trusted(url: &Url, upload: bool) -> bool {
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let host = url.host_str().unwrap_or_default();
    host == "pcs.baidu.com"
        || host.ends_with(".pcs.baidu.com")
        || (!upload && (host == "pan.baidu.com" || host.ends_with(".baidupcs.com")))
}

impl Client {
    pub(super) fn permit(&self, ctrl: &Control) -> Result<(UploadPermit<'_>, UploadPermit<'_>)> {
        let task = acquire(
            &self.task_active,
            || ctrl.limit(self.upload_workers.load(Ordering::Relaxed)),
            ctrl,
        )?;
        let account = acquire(&self.upload_active, || 8, ctrl)?;
        Ok((task, account))
    }
    /// 在隔离旧版本之前按刚查询的用户等级预检，不为每个文件重复请求账号接口。
    pub fn validate_size(&self, size: u64) -> Result<()> {
        validate_upload_size(size)?;
        let limit = self.upload_limit_gib.load(Ordering::Relaxed);
        if limit == 0 && size > 4 * GIB {
            return Err("未能确认百度网盘会员等级，上传大于 4 GB 的文件前请重新连接并预览".into());
        }
        if limit != 0 && size > u64::from(limit) * GIB {
            return Err(format!(
                "当前百度网盘账号的单文件上传上限为 {limit} GB，请选择较小的文件"
            ));
        }
        Ok(())
    }

    fn download_link(&self, entry: &Entry, ctrl: &Control) -> Result<(Url, String)> {
        self.download_link_checked(entry, ctrl, false, true)
    }

    fn download_link_checked(
        &self,
        entry: &Entry,
        ctrl: &Control,
        for_cache: bool,
        for_download: bool,
    ) -> Result<(Url, String)> {
        let ids = json!([entry.id]).to_string();
        let v = self.json(ctrl, "查询下载元数据", |token| {
            self.http.get(self.endpoint(META)).query(&[
                ("method", "filemetas"),
                ("access_token", token),
                ("fsids", ids.as_str()),
                ("dlink", "1"),
            ])
        })?;
        let row = v["list"]
            .as_array()
            .filter(|a| a.len() == 1)
            .and_then(|a| a.first())
            .ok_or(INVALID)?;
        let mut version = row["md5"].as_str().unwrap_or_default();
        if integer(&row["fs_id"]) != Some(entry.id)
            || row["path"] != entry.path
            || integer(&row["size"]) != Some(entry.size)
            || integer(&row["isdir"]) != Some(0)
            || (!entry.md5.is_empty() && !version.is_empty() && version != entry.md5)
        {
            return Err(CHANGED.into());
        }
        if for_download {
            // The download metadata request is also the last remote check.
            // Some replies omit local_mtime and only include the unrelated
            // server upload time. In that case consult the original listing.
            let stamp = integer(&row["local_mtime"]).filter(|n| *n != 0);
            if stamp.is_some_and(|t| t != entry.modified) {
                return Err(CHANGED.into());
            }
            let missing_time = stamp.is_none()
                && integer(&row["server_mtime"]).filter(|n| *n != 0) != Some(entry.modified);
            if (missing_time || (!entry.md5.is_empty() && version.is_empty()))
                && self.listed_entry(&entry.path, ctrl)? != *entry
            {
                return Err(CHANGED.into());
            }
        } else if for_cache {
            // 版本证明必须同时覆盖清单中的时间和 md5。元数据缺项允许正常逐字节比较，
            // 但不能为下次任务写入可复用的结果。
            let current = Self::parse_entry(row)?;
            if current.modified != 0 && current.modified != entry.modified {
                return Err(CHANGED.into());
            }
            if &current != entry {
                version = "";
            }
        }
        let link = row["dlink"]
            .as_str()
            .ok_or("百度网盘未发放下载链接，请检查应用目录和下载权限")?;
        let url = Url::parse(link).map_err(|_| UNTRUSTED)?;
        if !trusted(&url, false) {
            return Err(UNTRUSTED.into());
        }
        Ok((url, version.into()))
    }

    fn stream(&self, link: Url, offset: u64, total: u64, ctrl: &Control) -> Result<Response> {
        self.open_download(&link, offset..total, total, false, ctrl)?
            .ok_or_else(|| "百度网盘不支持续传，请重新运行任务".to_owned())
    }

    /// None 只表示服务器明确不接受有界 Range。错误的 206 或不可信跳转不可降级处理。
    fn open_download(
        &self,
        link: &Url,
        span: std::ops::Range<u64>,
        total: u64,
        bounded: bool,
        ctrl: &Control,
    ) -> Result<Option<Response>> {
        if span.is_empty() || span.end > total {
            return Err(CHANGED.into());
        }
        let offset = span.start;
        let range = if bounded {
            format!("bytes={offset}-{}", span.end - 1)
        } else {
            format!("bytes={offset}-")
        };
        let mut token = self.token(None)?;
        for attempt in 0..2 {
            let mut url = link.clone();
            url.query_pairs_mut().append_pair("access_token", &token);
            for hop in 0..=5 {
                check(ctrl)?;
                if !trusted(&url, false) {
                    return Err(UNTRUSTED.into());
                }
                #[cfg(test)]
                let address = if let Some(base) = &self.local_server {
                    format!("{base}{}?{}", url.path(), url.query().unwrap_or_default())
                } else {
                    url.to_string()
                };
                #[cfg(not(test))]
                let address = url.clone();
                let response = send_retry(ctrl, || {
                    self.http
                        .get(address.clone())
                        .header(header::ACCEPT_ENCODING, "identity")
                        .header(header::RANGE, &range)
                })
                .map_err(|e| format!("下载文件 · {e}"))?;
                let status = response.status();
                if status.is_redirection() {
                    if hop == 5 {
                        return Err("百度网盘下载跳转次数过多，请重试".into());
                    }
                    let location = response
                        .headers()
                        .get(header::LOCATION)
                        .and_then(|h| h.to_str().ok())
                        .ok_or(UNTRUSTED)?;
                    // 不自行把用户令牌复制到跳转位置，只使用百度返回的完整签名地址。
                    url = url.join(location).map_err(|_| UNTRUSTED)?;
                    continue;
                }
                if status == StatusCode::PARTIAL_CONTENT {
                    let expected = format!("bytes {offset}-{}/{total}", span.end - 1);
                    if response
                        .headers()
                        .get(header::CONTENT_RANGE)
                        .and_then(|h| h.to_str().ok())
                        != Some(&expected)
                    {
                        return Err("百度网盘返回的续传范围不符，请重新运行任务".into());
                    }
                } else if bounded && status == StatusCode::RANGE_NOT_SATISFIABLE {
                    return Ok(None);
                } else if status != StatusCode::OK
                    || (response
                        .headers()
                        .get(header::CONTENT_TYPE)
                        .and_then(|h| h.to_str().ok())
                        .is_some_and(|t| t.starts_with("application/json"))
                        && !response.headers().contains_key(header::CONTENT_DISPOSITION))
                {
                    let error = response_json(response).err().unwrap_or(RemoteError {
                        status: status.as_u16(),
                        number: None,
                    });
                    error.throttle(ctrl);
                    if error.auth() && attempt == 0 {
                        token = self.token(Some(&token)).map_err(|refresh| {
                            format!("{} · {refresh}", error.message("下载文件"))
                        })?;
                        break;
                    }
                    return Err(error.message("下载文件"));
                } else if bounded {
                    return Ok(None);
                } else if offset != 0 {
                    return Err(
                        "下载文件 · 百度网盘未返回所需文件范围（HTTP 200），请重新运行".into(),
                    );
                }
                if response
                    .content_length()
                    .is_some_and(|len| len != span.end - offset)
                    || response
                        .headers()
                        .get(header::CONTENT_ENCODING)
                        .is_some_and(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
                {
                    return Err(CHANGED.into());
                }
                return Ok(Some(response));
            }
        }
        Err(INVALID.into())
    }

    /// 网盘接口的 md5 只标识版本，不能拿它和本地文件 MD5 比较。
    pub fn compare(&self, entry: &Entry, local: &Path, ctrl: &Control) -> Result<bool> {
        self.compare_content(entry, local, ctrl, false).map(|v| v.0)
    }

    /// 仅返回已逐字节核对、且下载前后云端版本未变的本地内容摘要。
    pub(crate) fn compare_content(
        &self,
        entry: &Entry,
        local: &Path,
        ctrl: &Control,
        for_cache: bool,
    ) -> Result<(bool, Option<blake3::Hash>)> {
        check(ctrl)?;
        let (mut file, meta) =
            paths::open_source_meta(local, ctrl).map_err(crate::control::file_error)?;
        if entry.is_dir || meta.len() != entry.size {
            return Ok((false, None));
        }
        let (link, version) = self.download_link_checked(entry, ctrl, for_cache, false)?;
        if entry.size == 0 {
            return Ok((true, None));
        }
        let mut digest = (for_cache && !version.trim().is_empty() && version == entry.md5)
            .then(blake3::Hasher::new);
        let permit = self.permit(ctrl)?;
        let mut response = self.stream(link, 0, entry.size, ctrl)?;
        let mut src = vec![0; entry.size.min(128 * 1024) as usize];
        let mut dst = vec![0; src.len()];
        let mut left = entry.size;
        while left > 0 {
            check(ctrl)?;
            let count = left.min(src.len() as u64) as usize;
            let n = response
                .read(&mut src[..count])
                .map_err(|_| "网盘校验读取中断，请重试")?;
            if n == 0 {
                return Err(CHANGED.into());
            }
            ctrl.pace_download(n as u64)?;
            file.read_exact(&mut dst[..n]).map_err(|_| LOCAL)?;
            if src[..n] != dst[..n] {
                return Ok((false, None));
            }
            if let Some(hash) = &mut digest {
                hash.update(&dst[..n]);
            }
            left -= n as u64;
        }
        if response.read(&mut [0]).map_err(|_| CHANGED)? != 0 {
            return Err(CHANGED.into());
        }
        drop(response);
        drop(permit);
        if !ctrl.deny_write() {
            let after = file.metadata().map_err(|_| LOCAL)?;
            if after.len() != meta.len()
                || after.modified().map_err(|_| LOCAL)? != meta.modified().map_err(|_| LOCAL)?
            {
                return Err(CHANGED.into());
            }
        }
        let Some(digest) = digest else {
            return Ok((true, None));
        };
        if self.download_link_checked(entry, ctrl, true, false)?.1 != version {
            return Err(CHANGED.into());
        }
        check(ctrl)?;
        Ok((true, Some(digest.finalize())))
    }

    pub fn download(&self, entry: &Entry, local: &Path, ctrl: &Control) -> Result<()> {
        self.download_to(entry, local, ctrl, None)
    }

    pub(crate) fn download_to(
        &self,
        entry: &Entry,
        local: &Path,
        ctrl: &Control,
        replace: Option<(&Path, u64, SystemTime)>,
    ) -> Result<()> {
        check(ctrl)?;
        validate_path(&entry.path)?;
        if entry.is_dir || entry.id == 0 {
            return Err("请选择百度网盘中的文件".into());
        }
        let target = paths::root(local).map_err(|_| LOCAL)?;
        if replace.is_none() && paths::metadata(&target).map_err(|_| LOCAL)?.is_some() {
            return Err("本地已存在同名文件，未覆盖，请重新预览".into());
        }
        let (link, version) = self.download_link(entry, ctrl)?;
        let parent = prepare(target.parent().ok_or(LOCAL)?)?;
        let cache = prepare(&parent.join(".FileFlowParts"))?;
        let key = state_key(json!([
            entry.id,
            entry.size,
            entry.modified,
            entry.md5,
            entry.path,
            version,
            target
        ]));
        let part_path = cache.join(format!("{key}.baidu-part"));
        let sum_path = cache.join(format!("{key}.baidu-chunks"));
        let mut file = state_file(&part_path)?;
        let mut sums = if entry.size > CHECKPOINT && (!version.is_empty() || !entry.md5.is_empty())
        {
            Some(state_file(&sum_path)?)
        } else {
            None
        };
        let mut progress = Progress::new(ctrl);
        let parallel = self.upload_workers.load(Ordering::Relaxed).min(4);
        let can_split = !version.is_empty() && parallel > 1 && entry.size >= 8 * MIB;
        let segmented = if can_split {
            let download = segments::Download {
                client: self,
                link: &link,
                size: entry.size,
                lanes: parallel,
            };
            download.run(&mut file, sums.as_mut().ok_or(LOCAL)?, &mut progress)?
        } else {
            false
        };
        if !segmented {
            self.download_sequential(entry, link, &mut file, &mut sums, &mut progress)?;
        }
        if can_split {
            // 多个响应必须来自同一版本，发布前复查，变化时使所有断点失效。
            match self.download_link(entry, ctrl) {
                Ok((_, current)) if current == version => (),
                Err(e) if e != CHANGED => return Err(e),
                _ => {
                    reset_tail(sums.as_mut().ok_or(LOCAL)?, 0)?;
                    return Err(CHANGED.into());
                }
            }
        }
        if entry.modified != 0 {
            let stamp = UNIX_EPOCH
                .checked_add(Duration::from_secs(entry.modified))
                .ok_or(INVALID)?;
            file.set_modified(stamp).map_err(|_| LOCAL)?;
        }
        file.sync_all().map_err(|_| LOCAL)?;
        drop(file);
        drop(sums);
        check(ctrl)?;
        if paths::root(&target).map_err(|_| LOCAL)? != target
            || paths::root(&part_path).map_err(|_| LOCAL)? != part_path
        {
            return Err(CHANGED.into());
        }
        // Keep the original in place while waiting for the network. Only
        // archive it once the complete local staging file has been verified.
        if let Some((archive, size, modified)) = replace {
            let meta = paths::metadata(&target)
                .map_err(|_| LOCAL)?
                .ok_or(CHANGED)?;
            if !meta.is_file()
                || meta.len() != size
                || meta.modified().map_err(|_| LOCAL)? != modified
                || paths::root(archive).map_err(|_| LOCAL)? != archive
            {
                return Err(CHANGED.into());
            }
            check(ctrl)?;
            paths::publish(&target, archive).map_err(crate::control::file_error)?;
        }
        if paths::publish(&part_path, &target).is_err() {
            if let Some((archive, _, _)) = replace {
                if paths::publish(archive, &target).is_err() {
                    return Err("发布失败，旧文件保留在本地 .FileFlowTrash 版本区，请检查同名文件和写入权限".into());
                }
            }
            return Err("无法发布文件，请检查同名文件及写入权限".into());
        }
        progress.commit();
        let _ = fs::remove_file(sum_path);
        // 同一目录的其他下载线程可能已经检查目录，尚未打开自己的临时文件。
        // 保留空缓存目录，避免频繁创建、移除的竞争。
        Ok(())
    }

    fn download_sequential(
        &self,
        entry: &Entry,
        link: Url,
        file: &mut File,
        sums: &mut Option<File>,
        progress: &mut Progress<'_>,
    ) -> Result<()> {
        let ctrl = progress.ctrl;
        let mut buffer = vec![0; entry.size.clamp(1, 128 * 1024) as usize];
        let mut digest = blake3::Hasher::new();
        // 仅复用经校验的完整分段。异常中断、上次未写完或损坏的尾部一律重新下载。
        if let Some(state) = sums.as_mut() {
            let mut expected = [0; 32];
            let mut completed = 0;
            let saved = file.metadata().map_err(|_| LOCAL)?.len().min(entry.size);
            while progress.bytes < saved {
                let len = (entry.size - progress.bytes).min(CHECKPOINT);
                if len > saved - progress.bytes || state.read_exact(&mut expected).is_err() {
                    break;
                }
                let mut chunk = blake3::Hasher::new();
                let mut candidate = digest.clone();
                let mut left = len;
                while left > 0 {
                    check(ctrl)?;
                    let n = left.min(buffer.len() as u64) as usize;
                    file.read_exact(&mut buffer[..n]).map_err(|_| LOCAL)?;
                    chunk.update(&buffer[..n]);
                    candidate.update(&buffer[..n]);
                    left -= n as u64;
                }
                if chunk.finalize().as_bytes() != &expected {
                    break;
                }
                digest = candidate;
                progress.add(len);
                completed += 1;
            }
            reset_tail(state, completed * 32)?;
        }
        reset_tail(file, progress.bytes)?;
        if progress.bytes < entry.size {
            let _permit = self.permit(ctrl)?;
            let mut response = self.stream(link, progress.bytes, entry.size, ctrl)?;
            while progress.bytes < entry.size {
                let mut left = (entry.size - progress.bytes).min(CHECKPOINT);
                let mut chunk = blake3::Hasher::new();
                while left != 0 {
                    check(ctrl)?;
                    let count = left.min(buffer.len() as u64) as usize;
                    let n = response
                        .read(&mut buffer[..count])
                        .map_err(|_| "网盘下载中断，可重新运行任务续传")?;
                    if n == 0 {
                        return Err("网盘响应提前结束，可重新运行任务续传".into());
                    }
                    ctrl.pace_download(n as u64)?;
                    file.write_all(&buffer[..n]).map_err(|_| LOCAL)?;
                    chunk.update(&buffer[..n]);
                    digest.update(&buffer[..n]);
                    progress.add(n as u64);
                    left -= n as u64;
                }
                if let Some(state) = sums.as_mut() {
                    state
                        .write_all(chunk.finalize().as_bytes())
                        .map_err(|_| LOCAL)?;
                }
            }
            if response.read(&mut [0]).map_err(|_| CHANGED)? != 0 {
                if let Some(state) = sums.as_mut() {
                    reset_tail(state, 0)?;
                }
                return Err(CHANGED.into());
            }
        }

        check(ctrl)?;
        file.flush()
            .and_then(|_| file.rewind())
            .map_err(|_| LOCAL)?;
        let mut verified = blake3::Hasher::new();
        loop {
            check(ctrl)?;
            let n = file.read(&mut buffer).map_err(|_| LOCAL)?;
            if n == 0 {
                break;
            }
            verified.update(&buffer[..n]);
        }
        if verified.finalize() != digest.finalize()
            || file.metadata().map_err(|_| LOCAL)?.len() != entry.size
        {
            return Err("下载文件写入校验失败，请检查本地磁盘并重试".into());
        }
        Ok(())
    }

    fn locate(&self, remote: &str, id: &str, ctrl: &Control) -> Result<(String, Instant)> {
        let v = self.json(ctrl, "获取上传地址", |token| {
            self.http.get(self.endpoint(LOCATE)).query(&[
                ("method", "locateupload"),
                ("appid", "250528"),
                ("access_token", token),
                ("upload_version", "2.0"),
                ("path", remote),
                ("uploadid", id),
            ])
        })?;
        let servers = ["servers", "bak_servers"]
            .iter()
            .flat_map(|k| v[*k].as_array().into_iter().flatten())
            .filter_map(|s| s["server"].as_str())
            .chain(v["host"].as_str());
        for server in servers {
            let normalized = if server.contains("://") {
                server.into()
            } else {
                format!("https://{server}")
            };
            if let Ok(mut url) = Url::parse(&normalized) {
                if trusted(&url, true) && url.path() == "/" && url.query().is_none() {
                    url.set_path("/rest/2.0/pcs/superfile2");
                    let lifetime = integer(&v["expire"]).unwrap_or(60).clamp(1, 3600);
                    return Ok((
                        self.endpoint(url.as_str()),
                        Instant::now() + Duration::from_secs(lifetime),
                    ));
                }
            }
        }
        Err(UNTRUSTED.into())
    }

    pub fn upload(
        &self,
        local: &Path,
        remote: &str,
        state_dir: &Path,
        ctrl: &Control,
    ) -> Result<()> {
        check(ctrl)?;
        self.validate_writable(remote)?;
        let (file, meta) =
            paths::open_source_meta(local, ctrl).map_err(crate::control::file_error)?;
        let file = Arc::new(file);
        if !meta.is_file() {
            return Err("请选择普通文件上传".into());
        }
        let modified = meta.modified().map_err(|_| LOCAL)?;
        // Do not manufacture a 1970 timestamp for epoch or pre-epoch files.
        // Omitting the optional field lets Baidu assign its own mtime.
        let stamp = modified
            .duration_since(UNIX_EPOCH)
            .ok()
            .filter(|duration| duration.as_secs() > 0)
            .map(|duration| duration.as_secs().to_string());
        let size = meta.len();
        self.validate_size(size)?;
        self.mkdir(path_parts(remote)?.0, ctrl)?;
        let blocks = block_hashes(&file, size, ctrl)?;
        let hashes = json!(blocks).to_string();
        let size_text = size.to_string();
        let mut body = vec![
            ("path", remote),
            ("size", size_text.as_str()),
            ("isdir", "0"),
            ("rtype", "0"),
            ("block_list", hashes.as_str()),
        ];
        if let Some(stamp) = stamp.as_deref() {
            body.push(("local_mtime", stamp));
        }
        let mut pre = body.clone();
        pre.push(("autoinit", "1"));
        // 单片无法再拆分，不为小文件建立落盘进度记录。多片由服务器确认还缺哪些分片。
        let mut checkpoint = None;
        let mut previous = String::new();
        if blocks.len() > 1 {
            let key = state_key(json!([
                remote,
                size,
                stamp.as_deref().unwrap_or(""),
                hashes,
                self.credentials().client_id
            ]));
            let path = prepare(state_dir)?.join(format!("{key}.baidu-upload"));
            let mut state = state_file(&path)?;
            let mut raw = vec![];
            (&mut state)
                .take(4097)
                .read_to_end(&mut raw)
                .map_err(|_| LOCAL)?;
            previous = String::from_utf8(raw).unwrap_or_default();
            if valid_upload_id(&previous) {
                pre.push(("uploadid", &previous));
            }
            checkpoint = Some((state, path));
        }
        let result = self.post("precreate", &pre, ctrl);
        let v = match result {
            Err(e)
                if valid_upload_id(&previous)
                    && (e.starts_with(&api_error(31355)) || e.starts_with(&api_error(31360))) =>
            {
                pre.pop();
                self.post("precreate", &pre, ctrl)?
            }
            other => other?,
        };
        if v["path"].as_str().is_some_and(|p| p != remote) {
            return Err(CHANGED.into());
        }
        let id = v["uploadid"]
            .as_str()
            .filter(|s| valid_upload_id(s))
            .ok_or(INVALID)?;
        let missing = missing_blocks(&v["block_list"], blocks.len())?;
        if let Some((state, _)) = checkpoint.as_mut() {
            state
                .rewind()
                .and_then(|_| state.set_len(0))
                .and_then(|_| state.write_all(id.as_bytes()))
                .and_then(|_| state.sync_data())
                .map_err(|_| LOCAL)?;
        }

        let mut progress = Progress::new(ctrl);
        let chunk = block_size(size);
        let length = |n: usize| chunk.min(size - n as u64 * chunk);
        progress.add(size - missing.iter().map(|n| length(*n)).sum::<u64>());
        let session = UploadSession {
            client: self,
            file: &file,
            local,
            remote,
            id,
            blocks: &blocks,
            missing: &missing,
            size,
        };
        session.run(&mut progress)?;
        let after = file.metadata().map_err(|_| LOCAL)?;
        if after.len() != size || after.modified().map_err(|_| LOCAL)? != modified {
            return Err(CHANGED.into());
        }
        body.push(("uploadid", id));
        let created = self.post("create", &body, ctrl)?;
        if created["path"] != remote
            || integer(&created["size"]) != Some(size)
            || integer(&created["isdir"]) != Some(0)
            || integer(&created["fs_id"]).unwrap_or_default() == 0
        {
            return Err(INVALID.into());
        }
        progress.commit();
        if let Some((state, path)) = checkpoint {
            drop(state);
            let _ = fs::remove_file(path);
        }
        Ok(())
    }
}

struct UploadSession<'a> {
    client: &'a Client,
    file: &'a Arc<File>,
    local: &'a Path,
    remote: &'a str,
    id: &'a str,
    blocks: &'a [String],
    missing: &'a [usize],
    size: u64,
}
impl UploadSession<'_> {
    fn upload_one(
        &self,
        file: &Arc<File>,
        host: &str,
        index: usize,
        ctrl: &Control,
    ) -> Result<u64> {
        let offset = index as u64 * block_size(self.size);
        let len = block_size(self.size).min(self.size - offset);
        let seq = index.to_string();
        let part = self.client.json(ctrl, "上传分片", |token| {
            let reader = ctrl.upload_reader(FileRange {
                source: file.clone(),
                offset,
                left: len,
            });
            let data = multipart::Part::reader_with_length(reader, len).file_name("part");
            self.client
                .http
                .post(host)
                .timeout(ctrl.upload_timeout(180, len, 8))
                .query(&[
                    ("method", "upload"),
                    ("type", "tmpfile"),
                    ("access_token", token),
                    ("path", self.remote),
                    ("uploadid", self.id),
                    ("partseq", seq.as_str()),
                ])
                .multipart(multipart::Form::new().part("file", data))
        })?;
        if !part["md5"]
            .as_str()
            .is_some_and(|md5| self.blocks[index].eq_ignore_ascii_case(md5))
        {
            return Err("百度网盘分片 MD5 校验失败，未合并文件，可重新运行以续传".into());
        }
        Ok(len)
    }

    fn run(&self, progress: &mut Progress<'_>) -> Result<()> {
        let ctrl = progress.ctrl;
        let cap = self.client.upload_workers.load(Ordering::Relaxed);
        let count = self.missing.len().min(4).min(cap);
        let next = AtomicUsize::new(0);
        let failed = std::sync::atomic::AtomicBool::new(false);
        let host = Mutex::new(self.client.locate(self.remote, self.id, ctrl)?);
        let progress = Mutex::new(progress);
        let first_error = Mutex::new(None);
        let process = |primary: bool| -> Result<()> {
            // 各分片线程独立打开文件，不用共享文件指针的 try_clone。
            let file = if primary {
                self.file.clone()
            } else {
                Arc::new(paths::open_source(self.local, ctrl).map_err(crate::control::file_error)?)
            };
            loop {
                check(ctrl)?;
                if failed.load(Ordering::Acquire) {
                    break;
                }
                let pos = next.fetch_add(1, Ordering::Relaxed);
                let Some(&index) = self.missing.get(pos) else {
                    break;
                };
                let server = {
                    let mut server = host.lock().map_err(|_| LOCAL)?;
                    if Instant::now() >= server.1 {
                        *server = self.client.locate(self.remote, self.id, ctrl)?;
                    }
                    server.0.clone()
                };
                if failed.load(Ordering::Acquire) {
                    break;
                }
                let n = self.upload_one(&file, &server, index, ctrl)?;
                progress.lock().map_err(|_| LOCAL)?.add(n);
            }
            Ok(())
        };
        let worker = |primary| {
            if let Err(e) = process(primary) {
                if !failed.swap(true, Ordering::AcqRel) {
                    *first_error.lock().unwrap_or_else(|err| err.into_inner()) = Some(e);
                }
            }
        };
        // 单分片小文件复用外层线程。大文件按需借用最多三个额外线程。
        std::thread::scope(|scope| {
            for _ in 1..count {
                // 资源紧张时退为更少线程，当前工作线程仍会处理全部剩余分片。
                if std::thread::Builder::new()
                    .name("FileFlow-Baidu-part".into())
                    .spawn_scoped(scope, || {
                        ctrl.tune_worker();
                        worker(false)
                    })
                    .is_err()
                {
                    break;
                }
            }
            worker(true);
        });
        if let Some(err) = first_error.into_inner().map_err(|_| LOCAL)? {
            return Err(err);
        }
        check(ctrl)
    }
}
fn reset_tail(file: &mut File, offset: u64) -> Result<()> {
    file.set_len(offset)
        .and_then(|_| file.seek(SeekFrom::Start(offset)))
        .map_err(|_| LOCAL)?;
    Ok(())
}

#[cfg(test)]
#[test]
fn bounded_slices_and_cancelled_reader() {
    assert_eq!(block_size(4 * GIB), 4 * MIB);
    assert_eq!(block_size(4 * GIB + 1), 16 * MIB);
    assert_eq!(block_size(10 * GIB), 16 * MIB);
    assert_eq!(block_size(10 * GIB + 1), 32 * MIB);
    assert_eq!(block_size(20 * GIB), 32 * MIB);
    assert!(missing_blocks(&json!([0, 1, 1]), 2).is_err());
    assert!(missing_blocks(&json!([2]), 2).is_err());
    let ctrl = Control::default();
    let mut part = ctrl.upload_reader(FileRange {
        source: Arc::new(File::open(std::env::current_exe().unwrap()).unwrap()),
        offset: 0,
        left: 1024,
    });
    ctrl.cancel();
    assert_eq!(
        part.read(&mut [0; 16]).unwrap_err().kind(),
        io::ErrorKind::ConnectionAborted
    );
}
