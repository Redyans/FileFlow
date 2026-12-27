//! 115 生活开放平台连接器。
//!
//! 仅访问 115 官方 OAuth 及 OpenAPI。桌面授权使用官方 OAuth 2.0 + PKCE
//! 设备扫码流程，不读取网页登录 Cookie，也不把 AppSecret 嵌入客户端。

use crate::{
    baidu::Entry,
    core::paths::{open_read, open_source, open_source_meta},
    store::Res,
    Control,
};
use md5::Md5;
use reqwest::blocking::multipart::Form;
use reqwest::{
    blocking::{Client as Http, RequestBuilder, Response},
    header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, DATE, RANGE},
    redirect::Policy,
    Url,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const API: &str = "https://proapi.115.com/open";
const AUTH: &str = "https://passportapi.115.com/open";
const QR: &str = "https://qrcodeapi.115.com";
const PAGE: usize = 1150;
const MAX_DIRECTORY_ENTRIES: usize = 500_000;
const PART_SIZE: u64 = 8 * 1024 * 1024;
const MAX_ACTIVE_PARTS: usize = 8;
const INVALID: &str = "115 官方接口返回信息不完整，为保护文件已停止操作。请刷新后重试";

type Result<T> = Res<T>;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn check(c: &Control) -> Result<()> {
    c.check().map_err(|_| "115 网盘操作已取消".into())
}

fn http() -> Result<Http> {
    Http::builder()
        .user_agent("FileFlow/0.4 (115 Open Platform)")
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|_| "无法初始化 115 HTTPS 客户端".into())
}

fn send(request: RequestBuilder) -> Result<Response> {
    request.send().map_err(|e| {
        if e.is_timeout() {
            "115 请求超时，请检查网络后重试".to_owned()
        } else if e.is_connect() {
            "连接 115 失败，请检查网络、系统时间和证书".to_owned()
        } else {
            "115 请求失败，请检查网络后重试".to_owned()
        }
    })
}

fn response_json(r: Response) -> Result<Value> {
    if !r.status().is_success() {
        return Err(format!(
            "115 请求失败（HTTP {}），请检查授权与网络后重试",
            r.status().as_u16()
        ));
    }
    const LIMIT: u64 = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    r.take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "115 响应中断，请重试")?;
    if bytes.len() as u64 > LIMIT {
        return Err(INVALID.into());
    }
    serde_json::from_slice(&bytes).map_err(|_| INVALID.into())
}

fn api_error(v: &Value) -> String {
    let code = v["code"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| v["code"].as_i64().map(|x| x.to_string()))
        .or_else(|| v["errno"].as_i64().map(|x| x.to_string()))
        .unwrap_or_default();
    match code.as_str() {
        "40140116" | "40140119" | "40140120" | "40140137" => {
            "115 授权已失效，请停止重试并重新授权".into()
        }
        "40140125" | "40140126" => "115 授权已过期，请重新授权".into(),
        "20009" | "20018" => "115 目标目录不存在或不可写，请刷新后重试".into(),
        "" => "115 操作失败，请检查应用权限、网盘空间和网络后重试".into(),
        _ => format!("115 操作失败（错误码 {code}），请检查应用权限、网盘空间和接口额度"),
    }
}

fn verify_api(v: &Value) -> Result<()> {
    let state_failed = v["state"].as_bool() == Some(false)
        || v["state"].as_i64() == Some(0)
        || v["state"].as_str() == Some("0");
    let code_failed = v["code"].as_i64().is_some_and(|n| n != 0)
        || v["code"]
            .as_str()
            .is_some_and(|s| !s.is_empty() && s != "0");
    if state_failed || code_failed {
        Err(api_error(v))
    } else {
        Ok(())
    }
}

fn b64(data: &[u8], url_safe: bool, padding: bool) -> String {
    const STANDARD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const URL_SAFE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let alphabet = if url_safe { URL_SAFE } else { STANDARD };
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let a = chunk[0] as u32;
        let b = chunk.get(1).copied().unwrap_or(0) as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        out.push(alphabet[((a >> 2) & 0x3f) as usize] as char);
        out.push(alphabet[(((a << 4) | (b >> 4)) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(alphabet[(((b << 2) | (c >> 6)) & 0x3f) as usize] as char);
        } else if padding {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(alphabet[(c & 0x3f) as usize] as char);
        } else if padding {
            out.push('=');
        }
    }
    out
}

fn random_verifier() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| "无法生成安全的 115 授权随机值")?;
    // 64 个十六进制字符符合 RFC 7636 verifier 的长度和字符集。
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn sha1_bytes(data: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(data);
    h.finalize().into()
}

fn sha256_bytes(data: &[u8]) -> Result<[u8; 32]> {
    #[cfg(target_os = "windows")]
    {
        use std::ptr::null;
        use windows_sys::Win32::Security::Cryptography::{
            CryptAcquireContextW, CryptCreateHash, CryptDestroyHash, CryptGetHashParam,
            CryptHashData, CryptReleaseContext, CALG_SHA_256, CRYPT_VERIFYCONTEXT, HP_HASHVAL,
            PROV_RSA_AES,
        };
        let mut provider = 0usize;
        // SAFETY: null strings with CRYPT_VERIFYCONTEXT request an ephemeral provider context.
        if unsafe {
            CryptAcquireContextW(
                &mut provider,
                null(),
                null(),
                PROV_RSA_AES,
                CRYPT_VERIFYCONTEXT,
            )
        } == 0
        {
            return Err("无法初始化 Windows SHA-256 服务".into());
        }
        let mut hash = 0usize;
        // SAFETY: provider is a valid acquired handle and hash points to writable storage.
        if unsafe { CryptCreateHash(provider, CALG_SHA_256, 0, 0, &mut hash) } == 0 {
            // SAFETY: provider was acquired above and is still live.
            unsafe { CryptReleaseContext(provider, 0) };
            return Err("无法初始化 115 PKCE 校验".into());
        }
        // SAFETY: data remains readable for the duration of the synchronous hash call.
        let hashed = unsafe { CryptHashData(hash, data.as_ptr(), data.len() as u32, 0) } != 0;
        let mut output = [0u8; 32];
        let mut length = output.len() as u32;
        // SAFETY: output is writable for the supplied length and hash is valid.
        let extracted =
            unsafe { CryptGetHashParam(hash, HP_HASHVAL, output.as_mut_ptr(), &mut length, 0) }
                != 0;
        // SAFETY: both handles were created above and are released exactly once.
        unsafe {
            CryptDestroyHash(hash);
            CryptReleaseContext(provider, 0);
        }
        if !hashed || !extracted || length != 32 {
            return Err("Windows SHA-256 计算失败，115 授权已取消".into());
        }
        Ok(output)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = data;
        Err("115 PKCE 授权仅支持 Windows 客户端".into())
    }
}

fn code_challenge(verifier: &str) -> Result<String> {
    Ok(b64(&sha256_bytes(verifier.as_bytes())?, true, false))
}

