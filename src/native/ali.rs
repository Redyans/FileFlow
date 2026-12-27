//! 阿里云盘开放平台连接器。
//!
//! 这里仅使用阿里云盘公开的 OpenAPI。授权必须由用户在阿里云盘开发者
//! 门户申请应用后完成，程序不会保存密码、Cookie 或调用第三方授权服务。
//! API 返回的临时上传和下载地址只在当前请求中使用，不写入连接配置。

use crate::{core::paths::open_source_meta, Control};
use reqwest::{
    blocking::{Client as Http, RequestBuilder, Response},
    header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_RANGE, RANGE},
    redirect::Policy,
    Url,
};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const API: &str = "https://openapi.alipan.com";
const OAUTH: &str = "https://openapi.alipan.com/oauth";
const PAGE: usize = 200;
const PART_SIZE: u64 = 20 * 1024 * 1024;
const MAX_SIZE: u64 = 5 * 1024 * 1024 * 1024 * 1024;
const INVALID: &str = "阿里云盘返回信息不完整，已停止以保护文件";

type Result<T> = crate::store::Res<T>;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn check(c: &Control) -> Result<()> {
    c.check().map_err(|_| "阿里云盘操作已取消".into())
}

fn http() -> Result<Http> {
    Http::builder()
        .user_agent("FileFlow/0.4 (AliyunDrive OpenAPI)")
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(90))
        .build()
        .map_err(|_| "无法初始化阿里云盘 HTTPS 客户端".into())
}

fn send(request: RequestBuilder) -> Result<Response> {
    request.send().map_err(|e| {
        if e.is_timeout() {
            "阿里云盘请求超时，请检查网络后重试"
        } else if e.is_connect() {
            "连接阿里云盘失败，请检查网络、系统时间和证书"
        } else {
            "阿里云盘请求失败，请检查网络后重试"
        }
        .to_owned()
    })
}

fn response_json(r: Response) -> Result<Value> {
    let status = r.status();
    const LIMIT: u64 = 16 * 1024 * 1024;
    let mut b = Vec::new();
    r.take(LIMIT + 1)
        .read_to_end(&mut b)
        .map_err(|_| "阿里云盘响应中断，请重试")?;
    if b.len() as u64 > LIMIT {
        return Err(INVALID.into());
    }
    match serde_json::from_slice::<Value>(&b) {
        Ok(v) => {
            if !status.is_success() && !v.get("code").is_some() {
                Err(format!(
                    "阿里云盘请求失败（HTTP {}），请检查授权与网络后重试",
                    status.as_u16()
                ))
            } else {
                Ok(v)
            }
        }
        Err(_) if !status.is_success() => Err(format!(
            "阿里云盘请求失败（HTTP {}），请检查授权与网络后重试",
            status.as_u16()
        )),
        Err(_) => Err(INVALID.into()),
    }
}

fn api_error(v: &Value) -> String {
    let code = v["code"].as_str().unwrap_or("");
    let reason = match code {
        "AccessTokenInvalid" | "AccessTokenExpired" | "InvalidParameter.AccessToken" => {
            "授权已失效，请重新授权"
        }
        "Forbidden" | "AccessDenied" => "应用未获准访问此资源，请检查应用权限",
        "NotFound" | "FileNotFound" => "文件或目录不存在，请刷新后重试",
        "QuotaExhausted" => "云盘空间或接口额度不足",
        "PreHashMatched" => "",
        _ => "操作失败，请检查应用权限、文件名、配额及网络后重试",
    };
    if reason.is_empty() {
        format!("阿里云盘（{code}）")
    } else if code.is_empty() {
        format!("阿里云盘{reason}")
    } else {
        format!("阿里云盘（{code}）{reason}")
    }
}

fn token(auth: &super::Auth) -> Result<String> {
    let value = auth.access_token.trim();
    if value.is_empty() {
        return Err("请先在连接管理中完成阿里云盘授权".into());
    }
    Ok(value.to_owned())
}

fn bearer(auth: &super::Auth) -> Result<String> {
    Ok(format!("Bearer {}", token(auth)?))
}

fn token_expired(code: &str) -> bool {
    matches!(
        code,
        "AccessTokenInvalid" | "AccessTokenExpired" | "InvalidParameter.AccessToken"
    )
}