fn token(auth: &mut super::Auth, http: &Http) -> Result<String> {
    if auth.access_token.trim().is_empty() {
        return Err("请先在连接管理中完成 115 网盘授权".into());
    }
    if auth.expires_at == 0 || auth.expires_at > now().saturating_add(90) {
        return Ok(auth.access_token.clone());
    }
    if auth.refresh_token.trim().is_empty() {
        return Err("115 授权已过期，请重新扫码授权".into());
    }
    let r = send(
        http.post(format!("{AUTH}/refreshToken"))
            .form(&[("refresh_token", auth.refresh_token.as_str())]),
    )?;
    let v = response_json(r)?;
    verify_api(&v)?;
    let data = &v["data"];
    let access = data["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(INVALID)?;
    let refresh = data["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(INVALID)?;
    let expires = data["expires_in"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or(INVALID)?;
    // 令牌是轮换的一组，只在新的一组完整验证后一起替换。
    auth.access_token = access.to_owned();
    auth.refresh_token = refresh.to_owned();
    auth.expires_at = now().saturating_add(expires);
    Ok(auth.access_token.clone())
}

fn request_json(
    http: &Http,
    auth: &Arc<Mutex<super::Auth>>,
    request: RequestBuilder,
    c: &Control,
) -> Result<Value> {
    check(c)?;
    let bearer = {
        let mut guard = auth.lock().map_err(|_| "115 连接数据不可用")?;
        token(&mut guard, http)?
    };
    let r = send(request.header(AUTHORIZATION, format!("Bearer {bearer}")))?;
    let v = response_json(r)?;
    verify_api(&v)?;
    Ok(v)
}

fn valid_path(path: &str) -> Result<()> {
    if path == "/" {
        return Ok(());
    }
    if !path.starts_with('/')
        || path[1..].split('/').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || part.contains('\\')
                || part.chars().any(char::is_control)
        })
    {
        return Err("115 路径必须以 / 开头，不能包含空目录名、反斜杠、. 或 ..".into());
    }
    Ok(())
}

fn path_parts(path: &str) -> Result<(&str, &str)> {
    valid_path(path)?;
    let (parent, name) = path.rsplit_once('/').ok_or("115 路径格式无效")?;
    if name.is_empty() {
        return Err("115 路径不能包含空文件名".into());
    }
    Ok((if parent.is_empty() { "/" } else { parent }, name))
}

#[derive(Clone)]
struct Remote {
    fid: String,
    pick_code: String,
}

#[derive(Clone)]
pub(super) struct Client {
    http: Http,
    auth: Arc<Mutex<super::Auth>>,
    paths: Arc<Mutex<HashMap<String, String>>>,
    ids: Arc<Mutex<HashMap<u64, Remote>>>,
    workers: Arc<AtomicUsize>,
    parts: Arc<PartSlots>,
}

impl Client {
    pub(super) fn new(auth: Arc<Mutex<super::Auth>>) -> Result<Self> {
        let a = auth.lock().map_err(|_| "115 连接数据不可用")?;
        if a.client_id.trim().is_empty() {
            return Err("请填写已获批 115 开放平台应用的 AppID".into());
        }
        if a.access_token.trim().is_empty() && a.refresh_token.trim().is_empty() {
            return Err("请先在连接管理中完成 115 网盘扫码授权".into());
        }
        drop(a);
        let mut paths = HashMap::new();
        paths.insert("/".into(), "0".into());
        Ok(Self {
            http: http()?,
            auth,
            paths: Arc::new(Mutex::new(paths)),
            ids: Default::default(),
            workers: Arc::new(AtomicUsize::new(4)),
            parts: Default::default(),
        })
    }

    fn get(&self, path: &str, query: &[(&str, String)], c: &Control) -> Result<Value> {
        let request = self.http.get(format!("{API}{path}")).query(query);
        request_json(&self.http, &self.auth, request, c)
    }

    fn post_multipart(&self, path: &str, fields: &[(&str, String)], c: &Control) -> Result<Value> {
        let mut form = Form::new();
        for (key, value) in fields {
            form = form.text((*key).to_owned(), value.clone());
        }
        let request = self.http.post(format!("{API}{path}")).multipart(form);
        request_json(&self.http, &self.auth, request, c)
    }

    fn list_id(&self, cid: &str, c: &Control) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut offset = 0usize;
        loop {
            check(c)?;
            let v = self.get(
                "/ufile/files",
                &[
                    ("cid", cid.to_owned()),
                    ("cur", "1".into()),
                    ("show_dir", "1".into()),
                    ("limit", PAGE.to_string()),
                    ("offset", offset.to_string()),
                ],
                c,
            )?;
            let rows = v["data"].as_array().ok_or(INVALID)?;
            if rows.is_empty() {
                break;
            }
            if out.len().saturating_add(rows.len()) > MAX_DIRECTORY_ENTRIES {
                return Err(
                    "115 单个目录超过 50 万项，已停止扫描以控制内存。请拆分目录后重试".into(),
                );
            }
            out.extend(rows.iter().cloned());
            if rows.len() < PAGE {
                break;
            }
            offset = offset.checked_add(rows.len()).ok_or(INVALID)?;
        }
        Ok(out)
    }

    fn parse_row(row: &Value) -> Result<(String, String, bool, u64, u64, String, String)> {
        let fid = row["fid"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?
            .to_owned();
        let name = row["fn"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?
            .to_owned();
        let is_dir = row["fc"].as_str() == Some("0") || row["fc"].as_i64() == Some(0);
        let size = row["fs"]
            .as_u64()
            .or_else(|| row["fs"].as_str()?.parse().ok())
            .unwrap_or(0);
        let modified = row["uet"]
            .as_u64()
            .or_else(|| row["uet"].as_str()?.parse().ok())
            .or_else(|| row["upt"].as_u64())
            .unwrap_or(0);
        let sha1 = row["sha1"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let pick = row["pc"].as_str().unwrap_or_default().to_owned();
        Ok((fid, name, is_dir, size, modified, sha1, pick))
    }

    fn remember(&self, entry: &Entry, fid: String, pick_code: String) -> Result<()> {
        self.ids
            .lock()
            .map_err(|_| "115 连接数据不可用")?
            .insert(entry.id, Remote { fid, pick_code });
        if entry.is_dir {
            self.paths.lock().map_err(|_| "115 连接数据不可用")?.insert(
                entry.path.clone(),
                self.ids
                    .lock()
                    .map_err(|_| "115 连接数据不可用")?
                    .get(&entry.id)
                    .map(|r| r.fid.clone())
                    .ok_or(INVALID)?,
            );
        }
        Ok(())
    }

    fn row_entry(&self, parent: &str, row: &Value) -> Result<Entry> {
        let (fid, name, is_dir, size, modified, sha1, pick_code) = Self::parse_row(row)?;
        let path = if parent == "/" {
            format!("/{name}")
        } else {
            format!("{}/{name}", parent.trim_end_matches('/'))
        };
        let entry = Entry {
            path,
            is_dir,
            size,
            modified,
            id: super::id(&fid),
            // native::Drive 当前将 40 位摘要放在 md5 字段。115 提供的是 SHA-1。
            md5: sha1,
        };
        self.remember(&entry, fid, pick_code)?;
        Ok(entry)
    }

    fn find_child(&self, parent_id: &str, name: &str, c: &Control) -> Result<Option<Value>> {
        Ok(self
            .list_id(parent_id, c)?
            .into_iter()
            .find(|row| row["fn"].as_str() == Some(name)))
    }

    fn resolve_dir(&self, path: &str, create: bool, c: &Control) -> Result<String> {
        valid_path(path)?;
        if path == "/" {
            return Ok("0".into());
        }
        if let Some(id) = self
            .paths
            .lock()
            .map_err(|_| "115 连接数据不可用")?
            .get(path)
            .cloned()
        {
            return Ok(id);
        }
        let mut current_id = "0".to_owned();
        let mut current_path = String::new();
        for part in path[1..].split('/') {
            current_path.push('/');
            current_path.push_str(part);
            if let Some(id) = self
                .paths
                .lock()
                .map_err(|_| "115 连接数据不可用")?
                .get(&current_path)
                .cloned()
            {
                current_id = id;
                continue;
            }
            let row = self.find_child(&current_id, part, c)?;
            let fid = if let Some(row) = row {
                let (fid, _, is_dir, _, _, _, _) = Self::parse_row(&row)?;
                if !is_dir {
                    return Err(format!("115 路径中的「{part}」是文件，不是目录"));
                }
                fid
            } else if create {
                let v = self.post_multipart(
                    "/folder/add",
                    &[("pid", current_id.clone()), ("file_name", part.to_owned())],
                    c,
                )?;
                v["data"]["file_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or(INVALID)?
                    .to_owned()
            } else {
                return Err(super::MISSING.into());
            };
            self.paths
                .lock()
                .map_err(|_| "115 连接数据不可用")?
                .insert(current_path.clone(), fid.clone());
            current_id = fid;
        }
        Ok(current_id)
    }

    fn account(&self, c: &Control) -> Result<u64> {
        let v = self.get("/user/info", &[], c)?;
        v["data"]["user_id"]
            .as_u64()
            .or_else(|| v["data"]["user_id"].as_str()?.parse().ok())
            .ok_or_else(|| INVALID.into())
    }

    fn list(&self, path: &str, c: &Control) -> Result<Vec<Entry>> {
        valid_path(path)?;
        let cid = self.resolve_dir(path, false, c)?;
        self.list_id(&cid, c)?
            .iter()
            .map(|row| self.row_entry(path, row))
            .collect()
    }

    fn stat(&self, path: &str, c: &Control) -> Result<Entry> {
        valid_path(path)?;
        if path == "/" {
            let e = Entry {
                path: "/".into(),
                is_dir: true,
                size: 0,
                modified: 0,
                id: super::id("0"),
                md5: String::new(),
            };
            self.remember(&e, "0".into(), String::new())?;
            return Ok(e);
        }
        let (parent_path, name) = path_parts(path)?;
        let parent = self.resolve_dir(parent_path, false, c)?;
        let row = self.find_child(&parent, name, c)?.ok_or(super::MISSING)?;
        self.row_entry(parent_path, &row)
    }

    fn move_file(&self, from: &str, to: &str, c: &Control) -> Result<()> {
        valid_path(from)?;
        valid_path(to)?;
        if from == "/" || to == "/" || from == to {
            return Err("不能移动 115 网盘根目录或移动到原位置".into());
        }
        let src = self.stat(from, c)?;
        let remote = self
            .ids
            .lock()
            .map_err(|_| "115 连接数据不可用")?
            .get(&src.id)
            .cloned()
            .ok_or(INVALID)?;
        let (to_parent_path, to_name) = path_parts(to)?;
        let target_parent = self.resolve_dir(to_parent_path, true, c)?;
        if self.find_child(&target_parent, to_name, c)?.is_some() {
            return Err("115 目标已存在，未覆盖。请重新预览并选择冲突处理方式".into());
        }
        let old_parent_path = path_parts(from)?.0.to_owned();
        let old_parent = self.resolve_dir(&old_parent_path, false, c)?;
        self.post_multipart(
            "/ufile/move",
            &[
                ("file_ids", remote.fid.clone()),
                ("to_cid", target_parent.clone()),
            ],
            c,
        )?;
        let old_name = from.rsplit('/').next().ok_or(INVALID)?;
        if old_name != to_name {
            let rename = self.post_multipart(
                "/ufile/update",
                &[
                    ("file_id", remote.fid.clone()),
                    ("file_name", to_name.to_owned()),
                ],
                c,
            );
            if let Err(error) = rename {
                // API 没有原子移动并改名操作，尽力回滚目录移动，保留可理解错误。
                let rollback = self.post_multipart(
                    "/ufile/move",
                    &[("file_ids", remote.fid.clone()), ("to_cid", old_parent)],
                    c,
                );
                if rollback.is_err() {
                    return Err(
                        "115 文件已移动，但改名和自动回滚均失败。请刷新云端目录后检查".into(),
                    );
                }
                return Err(error);
            }
        }
        let mut paths = self.paths.lock().map_err(|_| "115 连接数据不可用")?;
        paths.remove(from);
        if src.is_dir {
            let old_prefix = format!("{}/", from.trim_end_matches('/'));
            let moved: Vec<_> = paths
                .iter()
                .filter(|(path, _)| path.starts_with(&old_prefix))
                .map(|(path, id)| (path.clone(), id.clone()))
                .collect();
            for (path, _) in &moved {
                paths.remove(path);
            }
            paths.insert(to.to_owned(), remote.fid.clone());
            for (old_path, id) in moved {
                let suffix = old_path.strip_prefix(from).ok_or(INVALID)?;
                paths.insert(format!("{to}{suffix}"), id);
            }
        }
        Ok(())
    }

    fn validate_size(&self, size: u64) -> Result<()> {
        if size.div_ceil(PART_SIZE) > 10_000 {
            return Err(
                "115 当前客户端最多处理 1 万个上传分片。具体单文件上限由账号权益和服务端限制决定"
                    .into(),
            );
        }
        Ok(())
    }

    fn validate_writable(&self, path: &str) -> Result<()> {
        valid_path(path)
    }

    fn download_url(&self, entry: &Entry, c: &Control) -> Result<Url> {
        if entry.is_dir {
            return Err("请选择 115 云盘文件，不要选择文件夹".into());
        }
        let remote = self
            .ids
            .lock()
            .map_err(|_| "115 连接数据不可用")?
            .get(&entry.id)
            .cloned()
            .ok_or("115 云端文件标识已过期，请重新预览")?;
        if remote.pick_code.is_empty() {
            return Err("115 文件列表未返回下载凭证，请刷新后重试".into());
        }
        let v = self.post_multipart("/ufile/downurl", &[("pick_code", remote.pick_code)], c)?;
        let url = v["data"][&remote.fid]["url"]["url"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?;
        safe_https_url(url)
    }

    fn stream_range(&self, entry: &Entry, offset: Option<u64>, c: &Control) -> Result<Response> {
        let url = self.download_url(entry, c)?;
        check(c)?;
        let mut request = self.http.get(url);
        if let Some(offset) = offset.filter(|n| *n > 0) {
            request = request.header(RANGE, format!("bytes={offset}-"));
        }
        let response = send(request)?;
        if !response.status().is_success() {
            return Err("115 文件下载地址失效，请刷新清单后重试".into());
        }
        Ok(response)
    }

    fn stream(&self, entry: &Entry, c: &Control) -> Result<Response> {
        self.stream_range(entry, None, c)
    }

    fn download_file(&self, entry: &Entry, local: &Path, c: &Control) -> Result<()> {
        check(c)?;
        if entry.is_dir || entry.size > i64::MAX as u64 {
            return Err("请选择有效的 115 云端文件".into());
        }
        let target = crate::core::paths::root(local).map_err(crate::store::err)?;
        if crate::core::paths::metadata(&target)
            .map_err(crate::store::err)?
            .is_some()
        {
            return Err("本地已存在同名文件，未覆盖，请重新预览".into());
        }
        let parent = target.parent().ok_or("无法确定 115 下载目录")?;
        crate::core::paths::prepare_root(parent).map_err(crate::store::err)?;
        let parts = parent.join(".FileFlowParts");
        fs::create_dir_all(&parts).map_err(crate::store::err)?;
        let mut key = blake3::Hasher::new();
        key.update(target.as_os_str().to_string_lossy().as_bytes());
        key.update(&entry.id.to_le_bytes());
        key.update(entry.path.as_bytes());
        let key = &key.finalize().to_hex()[..32];
        let partial = parts.join(format!("{key}.p115.part"));
        let meta_path = parts.join(format!("{key}.p115.json"));
        let expected = DownloadState {
            remote_id: entry.id,
            remote_path: entry.path.clone(),
            size: entry.size,
            sha1: entry.md5.to_ascii_lowercase(),
        };
        let valid_state = fs::read(&meta_path)
            .ok()
            .filter(|bytes| bytes.len() <= 64 * 1024)
            .and_then(|bytes| crate::platform::protect(&bytes, false).ok())
            .and_then(|bytes| serde_json::from_slice::<DownloadState>(&bytes).ok())
            .is_some_and(|saved| saved == expected);
        if !valid_state {
            let _ = fs::remove_file(&partial);
            let _ = fs::remove_file(&meta_path);
        }
        write_download_state(&meta_path, &expected)?;

        let mut offset = fs::metadata(&partial).map(|m| m.len()).unwrap_or(0);
        if offset > entry.size {
            let _ = fs::remove_file(&partial);
            offset = 0;
        }
        if offset == entry.size && partial.exists() && verify_download(&partial, entry, c)? {
            crate::core::paths::publish(&partial, &target).map_err(crate::store::err)?;
            let _ = fs::remove_file(&meta_path);
            return Ok(());
        }
        if offset == entry.size {
            let _ = fs::remove_file(&partial);
            offset = 0;
        }
        c.add(offset);

        loop {
            check(c)?;
            let requested_offset = offset;
            let mut response =
                self.stream_range(entry, (requested_offset > 0).then_some(requested_offset), c)?;
            let status = response.status().as_u16();
            let mut append = false;
            let mut chunk_length = None;
            if status == 206 {
                if let Some((start, end, total)) = response
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range)
                {
                    if start == requested_offset
                        && total == entry.size
                        && end >= start
                        && end < total
                    {
                        append = requested_offset > 0;
                        chunk_length = Some(end - start + 1);
                    }
                }
                if chunk_length.is_none() {
                    // The server did not confirm the requested byte interval. Discard that
                    // response and safely restart with a fresh full request.
                    response = self.stream_range(entry, None, c)?;
                    if response.status().as_u16() != 200 {
                        return Err("115 下载未返回可验证的完整文件，已保留临时数据".into());
                    }
                    offset = 0;
                    append = false;
                }
            } else if status == 200 {
                // Range may be unsupported. A full 200 response is used from byte zero.
                offset = 0;
                append = false;
            } else {
                return Err("115 下载请求未能读取文件数据".into());
            }

            let expected_chunk = chunk_length;
            let mut output = if append {
                OpenOptions::new()
                    .append(true)
                    .open(&partial)
                    .map_err(crate::store::err)?
            } else {
                OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&partial)
                    .map_err(crate::store::err)?
            };
            let mut received = 0u64;
            let mut buffer = vec![0u8; 1024 * 1024];
            loop {
                check(c)?;
                let n = response
                    .read(&mut buffer)
                    .map_err(|_| "115 下载中断，已保留临时文件供续传")?;
                if n == 0 {
                    break;
                }
                received = received
                    .checked_add(n as u64)
                    .ok_or("115 下载大小超出支持范围")?;
                if let Some(expected_chunk) = expected_chunk {
                    if received > expected_chunk {
                        return Err("115 返回的分段数据超过 Content-Range，已保留临时文件".into());
                    }
                }
                if offset.saturating_add(received) > entry.size {
                    return Err("115 返回的文件超过清单大小，已保留临时文件".into());
                }
                c.pace_download(n as u64)?;
                output.write_all(&buffer[..n]).map_err(crate::store::err)?;
                c.add(n as u64);
            }
            output.sync_all().map_err(crate::store::err)?;
            if expected_chunk.is_some_and(|expected| received != expected) {
                return Err("115 分段下载未完成，临时文件已保留供续传".into());
            }
            offset = fs::metadata(&partial).map_err(crate::store::err)?.len();
            if offset > entry.size {
                return Err("115 下载结果超过文件清单大小，临时文件已保留".into());
            }
            if offset == entry.size {
                break;
            }
            if expected_chunk.is_none() {
                return Err("115 完整下载未达到文件清单大小，临时文件已保留供续传".into());
            }
        }

        if !verify_download(&partial, entry, c)? {
            let _ = fs::remove_file(&partial);
            let _ = fs::remove_file(&meta_path);
            return Err("115 下载校验失败，云端文件可能已变化。请刷新清单后重试".into());
        }
        check(c)?;
        crate::core::paths::publish(&partial, &target).map_err(crate::store::err)?;
        let _ = fs::remove_file(&meta_path);
        Ok(())
    }
}

impl super::Drive for Client {
    fn account_id(&self, c: &Control) -> Result<u64> {
        self.account(c)
    }
    fn list(&self, path: &str, c: &Control) -> Result<Vec<Entry>> {
        self.list(path, c)
    }
    fn stat(&self, path: &str, c: &Control) -> Result<Entry> {
        self.stat(path, c)
    }
    fn move_file(&self, from: &str, to: &str, c: &Control) -> Result<()> {
        self.move_file(from, to, c)
    }
    fn ensure_dir(&self, path: &str, c: &Control) -> Result<()> {
        self.resolve_dir(path, true, c).map(|_| ())
    }
    fn upload(&self, local: &Path, remote: &str, state_dir: &Path, c: &Control) -> Result<()> {
        self.upload_file(local, remote, state_dir, c)
    }
    fn validate_size(&self, size: u64) -> Result<()> {
        self.validate_size(size)
    }
    fn validate_writable(&self, path: &str) -> Result<()> {
        self.validate_writable(path)
    }
    fn stream(&self, entry: &Entry, c: &Control) -> Result<Response> {
        self.stream(entry, c)
    }
    fn download(&self, entry: &Entry, local: &Path, c: &Control) -> Result<()> {
        self.download_file(entry, local, c)
    }
    fn set_workers(&self, workers: usize) {
        self.workers
            .store(workers.clamp(1, MAX_ACTIVE_PARTS), Ordering::Relaxed);
    }
}

// All files in the job share up to eight 8 MiB request bodies. Reserve before
// reading a part. Only checkpoint publication needs a lock after the request.
#[derive(Default)]
struct PartSlots {
    active: Mutex<usize>,
    available: Condvar,
}

struct PartPermit<'a>(&'a PartSlots);

impl Drop for PartPermit<'_> {
    fn drop(&mut self) {
        let mut active = self.0.active.lock().unwrap_or_else(|e| e.into_inner());
        *active -= 1;
        self.0.available.notify_one();
    }
}

impl PartSlots {
    fn acquire(&self, cap: usize, c: &Control, wait: bool) -> Result<Option<PartPermit<'_>>> {
        loop {
            check(c)?;
            let mut active = self.active.lock().map_err(|_| "115 分片调度异常")?;
            if *active < c.limit(cap.min(MAX_ACTIVE_PARTS)) {
                *active += 1;
                return Ok(Some(PartPermit(self)));
            }
            if !wait {
                return Ok(None);
            }
            drop(
                self.available
                    .wait_timeout(active, Duration::from_millis(50))
                    .map_err(|_| "115 分片调度异常")?,
            );
        }
    }

    fn run<'a>(
        &'a self,
        count: usize,
        cap: usize,
        c: &Control,
        upload: impl Fn(usize) -> Result<()> + Sync,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let worker = |mut permit: PartPermit<'a>, main: bool| -> Result<()> {
            while !stop.load(Ordering::Relaxed) {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= count {
                    break;
                }
                check(c)?;
                upload(i).inspect_err(|_| stop.store(true, Ordering::Relaxed))?;
                drop(permit);
                if next.load(Ordering::Relaxed) >= count || stop.load(Ordering::Relaxed) {
                    break;
                }
                let Some(slot) = self.acquire(cap, c, main)? else {
                    break;
                };
                permit = slot;
            }
            Ok(())
        };
        // Use the existing file worker for the first part. Helpers only start
        // when a permit is available, avoiding a thread per waiting part.
        let first = self.acquire(cap, c, true)?.ok_or("115 分片调度异常")?;
        thread::scope(|scope| {
            let mut helpers = Vec::new();
            for _ in 1..count.min(cap).min(MAX_ACTIVE_PARTS) {
                let Some(slot) = self.acquire(cap, c, false)? else {
                    break;
                };
                let work = &worker;
                helpers.push(scope.spawn(move || {
                    c.tune_worker();
                    work(slot, false)
                }));
            }
            let mut result = worker(first, true);
            for handle in helpers {
                let joined = handle
                    .join()
                    .unwrap_or_else(|_| Err("115 上传工作线程异常退出".into()));
                result = result.and(joined);
            }
            result
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct UploadState {
    remote: String,
    sha1: String,
    size: u64,
    pick_code: String,
    bucket: String,
    object: String,
    upload_id: String,
    etags: Vec<Option<String>>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct DownloadState {
    remote_id: u64,
    remote_path: String,
    size: u64,
    sha1: String,
}

fn write_download_state(path: &Path, state: &DownloadState) -> Result<()> {
    let temp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(state).map_err(|_| "无法保存 115 下载状态")?;
    let bytes = crate::platform::protect(&bytes, true)?;
    fs::write(&temp, bytes).map_err(crate::store::err)?;
    if path.exists() {
        fs::remove_file(path).map_err(crate::store::err)?;
    }
    fs::rename(&temp, path).map_err(crate::store::err)
}

fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?, total.parse().ok()?))
}

fn verify_download(path: &Path, entry: &Entry, c: &Control) -> Result<bool> {
    let mut file = open_read(path).map_err(crate::control::file_error)?;
    if file.metadata().map_err(crate::control::file_error)?.len() != entry.size {
        return Ok(false);
    }
    if entry.md5.len() != 40 {
        return Ok(true);
    }
    let mut hash = Sha1::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        check(c)?;
        let n = file.read(&mut buffer).map_err(crate::control::file_error)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(entry
        .md5
        .eq_ignore_ascii_case(&format!("{:x}", hash.finalize())))
}

#[derive(Clone)]
struct Sts {
    access_key: String,
    secret: String,
    security_token: String,
    endpoint: String,
    limiter: Option<Arc<RateLimiter>>,
}

struct RateLimiter {
    bytes_per_second: u64,
    started: std::time::Instant,
    reserved: std::sync::atomic::AtomicU64,
}

impl RateLimiter {
    fn wait(&self, bytes: u64, c: &Control) -> Result<()> {
        let target = self
            .reserved
            .fetch_add(bytes, Ordering::Relaxed)
            .saturating_add(bytes);
        let rate = self.bytes_per_second.max(1);
        let nanos = (target / rate)
            .saturating_mul(1_000_000_000)
            .saturating_add((target % rate).saturating_mul(1_000_000_000) / rate);
        let deadline = self.started + Duration::from_nanos(nanos);
        loop {
            check(c)?;
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            thread::sleep(remaining.min(Duration::from_millis(25)));
        }
    }
}