fn path_parts(path: &str) -> Result<(&str, &str)> {
    let (parent, name) = path.rsplit_once('/').ok_or("阿里云盘路径必须以 / 开头")?;
    if name.is_empty() {
        return Err("阿里云盘路径不能包含空文件名".into());
    }
    Ok((if parent.is_empty() { "/" } else { parent }, name))
}

fn validate_path(path: &str) -> Result<()> {
    if path == "/" {
        return Ok(());
    }
    if !path.starts_with('/')
        || path[1..].split('/').any(|p| {
            p.is_empty()
                || p == "."
                || p == ".."
                || p.contains('\\')
                || p.chars().any(char::is_control)
        })
    {
        return Err("阿里云盘路径必须以 / 开头，不能包含空目录名、反斜杠、. 或 ..".into());
    }
    Ok(())
}

fn safe_signed_url(raw: &str) -> Result<Url> {
    let u = Url::parse(raw).map_err(|_| "云盘返回了无效的传输地址，请刷新后重试")?;
    if u.scheme() != "https" || u.username() != "" || u.password().is_some() {
        return Err("云盘返回了不安全的传输地址，已拒绝".into());
    }
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    // OpenAPI 的签名地址会落在 aliyundrive.net 或阿里云 OSS 域名。禁止
    // 任意重定向和其他域名，避免把连接令牌或文件内容发送到未知站点。
    if !(host == "aliyundrive.net"
        || host.ends_with(".aliyundrive.net")
        || host == "aliyuncs.com"
        || host.ends_with(".aliyuncs.com"))
    {
        return Err("云盘返回了不受信任的传输地址，已拒绝".into());
    }
    Ok(u)
}

// Native drives compare at whole-second precision. An invalid date is unknown.
fn timestamp(s: &str) -> u64 {
    crate::mtime::rfc3339(s).map_or(0, |(time, _)| time.as_secs())
}

#[derive(Clone)]
pub(super) struct Client {
    http: Http,
    auth: Arc<Mutex<super::Auth>>,
    drive_id: Arc<Mutex<Option<String>>>,
    ids: Arc<Mutex<HashMap<u64, String>>>,
    paths: Arc<Mutex<HashMap<String, String>>>,
}

impl Client {
    pub(super) fn new(auth: Arc<Mutex<super::Auth>>) -> Result<Self> {
        if auth
            .lock()
            .map_err(|_| "连接数据不可用")?
            .access_token
            .trim()
            .is_empty()
            && auth
                .lock()
                .map_err(|_| "连接数据不可用")?
                .refresh_token
                .trim()
                .is_empty()
        {
            return Err("请先在连接管理中完成阿里云盘授权".into());
        }
        Ok(Self {
            http: http()?,
            auth,
            drive_id: Default::default(),
            ids: Default::default(),
            paths: Default::default(),
        })
    }

    fn auth_header(&self) -> Result<String> {
        let auth = self.auth.lock().map_err(|_| "连接数据不可用")?.clone();
        bearer(&auth)
    }