fn state_path(dir: &Path, remote: &str, sha1: &str) -> PathBuf {
    let mut h = blake3::Hasher::new();
    h.update(remote.as_bytes());
    h.update(&[0]);
    h.update(sha1.as_bytes());
    dir.join(format!("115-{}.json", &h.finalize().to_hex()[..32]))
}

fn save_upload_state(path: &Path, state: &UploadState) -> Result<()> {
    let parent = path.parent().ok_or("无法确定 115 续传状态目录")?;
    fs::create_dir_all(parent).map_err(crate::store::err)?;
    let plain = serde_json::to_vec(state).map_err(|_| "无法保存 115 续传状态")?;
    let bytes = crate::platform::protect(&plain, true)?;
    crate::store::atomic(path, &bytes)
}

fn read_upload_state(path: &Path) -> Option<UploadState> {
    let protected = fs::read(path).ok()?;
    if protected.len() > 1024 * 1024 {
        return None;
    }
    let plain = crate::platform::protect(&protected, false).ok()?;
    serde_json::from_slice(&plain).ok()
}

fn hash_file(path: &Path, c: &Control) -> Result<(String, String, u64, SystemTime)> {
    let (mut file, meta) = open_source_meta(path, c).map_err(crate::control::file_error)?;
    let size = meta.len();
    let modified = meta.modified().map_err(crate::control::file_error)?;
    let mut full = Sha1::new();
    let mut pre = Sha1::new();
    let mut remaining = 128 * 1024usize;
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        check(c)?;
        let n = file.read(&mut buffer).map_err(crate::control::file_error)?;
        if n == 0 {
            break;
        }
        full.update(&buffer[..n]);
        if remaining > 0 {
            let take = n.min(remaining);
            pre.update(&buffer[..take]);
            remaining -= take;
        }
    }
    let after = file.metadata().map_err(crate::control::file_error)?;
    if after.len() != size || after.modified().map_err(crate::control::file_error)? != modified {
        return Err("本地文件在校验期间发生变化，请重新预览".into());
    }
    Ok((
        format!("{:x}", full.finalize()),
        format!("{:x}", pre.finalize()),
        size,
        modified,
    ))
}

fn requested_sha1(path: &Path, range: &str, c: &Control) -> Result<String> {
    let (start, end) = range.split_once('-').ok_or(INVALID)?;
    let start = start.parse::<u64>().map_err(|_| INVALID)?;
    let end = end.parse::<u64>().map_err(|_| INVALID)?;
    if end < start || end - start > 32 * 1024 * 1024 {
        return Err("115 二次校验范围无效或超出安全限制".into());
    }
    let length = end - start + 1;
    let mut file = open_source(path, c).map_err(crate::control::file_error)?;
    if file
        .seek(SeekFrom::Start(start))
        .map_err(crate::control::file_error)?
        != start
    {
        return Err("无法读取 115 二次校验范围".into());
    }
    let mut hasher = Sha1::new();
    let mut buffer = vec![0; 256 * 1024];
    let mut remaining = length;
    while remaining > 0 {
        check(c)?;
        let n = file
            .read(&mut buffer[..(remaining as usize).min(256 * 1024)])
            .map_err(crate::control::file_error)?;
        if n == 0 {
            return Err("本地文件在 115 二次校验期间发生变化".into());
        }
        hasher.update(&buffer[..n]);
        remaining -= n as u64;
    }
    Ok(format!("{:X}", hasher.finalize()))
}

fn check_shared_source(local: &Path, size: u64, modified: SystemTime, c: &Control) -> Result<()> {
    if !c.deny_write() {
        let meta = crate::core::paths::metadata(local)
            .map_err(crate::control::file_error)?
            .ok_or("115 上传的本地文件已不存在，请重新预览")?;
        if !meta.is_file()
            || meta.len() != size
            || meta.modified().map_err(crate::control::file_error)? != modified
        {
            return Err("115 上传的本地文件已发生变化，请重新预览".into());
        }
    }
    Ok(())
}

fn safe_https_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| "115 返回的传输地址无效，已拒绝")?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err("115 返回了不安全的传输地址，已拒绝".into());
    }
    Ok(url)
}

fn safe_upload_endpoint(raw: &str) -> Result<Url> {
    let url = safe_https_url(raw)?;
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if host != "115.com" && !host.ends_with(".115.com") {
        return Err("115 上传接口返回了非官方域名，已拒绝".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("115 上传域名格式异常，已拒绝".into());
    }
    Ok(url)
}

fn object_url(endpoint: &Url, object: &str) -> Result<Url> {
    if object.trim().is_empty()
        || object.starts_with('/')
        || object
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err("115 上传对象标识无效，已拒绝".into());
    }
    let mut url = endpoint.clone();
    {
        let mut path = url.path_segments_mut().map_err(|_| INVALID)?;
        path.pop_if_empty();
        path.extend(object.split('/'));
    }
    Ok(url)
}

fn encode_object_query(url: &mut Url, pairs: &[(&str, String)]) {
    url.query_pairs_mut()
        .extend_pairs(pairs.iter().map(|(k, v)| (*k, v.as_str())));
}

fn canonical_resource(bucket: &str, url: &Url) -> String {
    let mut resource = format!("/{bucket}{}", url.path());
    if let Some(query) = url.query() {
        let mut values: Vec<&str> = query.split('&').collect();
        values.sort_unstable();
        resource.push('?');
        resource.push_str(&values.join("&"));
    }
    resource
}