    fn refresh(&self, c: &Control, rejected: Option<&str>) -> Result<()> {
        check(c)?;
        let old = self.auth.lock().map_err(|_| "连接数据不可用")?.clone();
        if rejected.is_some_and(|token| old.access_token != token) {
            return Ok(());
        }
        if old.client_id.trim().is_empty() || old.refresh_token.trim().is_empty() {
            return Err("阿里云盘授权已失效，请重新授权".into());
        }
        let mut body = json!({
            "client_id": old.client_id.trim(),
            "grant_type": "refresh_token",
            "refresh_token": old.refresh_token.trim(),
        });
        if !old.client_secret.trim().is_empty() {
            body["client_secret"] = old.client_secret.trim().into();
        }
        let r = send(self.http.post(format!("{OAUTH}/access_token")).json(&body))?;
        let v = response_json(r)?;
        if v.get("code").is_some() {
            return Err(api_error(&v));
        }
        let access = v["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("阿里云盘刷新授权失败，请重新授权")?;
        let refresh = v["refresh_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(old.refresh_token.trim());
        let mut auth = self.auth.lock().map_err(|_| "连接数据不可用")?;
        auth.access_token = access.into();
        auth.refresh_token = refresh.into();
        auth.expires_at = now().saturating_add(v["expires_in"].as_u64().unwrap_or(7200));
        Ok(())
    }

    fn request(&self, path: &str, body: Value, ctrl: &Control) -> Result<Value> {
        for attempt in 0..2 {
            check(ctrl)?;
            let url = format!("{API}{path}");
            let auth = self.auth_header()?;
            let rejected = auth.strip_prefix("Bearer ").unwrap_or("").to_owned();
            let r = send(self.http.post(url).header(AUTHORIZATION, auth).json(&body))?;
            let v = response_json(r)?;
            if let Some(code) = v["code"].as_str() {
                if attempt == 0 && token_expired(code) {
                    self.refresh(ctrl, Some(&rejected))?;
                    continue;
                }
                return Err(api_error(&v));
            }
            return Ok(v);
        }
        Err("阿里云盘授权已失效，请重新授权".into())
    }

    fn drive(&self, ctrl: &Control) -> Result<String> {
        if let Some(id) = self.drive_id.lock().map_err(|_| "连接数据不可用")?.clone() {
            return Ok(id);
        }
        let v = self.request("/adrive/v1.0/user/getDriveInfo", json!({}), ctrl)?;
        let id = v["default_drive_id"]
            .as_str()
            .or_else(|| v["resource_drive_id"].as_str())
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?
            .to_owned();
        *self.drive_id.lock().map_err(|_| "连接数据不可用")? = Some(id.clone());
        self.paths
            .lock()
            .map_err(|_| "连接数据不可用")?
            .insert("/".into(), "root".into());
        Ok(id)
    }

    fn list_id(
        &self,
        parent: &str,
        ctrl: &Control,
    ) -> Result<Vec<(String, String, bool, u64, u64, String)>> {
        let drive = self.drive(ctrl)?;
        let mut marker = String::new();
        let mut out = Vec::new();
        loop {
            let mut body = json!({"drive_id":drive,"parent_file_id":parent,"limit":PAGE});
            if !marker.is_empty() {
                body["marker"] = marker.clone().into();
            }
            let v = self.request("/adrive/v1.0/openFile/list", body, ctrl)?;
            let rows = v["items"].as_array().ok_or(INVALID)?;
            for row in rows {
                let id = row["file_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or(INVALID)?;
                let name = row["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or(INVALID)?;
                if name == "."
                    || name == ".."
                    || name.contains(['/', '\\'])
                    || name.chars().any(char::is_control)
                {
                    return Err("阿里云盘返回了不安全的文件名，已停止扫描".into());
                }
                let kind = row["type"].as_str() == Some("folder");
                let size = row["size"].as_u64().unwrap_or(0);
                let modified = row["updated_at"].as_str().map(timestamp).unwrap_or(0);
                let hash = row["content_hash"].as_str().unwrap_or("").to_owned();
                out.push((id.to_owned(), name.to_owned(), kind, size, modified, hash));
            }
            marker = v["next_marker"].as_str().unwrap_or("").to_owned();
            if marker.is_empty() || rows.len() < PAGE {
                break;
            }
        }
        Ok(out)
    }

    fn resolve(&self, path: &str, ctrl: &Control) -> Result<String> {
        validate_path(path)?;
        if path == "/" {
            return Ok("root".into());
        }
        if let Some(id) = self
            .paths
            .lock()
            .map_err(|_| "连接数据不可用")?
            .get(path)
            .cloned()
        {
            return Ok(id);
        }
        let mut parent = "root".to_owned();
        let mut current = String::new();
        for part in path[1..].split('/') {
            current.push('/');
            current.push_str(part);
            if let Some(id) = self
                .paths
                .lock()
                .map_err(|_| "连接数据不可用")?
                .get(&current)
                .cloned()
            {
                parent = id;
                continue;
            }
            let row = self
                .list_id(&parent, ctrl)?
                .into_iter()
                .find(|(_, n, dir, ..)| n == part && *dir)
                .ok_or(super::MISSING)?;
            parent = row.0.clone();
            self.paths
                .lock()
                .map_err(|_| "连接数据不可用")?
                .insert(current.clone(), parent.clone());
        }
        Ok(parent)
    }

    fn row_entry(
        parent_path: &str,
        row: &(String, String, bool, u64, u64, String),
    ) -> super::Entry {
        let path = if parent_path == "/" {
            format!("/{}", row.1)
        } else {
            format!("{}/{}", parent_path.trim_end_matches('/'), row.1)
        };
        let id = super::id(&row.0);
        super::Entry {
            path,
            is_dir: row.2,
            size: row.3,
            modified: row.4,
            id,
            md5: row.5.to_ascii_uppercase(),
        }
    }

    fn file_id_for_path(&self, path: &str, c: &Control) -> Result<String> {
        let (parent_path, name) = path_parts(path)?;
        let parent = self.resolve(parent_path, c)?;
        let rows = self.list_id(&parent, c)?;
        let mut ids = self.ids.lock().map_err(|_| "连接数据不可用")?;
        let mut found = None;
        for row in rows {
            let id = super::id(&row.0);
            ids.insert(id, row.0.clone());
            if row.1 == name {
                found = Some(row.0);
            }
        }
        found.ok_or(super::MISSING.into())
    }

    pub(super) fn account_id(&self, ctrl: &Control) -> Result<u64> {
        let v = self.request("/adrive/v1.0/user/getDriveInfo", json!({}), ctrl)?;
        let user = v["user_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?;
        Ok(user.parse().unwrap_or_else(|_| super::id(user)))
    }

    pub(super) fn list(&self, path: &str, ctrl: &Control) -> Result<Vec<super::Entry>> {
        let parent = self.resolve(path, ctrl)?;
        let rows = self.list_id(&parent, ctrl)?;
        let mut result = Vec::with_capacity(rows.len());
        let mut ids = self.ids.lock().map_err(|_| "连接数据不可用")?;
        for row in rows {
            let e = Self::row_entry(path, &row);
            ids.insert(e.id, row.0.clone());
            if e.is_dir {
                self.paths
                    .lock()
                    .map_err(|_| "连接数据不可用")?
                    .insert(e.path.clone(), row.0.clone());
            }
            result.push(e);
        }
        Ok(result)
    }

    pub(super) fn stat(&self, path: &str, ctrl: &Control) -> Result<super::Entry> {
        validate_path(path)?;
        if path == "/" {
            return Ok(super::Entry {
                path: "/".into(),
                is_dir: true,
                size: 0,
                modified: 0,
                id: super::id("root"),
                md5: String::new(),
            });
        }
        let (parent_path, name) = path_parts(path)?;
        let parent = self.resolve(parent_path, ctrl)?;
        let row = self
            .list_id(&parent, ctrl)?
            .into_iter()
            .find(|(_, n, ..)| n == name)
            .ok_or(super::MISSING)?;
        let e = Self::row_entry(parent_path, &row);
        self.ids
            .lock()
            .map_err(|_| "连接数据不可用")?
            .insert(e.id, row.0.clone());
        if e.is_dir {
            self.paths
                .lock()
                .map_err(|_| "连接数据不可用")?
                .insert(path.into(), row.0);
        }
        Ok(e)
    }

    pub(super) fn move_file(&self, from: &str, to: &str, ctrl: &Control) -> Result<()> {
        validate_path(to)?;
        let (parent_path, name) = path_parts(to)?;
        let src = self.stat(from, ctrl)?;
        let parent = self.resolve(parent_path, ctrl)?;
        if self
            .list_id(&parent, ctrl)?
            .iter()
            .any(|(_, n, ..)| n == name)
        {
            return Err("目标已存在，未覆盖".into());
        }
        self.request("/adrive/v1.0/openFile/move", json!({"drive_id":self.drive(ctrl)?,"file_id":self.ids.lock().map_err(|_| "连接数据不可用")?.get(&src.id).cloned().ok_or(INVALID)?,"to_parent_file_id":parent,"check_name_mode":"refuse","new_name":name}), ctrl)?;
        Ok(())
    }

    pub(super) fn ensure_dir(&self, path: &str, ctrl: &Control) -> Result<()> {
        validate_path(path)?;
        if path == "/" {
            return Ok(());
        }
        let mut parent = "root".to_owned();
        let mut current = String::new();
        for part in path[1..].split('/') {
            check(ctrl)?;
            current.push('/');
            current.push_str(part);
            if let Some(id) = self
                .paths
                .lock()
                .map_err(|_| "连接数据不可用")?
                .get(&current)
                .cloned()
            {
                parent = id;
                continue;
            }
            if let Some((id, _, folder, ..)) = self
                .list_id(&parent, ctrl)?
                .into_iter()
                .find(|(_, name, ..)| name == part)
            {
                if !folder {
                    return Err(format!("阿里云盘路径中的「{part}」是文件，不是目录"));
                }
                parent = id;
            } else {
                let v = self.request(
                    "/adrive/v1.0/openFile/create",
                    json!({
                        "drive_id": self.drive(ctrl)?,
                        "parent_file_id": parent,
                        "name": part,
                        "type": "folder",
                        "check_name_mode": "refuse"
                    }),
                    ctrl,
                )?;
                parent = v["file_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or(INVALID)?
                    .to_owned();
            }
            self.paths
                .lock()
                .map_err(|_| "连接数据不可用")?
                .insert(current.clone(), parent.clone());
        }
        Ok(())
    }

    pub(super) fn validate_size(&self, size: u64) -> Result<()> {
        if size > MAX_SIZE {
            return Err("阿里云盘单文件超过 5 TiB 限制".into());
        }
        if size.div_ceil(PART_SIZE) > 10_000 {
            return Err("阿里云盘分片数量超过接口限制".into());
        }
        Ok(())
    }

    pub(super) fn validate_writable(&self, path: &str) -> Result<()> {
        validate_path(path)
    }

    pub(super) fn upload(
        &self,
        local: &Path,
        remote: &str,
        state_dir: &Path,
        ctrl: &Control,
    ) -> Result<()> {
        let (mut file, meta) = open_source_meta(local, ctrl).map_err(crate::control::file_error)?;
        let size = meta.len();
        let modified = meta.modified().map_err(crate::control::file_error)?;
        self.validate_size(size)?;
        validate_path(remote)?;
        let (parent_path, name) = path_parts(remote)?;
        let parent = self.resolve(parent_path, ctrl)?;
        if self
            .list_id(&parent, ctrl)?
            .iter()
            .any(|(_, n, ..)| n == name)
        {
            return Err("目标已存在，未覆盖".into());
        }
        let drive = self.drive(ctrl)?;
        let count = size.div_ceil(PART_SIZE).max(1);
        let parts: Vec<Value> = (1..=count).map(|n| json!({"part_number":n})).collect();
        let unchanged = |file: &fs::File| -> Result<()> {
            let after = file.metadata().map_err(crate::control::file_error)?;
            if after.len() != size
                || after.modified().map_err(crate::control::file_error)? != modified
            {
                return Err("本地文件在上传期间发生变化，请重新运行任务".into());
            }
            Ok(())
        };
        if !ctrl.deny_write() {
            unchanged(&file)?;
        }
        let created = self.request("/adrive/v1.0/openFile/create", json!({"drive_id":drive,"parent_file_id":parent,"name":name,"type":"file","check_name_mode":"refuse","size":size,"part_info_list":parts}), ctrl)?;
        if created["rapid_upload"].as_bool() == Some(true) {
            return Ok(());
        }
        let file_id = created["file_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?
            .to_owned();
        let upload_id = created["upload_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(INVALID)?
            .to_owned();
        let infos = created["part_info_list"].as_array().ok_or(INVALID)?;
        let mut buf = vec![0u8; size.min(PART_SIZE) as usize];
        let mut hash = Sha1::new();
        for (index, info) in infos.iter().enumerate() {
            check(ctrl)?;
            let expected = (size.saturating_sub(index as u64 * PART_SIZE)).min(PART_SIZE) as usize;
            let mut got = 0usize;
            while got < expected {
                let n = file
                    .read(&mut buf[got..expected])
                    .map_err(crate::control::file_error)?;
                if n == 0 {
                    return Err("本地文件在上传期间发生变化".into());
                }
                got += n;
            }
            hash.update(&buf[..got]);
            let url = safe_signed_url(info["upload_url"].as_str().ok_or(INVALID)?)?;
            let mut uploaded = false;
            for attempt in 0..=ctrl.retries() {
                check(ctrl)?;
                let response = send(
                    self.http
                        .put(url.clone())
                        .header(CONTENT_LENGTH, got)
                        .timeout(ctrl.upload_timeout(90, got as u64, 32))
                        .body(ctrl.upload_body(buf[..got].to_vec())),
                );
                match response {
                    Ok(r) if r.status().is_success() || r.status().as_u16() == 409 => {
                        uploaded = true;
                        break;
                    }
                    Ok(r)
                        if matches!(r.status().as_u16(), 408 | 429 | 500 | 502 | 503 | 504)
                            && attempt < ctrl.retries() =>
                    {
                        ctrl.throttle();
                        std::thread::sleep(Duration::from_millis(100 * (attempt as u64 + 1)));
                    }
                    Err(_) if attempt < ctrl.retries() => {
                        std::thread::sleep(Duration::from_millis(100 * (attempt as u64 + 1)));
                    }
                    _ => break,
                }
            }
            if !uploaded {
                return Err("阿里云盘分片上传失败，请重试".into());
            }
            ctrl.add(got as u64);
        }
        unchanged(&file)?;
        let completed = self.request(
            "/adrive/v1.0/openFile/complete",
            json!({"drive_id":drive,"file_id":file_id,"upload_id":upload_id}),
            ctrl,
        )?;
        if let Some(remote_hash) = completed["content_hash"].as_str().filter(|s| !s.is_empty()) {
            let local_hash = format!("{:x}", hash.finalize());
            if !remote_hash.eq_ignore_ascii_case(&local_hash) {
                return Err("阿里云盘上传校验失败，请重试".into());
            }
        }
        let _ = state_dir;
        Ok(())
    }

    pub(super) fn stream(&self, entry: &super::Entry, c: &Control) -> Result<Response> {
        let url = self.download_url(entry, c)?;
        let r = send(self.http.get(url))?;
        if !r.status().is_success() {
            return Err("阿里云盘下载失败，请刷新后重试".into());
        }
        Ok(r)
    }

    fn download_url(&self, entry: &super::Entry, c: &Control) -> Result<Url> {
        let id = self
            .ids
            .lock()
            .map_err(|_| "连接数据不可用")?
            .get(&entry.id)
            .cloned();
        let id = match id {
            Some(id) => id,
            None => self.file_id_for_path(&entry.path, c)?,
        };
        let v = self.request(
            "/adrive/v1.0/openFile/getDownloadUrl",
            json!({"drive_id":self.drive(c)?,"file_id":id,"expire_sec":14400}),
            c,
        )?;
        safe_signed_url(v["url"].as_str().ok_or(INVALID)?)
    }
}

impl super::Drive for Client {
    fn account_id(&self, c: &Control) -> Result<u64> {
        Self::account_id(self, c)
    }
    fn list(&self, path: &str, c: &Control) -> Result<Vec<super::Entry>> {
        Self::list(self, path, c)
    }
    fn stat(&self, path: &str, c: &Control) -> Result<super::Entry> {
        Self::stat(self, path, c)
    }
    fn move_file(&self, from: &str, to: &str, c: &Control) -> Result<()> {
        Self::move_file(self, from, to, c)
    }
    fn ensure_dir(&self, path: &str, c: &Control) -> Result<()> {
        Self::ensure_dir(self, path, c)
    }
    fn upload(&self, local: &Path, remote: &str, state_dir: &Path, c: &Control) -> Result<()> {
        Self::upload(self, local, remote, state_dir, c)
    }
    fn validate_size(&self, size: u64) -> Result<()> {
        Self::validate_size(self, size)
    }
    fn validate_writable(&self, path: &str) -> Result<()> {
        Self::validate_writable(self, path)
    }
    fn stream(&self, entry: &super::Entry, c: &Control) -> Result<Response> {
        Self::stream(self, entry, c)
    }

    fn download(&self, entry: &super::Entry, local: &Path, c: &Control) -> Result<()> {
        if entry.is_dir || entry.size > i64::MAX as u64 {
            return Err("请选择有效的云端文件".into());
        }
        let target = crate::core::paths::root(local).map_err(crate::store::err)?;
        if crate::core::paths::metadata(&target)
            .map_err(crate::store::err)?
            .is_some()
        {
            return Err("本地已存在同名文件，未覆盖，请重新预览".into());
        }
        let parent = target.parent().ok_or("无法确定目标目录")?;
        crate::core::paths::prepare_root(parent).map_err(crate::store::err)?;
        let parts = parent.join(".FileFlowParts");
        fs::create_dir_all(&parts).map_err(crate::store::err)?;
        let temporary = parts.join(format!("{}.part", super::id(&entry.path)));
        let mut offset = fs::metadata(&temporary).map(|m| m.len()).unwrap_or(0);
        if offset > entry.size {
            let _ = fs::remove_file(&temporary);
            offset = 0;
        }
        check(c)?;
        let url = self.download_url(entry, c)?;
        let mut request = self.http.get(url);
        if offset > 0 {
            request = request.header(RANGE, format!("bytes={offset}-"));
        }
        let response = send(request)?;
        let append = offset > 0
            && response.status().as_u16() == 206
            && response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with(&format!("bytes {offset}-")));
        if !response.status().is_success() {
            return Err("阿里云盘下载失败，请刷新后重试".into());
        }
        if !append {
            offset = 0;
        }
        let mut output = if append {
            fs::OpenOptions::new().append(true).open(&temporary)
        } else {
            fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&temporary)
        }
        .map_err(crate::store::err)?;
        let mut response = response;
        let mut bytes = offset;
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
            c.add(n as u64);
        }
        output.sync_all().map_err(crate::store::err)?;
        if bytes != entry.size {
            return Err("下载未完成，文件大小与清单不符，临时数据已保留".into());
        }
        if entry.md5.len() == 40 {
            let mut f =
                crate::core::paths::open_read(&temporary).map_err(crate::control::file_error)?;
            let mut hash = Sha1::new();
            loop {
                c.check().map_err(crate::store::err)?;
                let n = f.read(&mut buffer).map_err(crate::store::err)?;
                if n == 0 {
                    break;
                }
                hash.update(&buffer[..n]);
            }
            if !entry
                .md5
                .eq_ignore_ascii_case(&format!("{:x}", hash.finalize()))
            {
                let _ = fs::remove_file(&temporary);
                return Err("下载校验失败，云端文件可能已变化".into());
            }
        }
        c.check().map_err(crate::store::err)?;
        crate::core::paths::publish(&temporary, &target).map_err(crate::store::err)?;
        if entry.modified > 0 {
            if let Some(stamp) = UNIX_EPOCH.checked_add(Duration::from_secs(entry.modified)) {
                if let Ok(file) = fs::OpenOptions::new().write(true).open(&target) {
                    let _ = file.set_modified(stamp);
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn authorize_url(auth: &super::Auth, state: &str) -> Result<String> {
    let id = auth.client_id.trim();
    let redirect = auth.redirect_uri.trim();
    if id.is_empty() || redirect.is_empty() {
        return Err("请填写阿里云盘应用 Client ID 和回调地址".into());
    }
    let u = Url::parse(&format!("{OAUTH}/authorize")).map_err(|_| INVALID)?;
    if u.scheme() != "https" {
        return Err("授权地址必须使用 HTTPS".into());
    }
    let mut u = u;
    u.query_pairs_mut().extend_pairs([
        ("client_id", id),
        ("response_type", "code"),
        ("redirect_uri", redirect),
        ("state", state),
    ]);
    Ok(u.into())
}

pub(crate) fn exchange(auth: &mut super::Auth, code: &str, c: &Control) -> Result<()> {
    if auth.client_id.trim().is_empty()
        || auth.redirect_uri.trim().is_empty()
        || code.trim().is_empty()
    {
        return Err("请填写阿里云盘应用信息和授权码".into());
    }
    check(c)?;
    let h = http()?;
    let mut body = json!({
        "client_id": auth.client_id.trim(),
        "grant_type": "authorization_code",
        "code": code.trim(),
        "redirect_uri": auth.redirect_uri.trim(),
    });
    if !auth.client_secret.trim().is_empty() {
        body["client_secret"] = auth.client_secret.trim().into();
    }
    let r = send(h.post(format!("{OAUTH}/access_token")).json(&body))?;
    let v = response_json(r)?;
    if v.get("code").is_some() {
        return Err(api_error(&v));
    }
    auth.access_token = v["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("阿里云盘授权失败，请检查应用信息和授权码")?
        .into();
    auth.refresh_token = v["refresh_token"].as_str().unwrap_or_default().into();
    auth.expires_at = now().saturating_add(v["expires_in"].as_u64().unwrap_or(7200));
    Ok(())
}