fn date_header() -> String {
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = now();
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    let weekday = ((days + 4).rem_euclid(7)) as usize;
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[weekday],
        day,
        MONTHS[(month - 1) as usize],
        year,
        tod / 3600,
        (tod / 60) % 60,
        tod % 60
    )
}

fn hmac_sha1(key: &[u8], message: &[u8]) -> [u8; 20] {
    let mut block = [0x36u8; 64];
    let mut outer = [0x5cu8; 64];
    let k = if key.len() > 64 {
        sha1_bytes(key).to_vec()
    } else {
        key.to_vec()
    };
    for (i, value) in k.iter().enumerate() {
        block[i] ^= value;
        outer[i] ^= value;
    }
    let mut inner = Sha1::new();
    inner.update(block);
    inner.update(message);
    let digest = inner.finalize();
    let mut final_hash = Sha1::new();
    final_hash.update(outer);
    final_hash.update(digest);
    final_hash.finalize().into()
}

fn oss_headers(callback: Option<&Value>) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    if let Some(callback) = callback {
        if let Some(value) = callback["callback"].as_str().filter(|s| !s.is_empty()) {
            headers.push(("x-oss-callback".into(), value.to_owned()));
        }
        if let Some(value) = callback["callback_var"].as_str().filter(|s| !s.is_empty()) {
            headers.push(("x-oss-callback-var".into(), value.to_owned()));
        }
    }
    headers
}

fn oss_authorization(
    sts: &Sts,
    method: &str,
    content_md5: &str,
    content_type: &str,
    date: &str,
    headers: &[(String, String)],
    resource: &str,
) -> String {
    let mut canonical: Vec<_> = headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    canonical.sort_by(|a, b| a.0.cmp(&b.0));
    let canonical_headers = canonical
        .iter()
        .map(|(k, v)| format!("{k}:{v}\n"))
        .collect::<String>();
    let message =
        format!("{method}\n{content_md5}\n{content_type}\n{date}\n{canonical_headers}{resource}");
    format!(
        "OSS {}:{}",
        sts.access_key,
        b64(
            &hmac_sha1(sts.secret.as_bytes(), message.as_bytes()),
            false,
            true
        )
    )
}

fn oss_request(
    c: &Control,
    http: &Http,
    sts: &Sts,
    bucket: &str,
    url: Url,
    method: &str,
    content_type: &str,
    body: Vec<u8>,
    extra: Vec<(String, String)>,
) -> Result<Response> {
    let date = date_header();
    let body_md5 = if body.is_empty() {
        String::new()
    } else {
        b64(Md5::digest(&body).as_slice(), false, true)
    };
    let mut headers = extra;
    headers.push(("x-oss-security-token".into(), sts.security_token.clone()));
    let auth = oss_authorization(
        sts,
        method,
        &body_md5,
        content_type,
        &date,
        &headers,
        &canonical_resource(bucket, &url),
    );
    let request = match method {
        "PUT" => http.put(url),
        "POST" => http.post(url),
        "GET" => http.get(url),
        _ => return Err("115 上传请求方法无效".into()),
    }
    .header(AUTHORIZATION, auth)
    .header(DATE, date)
    .header(CONTENT_TYPE, content_type)
    .header(CONTENT_LENGTH, body.len());
    let request = if body_md5.is_empty() {
        request
    } else {
        request.header("content-md5", body_md5)
    };
    let request = headers
        .into_iter()
        .fold(request, |req, (name, value)| req.header(name, value));
    if method == "PUT" && !body.is_empty() {
        send(
            request
                .timeout(c.upload_timeout(60, body.len() as u64, MAX_ACTIVE_PARTS))
                .body(c.upload_body(body)),
        )
    } else {
        send(request.body(body))
    }
}

fn xml_value(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].trim().to_owned())
}

fn response_text(response: Response) -> Result<(u16, String)> {
    let status = response.status().as_u16();
    let mut body = Vec::new();
    response
        .take(2 * 1024 * 1024)
        .read_to_end(&mut body)
        .map_err(|_| "115 对象存储响应中断")?;
    let text = String::from_utf8_lossy(&body).into_owned();
    if !(200..300).contains(&status) || text.contains("<Error>") || text.contains("<Error ") {
        return Err("115 对象存储上传失败，请稍后重试。未完成的数据会保留以供续传".into());
    }
    Ok((status, text))
}

fn list_upload_fields(v: &Value, sts: &Sts) -> Result<(String, String, String, Value)> {
    let data = &v["data"];
    let bucket = data["bucket"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(INVALID)?
        .to_owned();
    let object = data["object"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(INVALID)?
        .to_owned();
    let endpoint = data["endpoint"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&sts.endpoint)
        .to_owned();
    let _ = safe_upload_endpoint(&endpoint)?;
    Ok((bucket, object, endpoint, data["callback"].clone()))
}

impl Client {
    fn get_sts(&self, c: &Control) -> Result<Sts> {
        let v = self.get("/upload/get_token", &[("upload_v2", "1".into())], c)?;
        let data = &v["data"];
        let endpoint = data["endpoint"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?
            .to_owned();
        let _ = safe_upload_endpoint(&endpoint)?;
        let rate = data["transfer_config"]["rate"]
            .as_u64()
            .or_else(|| {
                data["transfer_config"]["rate"]
                    .as_i64()
                    .and_then(|n| u64::try_from(n).ok())
            })
            .filter(|n| *n > 0)
            .map(|n| n.min(104_857_600));
        Ok(Sts {
            access_key: data["AccessKeyId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or(INVALID)?
                .to_owned(),
            secret: data["AccessKeySecret"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or(INVALID)?
                .to_owned(),
            security_token: data["SecurityToken"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or(INVALID)?
                .to_owned(),
            endpoint,
            limiter: rate.map(|bytes_per_second| {
                Arc::new(RateLimiter {
                    bytes_per_second,
                    started: std::time::Instant::now(),
                    reserved: std::sync::atomic::AtomicU64::new(0),
                })
            }),
        })
    }

    fn init_upload(
        &self,
        local: &Path,
        name: &str,
        size: u64,
        modified: SystemTime,
        target: &str,
        sha1: &str,
        preid: &str,
        c: &Control,
    ) -> Result<Value> {
        let mut fields = vec![
            ("file_name", name.to_owned()),
            ("file_size", size.to_string()),
            ("target", target.to_owned()),
            ("fileid", sha1.to_owned()),
            ("preid", preid.to_owned()),
            ("topupload", "0".into()),
            ("upload_v2", "1".into()),
        ];
        for attempt in 0..2 {
            check_shared_source(local, size, modified, c)?;
            let v = self.post_multipart("/upload/init", &fields, c)?;
            let data = &v["data"];
            let status = data["status"]
                .as_i64()
                .or_else(|| data["status"].as_str()?.parse().ok())
                .unwrap_or(0);
            match status {
                2 => return Ok(v),
                1 => return Ok(v),
                6 | 7 | 8 if attempt == 0 => {
                    let range = data["sign_check"].as_str().ok_or(INVALID)?;
                    let key = data["sign_key"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or(INVALID)?
                        .to_owned();
                    let signed = requested_sha1(local, range, c)?;
                    fields.retain(|(name, _)| *name != "sign_key" && *name != "sign_val");
                    fields.push(("sign_key", key));
                    fields.push(("sign_val", signed));
                }
                _ => {
                    return Err("115 上传初始化返回了未支持的状态，请检查应用权限或网盘限制".into())
                }
            }
        }
        Err("115 上传二次校验失败，请重试".into())
    }

    fn upload_file(&self, local: &Path, remote: &str, state_dir: &Path, c: &Control) -> Result<()> {
        self.validate_writable(remote)?;
        let (parent_path, name) = path_parts(remote)?;
        let (sha1, preid, size, modified) = hash_file(local, c)?;
        self.validate_size(size)?;
        let parent_id = self.resolve_dir(parent_path, true, c)?;
        let checkpoint = state_path(state_dir, remote, &sha1);
        let mut saved = read_upload_state(&checkpoint).filter(|state| {
            state.remote == remote
                && state.sha1 == sha1
                && state.size == size
                && !state.pick_code.is_empty()
        });
        if let Some(existing) = self.find_child(&parent_id, name, c)? {
            let (_, _, is_dir, existing_size, _, existing_sha1, _) = Self::parse_row(&existing)?;
            if !is_dir && existing_size == size && existing_sha1.eq_ignore_ascii_case(&sha1) {
                let _ = fs::remove_file(&checkpoint);
                return Ok(());
            }
            return Err("115 目标已存在，未覆盖。请重新预览并选择冲突处理方式".into());
        }
        let target = format!("U_1_{parent_id}");
        let scheduled = if let Some(state) = saved.as_ref() {
            check_shared_source(local, size, modified, c)?;
            let v = self.post_multipart(
                "/upload/resume",
                &[
                    ("file_size", size.to_string()),
                    ("target", target.clone()),
                    ("fileid", sha1.clone()),
                    ("pick_code", state.pick_code.clone()),
                    ("upload_v2", "1".into()),
                ],
                c,
            )?;
            let status = v["data"]["status"]
                .as_i64()
                .or_else(|| v["data"]["status"].as_str()?.parse().ok())
                .unwrap_or(1);
            if status == 2 {
                let _ = fs::remove_file(&checkpoint);
                return Ok(());
            }
            if status != 1 {
                return Err("115 上传续传状态无效，请重新预览".into());
            }
            v
        } else {
            self.init_upload(local, name, size, modified, &target, &sha1, &preid, c)?
        };
        let status = scheduled["data"]["status"]
            .as_i64()
            .or_else(|| scheduled["data"]["status"].as_str()?.parse().ok())
            .unwrap_or(0);
        if status == 2 {
            let _ = fs::remove_file(&checkpoint);
            return Ok(());
        }
        let data = &scheduled["data"];
        let pick_code = data["pick_code"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?
            .to_owned();
        let sts = self.get_sts(c)?;
        let (bucket, object, endpoint, callback) = list_upload_fields(&scheduled, &sts)?;
        if let Some(state) = saved.as_ref() {
            if state.bucket != bucket || state.object != object {
                saved = None;
            }
        }
        let endpoint_url = safe_upload_endpoint(&endpoint)?;
        let object_url = object_url(&endpoint_url, &object)?;
        let mut state = saved.unwrap_or_else(|| UploadState {
            remote: remote.to_owned(),
            sha1: sha1.clone(),
            size,
            pick_code: pick_code.clone(),
            bucket: bucket.clone(),
            object: object.clone(),
            upload_id: String::new(),
            etags: vec![],
        });
        state.pick_code = pick_code;
        let part_count = size.div_ceil(PART_SIZE).max(1) as usize;
        if state.etags.len() != part_count {
            state.etags = vec![None; part_count];
        }
        if size == 0 {
            check_shared_source(local, size, modified, c)?;
            let headers = oss_headers(Some(&callback));
            let response = oss_request(
                c,
                &self.http,
                &sts,
                &bucket,
                object_url,
                "PUT",
                "application/octet-stream",
                vec![],
                headers,
            )?;
            let _ = response_text(response)?;
            let _ = fs::remove_file(&checkpoint);
            return Ok(());
        }
        if state.upload_id.is_empty() {
            let mut url = object_url.clone();
            // OSS 子资源使用 `?uploads`，不能编码成 `?uploads=`。
            url.set_query(Some("uploads"));
            let response = oss_request(
                c,
                &self.http,
                &sts,
                &bucket,
                url,
                "POST",
                "application/xml",
                vec![],
                vec![],
            )?;
            let (_, xml) = response_text(response)?;
            state.upload_id = xml_value(&xml, "UploadId")
                .filter(|s| !s.is_empty())
                .ok_or(INVALID)?;
            state.etags = vec![None; part_count];
            save_upload_state(&checkpoint, &state)?;
        }
        let upload_id = state.upload_id.clone();
        let pending: Vec<_> = state
            .etags
            .iter()
            .enumerate()
            .filter_map(|(part, etag)| {
                let start = part as u64 * PART_SIZE;
                let length = size.saturating_sub(start).min(PART_SIZE);
                if etag.is_some() {
                    c.add(length);
                    None
                } else {
                    Some((part, start, length))
                }
            })
            .collect();
        let owner = thread::current().id();
        let state = Mutex::new(state);
        self.parts.run(
            pending.len(),
            self.workers.load(Ordering::Relaxed),
            c,
            |i| {
                let (part, start, length) = pending[i];
                let mut file = open_source(local, c).map_err(crate::control::file_error)?;
                file.seek(SeekFrom::Start(start))
                    .map_err(crate::control::file_error)?;
                let mut body = vec![0; length as usize];
                file.read_exact(&mut body).map_err(|e| {
                    if crate::control::locked(&e) {
                        crate::control::LOCKED.to_owned()
                    } else {
                        "本地文件读取中断，115 上传未完成".to_owned()
                    }
                })?;
                drop(file);
                if let Some(limiter) = sts.limiter.as_ref() {
                    limiter.wait(length, c)?;
                }
                check(c)?;
                let mut url = object_url.clone();
                encode_object_query(
                    &mut url,
                    &[
                        ("partNumber", (part + 1).to_string()),
                        ("uploadId", upload_id.clone()),
                    ],
                );
                let response = oss_request(
                    c,
                    &self.http,
                    &sts,
                    &bucket,
                    url,
                    "PUT",
                    "application/octet-stream",
                    body,
                    vec![],
                )?;
                let etag = response
                    .headers()
                    .get("etag")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.trim_matches('"'))
                    .filter(|s| !s.is_empty())
                    .ok_or(INVALID)?
                    .to_owned();
                let _ = response_text(response)?;
                {
                    let mut state = state.lock().map_err(|_| "115 续传状态不可用")?;
                    let slot = state.etags.get_mut(part).ok_or(INVALID)?;
                    *slot = Some(etag);
                    save_upload_state(&checkpoint, &state)?;
                }
                c.add_for(owner, length);
                Ok(())
            },
        )?;
        let (current_sha1, current_preid, current_size, current_modified) = hash_file(local, c)?;
        if current_size != size
            || current_modified != modified
            || current_sha1 != sha1
            || current_preid != preid
        {
            return Err(
                "本地文件在 115 上传期间发生变化，已保留未完成状态。请重新预览后重试".into(),
            );
        }
        let state_snapshot = state.into_inner().map_err(|_| "115 续传状态不可用")?;
        let mut xml =
            String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><CompleteMultipartUpload>");
        for (index, etag) in state_snapshot.etags.iter().enumerate() {
            let etag = etag.as_ref().ok_or("115 上传分片未完成，续传状态已保留")?;
            xml.push_str(&format!(
                "<Part><PartNumber>{}</PartNumber><ETag>\"{}\"</ETag></Part>",
                index + 1,
                etag
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");
        let mut url = object_url;
        encode_object_query(&mut url, &[("uploadId", state_snapshot.upload_id)]);
        let headers = oss_headers(Some(&callback));
        let response = oss_request(
            c,
            &self.http,
            &sts,
            &bucket,
            url,
            "POST",
            "application/xml",
            xml.into_bytes(),
            headers,
        )?;
        let _ = response_text(response)?;
        let _ = fs::remove_file(&checkpoint);
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct PendingQr {
    uid: String,
    time: Value,
    sign: String,
    verifier: String,
    interval: u64,
}

pub(crate) fn begin(auth: &super::Auth, c: &Control) -> Result<super::Qr> {
    check(c)?;
    if auth.client_id.trim().is_empty() {
        return Err("请填写已获批 115 开放平台应用的 AppID。应用需先通过平台审核".into());
    }
    let http = http()?;
    let verifier = random_verifier()?;
    let challenge = code_challenge(&verifier)?;
    let request = http.post(format!("{AUTH}/authDeviceCode")).form(&[
        ("client_id", auth.client_id.trim()),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "sha256"),
    ]);
    let v = response_json(send(request)?)?;
    verify_api(&v)?;
    let data = &v["data"];
    let payload = data["qrcode"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(INVALID)?
        .to_owned();
    let pending = PendingQr {
        uid: data["uid"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?
            .to_owned(),
        time: data["time"].clone(),
        sign: data["sign"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?
            .to_owned(),
        verifier,
        interval: data["interval"].as_u64().unwrap_or(2).clamp(1, 10),
    };
    Ok(super::Qr {
        payload,
        state: serde_json::to_value(pending).map_err(|_| INVALID)?,
    })
}

pub(crate) fn finish(auth: &mut super::Auth, qr: &super::Qr, c: &Control) -> Result<()> {
    check(c)?;
    let pending: PendingQr = serde_json::from_value(qr.state.clone())
        .map_err(|_| "115 扫码会话已失效，请重新生成二维码")?;
    if auth.client_id.trim().is_empty()
        || pending.uid.is_empty()
        || pending.sign.is_empty()
        || pending.verifier.len() < 43
    {
        return Err("115 扫码会话无效，请重新生成二维码".into());
    }
    let http = http()?;
    let started = std::time::Instant::now();
    loop {
        check(c)?;
        if started.elapsed() > Duration::from_secs(300) {
            return Err("115 二维码授权等待超时，请重新生成二维码".into());
        }
        let qr_time = pending
            .time
            .as_str()
            .map(str::to_owned)
            .or_else(|| pending.time.as_i64().map(|value| value.to_string()))
            .ok_or("115 扫码会话时间参数无效")?;
        let request = http.get(format!("{QR}/get/status/")).query(&[
            ("uid", pending.uid.as_str()),
            ("time", qr_time.as_str()),
            ("sign", pending.sign.as_str()),
        ]);
        let v = response_json(send(request)?)?;
        if v["state"].as_i64() == Some(0) || v["state"].as_str() == Some("0") {
            return Err("115 二维码已过期或失效，请重新生成二维码".into());
        }
        let status = v["data"]["status"]
            .as_i64()
            .or_else(|| v["data"]["status"].as_str()?.parse().ok())
            .unwrap_or(0);
        if status == 2 {
            break;
        }
        if status != 0 && status != 1 {
            return Err("115 返回了未知扫码状态，请重新生成二维码".into());
        }
        // Respect the provider's device-code polling interval and avoid a tight loop.
        thread::sleep(Duration::from_secs(pending.interval));
    }
    check(c)?;
    let request = http.post(format!("{AUTH}/deviceCodeToToken")).form(&[
        ("uid", pending.uid.as_str()),
        ("code_verifier", pending.verifier.as_str()),
    ]);
    let v = response_json(send(request)?)?;
    verify_api(&v)?;
    let data = &v["data"];
    let access = data["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(INVALID)?;
    let refresh = data["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(INVALID)?;
    let expires = data["expires_in"]
        .as_u64()
        .filter(|x| *x > 0)
        .ok_or(INVALID)?;
    auth.access_token = access.to_owned();
    auth.refresh_token = refresh.to_owned();
    auth.expires_at = now().saturating_add(expires);
    auth.client_secret.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_parallelism_and_shared_budget() {
        let pool = PartSlots::default();
        let ctrl = Control::default();
        ctrl.adaptive.setup(8, 3, false);
        // Simulate another active file. Only two part workers can start.
        let other = pool.acquire(8, &ctrl, false).unwrap().unwrap();
        let started = Mutex::new(0);
        let wake = Condvar::new();
        let seen = AtomicUsize::new(0);
        pool.run(6, 8, &ctrl, |part| {
            if part < 2 {
                let mut count = started.lock().unwrap();
                *count += 1;
                if *count == 2 {
                    assert!(pool.acquire(8, &ctrl, false)?.is_none());
                }
                wake.notify_all();
                let (count, _) = wake
                    .wait_timeout_while(count, Duration::from_secs(3), |n| *n < 2)
                    .unwrap();
                assert_eq!(*count, 2);
            }
            assert_eq!(seen.fetch_or(1 << part, Ordering::Relaxed) & (1 << part), 0);
            Ok(())
        })
        .unwrap();
        assert_eq!(seen.load(Ordering::Relaxed), 0b111111);
        assert_eq!(*pool.active.lock().unwrap(), 1);
        drop(other);
        assert_eq!(*pool.active.lock().unwrap(), 0);
    }

    #[test]
    fn multipart_cancel_and_failure_release_permits() {
        let pool = PartSlots::default();
        let ctrl = Control::default();
        assert_eq!(
            pool.run(5, 1, &ctrl, |i| {
                assert_eq!(i, 0);
                Err("分片失败".into())
            })
            .unwrap_err(),
            "分片失败"
        );
        assert_eq!(*pool.active.lock().unwrap(), 0);
        let busy = pool.acquire(1, &ctrl, true).unwrap().unwrap();
        thread::scope(|s| {
            let waiting = s.spawn(|| pool.run(3, 1, &ctrl, |_| panic!("取消后不得继续分片")));
            ctrl.cancel();
            assert!(waiting.join().unwrap().is_err());
        });
        drop(busy);
        assert_eq!(*pool.active.lock().unwrap(), 0);
    }

    #[test]
    fn base64_url_no_padding_and_pkce_shape() {
        assert_eq!(b64(b"f", true, false), "Zg");
        assert_eq!(b64(b"fo", true, false), "Zm8");
        assert_eq!(b64(b"foo", true, false), "Zm9v");
        let challenge = code_challenge(&"a".repeat(64)).unwrap();
        assert_eq!(challenge.len(), 43);
        assert!(!challenge.contains('='));
        assert!(challenge
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_eq!(
            b64(&sha256_bytes(b"abc").unwrap(), true, false),
            "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0"
        );
    }

    #[test]
    fn path_and_upload_url_validation() {
        assert!(valid_path("/").is_ok());
        assert!(valid_path("/备份/项目").is_ok());
        assert!(valid_path("/../secret").is_err());
        assert!(valid_path("/a//b").is_err());
        assert!(safe_upload_endpoint("https://up-file.115.com").is_ok());
        assert!(safe_upload_endpoint("http://up-file.115.com").is_err());
        assert!(safe_upload_endpoint("https://up-file.115.com.attacker.invalid").is_err());
        assert!(safe_upload_endpoint("https://user:pass@up-file.115.com").is_err());
    }

    #[test]
    fn date_header_is_rfc1123_shape() {
        let date = date_header();
        assert!(date.ends_with(" GMT"));
        assert_eq!(date.len(), 29);
        assert!(date.contains(','));
    }

    #[test]
    fn content_range_is_parsed_without_guessing() {
        assert_eq!(parse_content_range("bytes 8-15/32"), Some((8, 15, 32)));
        assert_eq!(parse_content_range("bytes 0-31/32"), Some((0, 31, 32)));
        assert_eq!(parse_content_range("bytes 8-15/*"), None);
        assert_eq!(parse_content_range("bytes 15-8/32"), Some((15, 8, 32)));
        assert_eq!(parse_content_range("bytes=8-15/32"), None);
    }

    #[test]
    fn hmac_sha1_matches_rfc2202_vector() {
        let key = [0x0b; 20];
        let value = hmac_sha1(&key, b"Hi There");
        assert_eq!(
            value,
            [
                0xb6, 0x17, 0x31, 0x86, 0x55, 0x05, 0x72, 0x64, 0xe2, 0x8b, 0xc0, 0xb6, 0xfb, 0x37,
                0x8c, 0x8e, 0xf1, 0x46, 0xbe, 0x00
            ]
        );
    }
}
