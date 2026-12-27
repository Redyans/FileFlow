//! 百度网盘开放平台。客户端由一次任务内的工作线程共享，界面线程不执行网络操作。
//! 返回的错误不能包含请求 URL、上传编号、服务端原文或本地绝对路径。
use crate::Control;
use reqwest::{
    blocking::{Client as Http, RequestBuilder, Response},
    redirect::Policy,
    Url,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    io::Read,
    sync::{
        atomic::{AtomicU8, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

mod transfer;
#[cfg(test)]
use transfer::validate_upload_size;
#[cfg(test)]
mod tests;

const FILE: &str = "https://pan.baidu.com/rest/2.0/xpan/file";
const META: &str = "https://pan.baidu.com/rest/2.0/xpan/multimedia";
const LOCATE: &str = "https://d.pcs.baidu.com/rest/2.0/pcs/file";
const TOKEN: &str = "https://openapi.baidu.com/oauth/2.0/token";
const PAGE: usize = 1000;
const INVALID: &str = "百度网盘返回信息不完整，已停止以保护文件。请刷新后重试";
type Result<T> = std::result::Result<T, String>;

// 仅交给系统凭证存储序列化，避免 Debug 打印敏感字段。
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Credentials {
    pub client_id: String,
    pub client_secret: String,
    pub app_name: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: u64,
    pub id: u64,
    /// 文件列表的云端版本标识，百度明确说明它不是本地文件的 MD5。
    pub md5: String,
}

#[derive(Clone)]
pub struct Client {
    http: Http,
    auth: Arc<Mutex<Credentials>>,
    directories: Arc<Mutex<HashSet<String>>>,
    verified_account: Arc<std::sync::OnceLock<u64>>,
    upload_limit_gib: Arc<AtomicU8>,
    upload_workers: Arc<AtomicUsize>,
    task_active: Arc<(Mutex<usize>, Condvar)>,
    upload_active: Arc<(Mutex<usize>, Condvar)>,
    #[cfg(test)]
    local_server: Option<String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn check(ctrl: &Control) -> Result<()> {
    ctrl.check().map_err(|_| "百度网盘操作已取消".into())
}

fn http() -> Result<Http> {
    let builder = Http::builder();
    #[cfg(test)]
    let builder = builder.no_proxy();
    builder
        .user_agent("pan.baidu.com")
        .redirect(Policy::none())
        .referer(false)
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(35))
        .build()
        .map_err(|_| "无法初始化百度网盘 HTTPS 客户端".into())
}

fn send(request: RequestBuilder) -> Result<Response> {
    request.send().map_err(|err| {
        if err.is_timeout() {
            "访问百度网盘超时，请检查网络后重试"
        } else if err.is_connect() {
            "连接百度网盘失败，请检查网络、系统时间和证书"
        } else {
            "百度网盘请求失败，请检查网络后重试"
        }
        .to_owned()
    })
}

// 仅重放读取和同 uploadid/partseq 的分片请求。创建、移动和授权码兑换不可盲目重放。
fn send_retry(ctrl: &Control, build: impl Fn() -> RequestBuilder) -> Result<Response> {
    let retries = ctrl.retries();
    for attempt in 0..=retries {
        check(ctrl)?;
        let response = send(build());
        if matches!(&response, Ok(r) if matches!(r.status().as_u16(), 429 | 503 | 509)) {
            ctrl.throttle();
        }
        let transient = match &response {
            Ok(r) => matches!(r.status().as_u16(), 408 | 429 | 500 | 502 | 503 | 504 | 509),
            Err(_) => true,
        };
        if !transient || attempt == retries {
            return response;
        }
        let mut ticks = match attempt {
            0 => 5,
            1 => 20,
            2 => 40,
            _ => 80,
        };
        if let Ok(r) = &response {
            if matches!(r.status().as_u16(), 429 | 509) {
                ticks = ticks.max(20);
            }
            if let Some(wait) = r.headers().get(reqwest::header::RETRY_AFTER) {
                // 不提前重试超长等待或日期格式的限制，交给用户稍后重跑。
                match wait.to_str().ok().and_then(|v| v.parse::<u64>().ok()) {
                    Some(seconds) if seconds <= 120 => ticks = ticks.max(seconds * 20),
                    _ => return response,
                }
            }
        }
        drop(response);
        for _ in 0..ticks {
            check(ctrl)?;
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    unreachable!()
}

// Only forward the status and numeric API code. Error payloads can include
// private paths, signed URLs, upload ids and credentials.
struct RemoteError {
    status: u16,
    number: Option<i64>,
}

impl RemoteError {
    fn auth(&self) -> bool {
        self.status == 401 || self.number.is_some_and(auth_error)
    }

    fn throttle(&self, ctrl: &Control) {
        // send_retry and the non-replayable send path already handle these statuses.
        if !matches!(self.status, 429 | 503 | 509)
            && matches!(self.number, Some(20012 | 31034 | 9013))
        {
            ctrl.throttle();
        }
    }

    fn message(&self, stage: &str) -> String {
        if let Some(n) = self.number {
            // Preserve the numeric prefix used to recognize a missing directory.
            return format!("{} · {stage}（HTTP {}）", api_error(n), self.status);
        }
        let reason = match self.status {
            200..=299 => INVALID,
            400 => "请求被拒绝，请检查文件名、目录和请求参数",
            401 => "授权无效，请重新授权",
            403 => "访问被拒绝，请检查应用目录和网盘权限",
            404 => "请求的资源不存在，请重新预览",
            408 => "请求超时，请稍后重试",
            413 => "请求体过大，请检查文件大小限制",
            416 => "请求的文件范围无效，请重新预览",
            429 | 509 => "访问受限，请降低并发或稍后重试",
            500..=599 => "服务暂时不可用，请稍后重试",
            _ => "请求失败，请核对应用设置并稍后重试",
        };
        format!("百度网盘 · {stage}（HTTP {}）{reason}", self.status)
    }
}

fn response_json(response: Response) -> std::result::Result<Value, RemoteError> {
    let status = response.status();
    // Never read an entire unexpected HTML or binary error response, even
    // without Content-Length. A large success page may contain 1000 files.
    let limit = if status.is_success() {
        16 * 1024 * 1024
    } else {
        64 * 1024
    };
    let mut error = RemoteError {
        status: status.as_u16(),
        number: None,
    };
    let mut bytes = vec![];
    if response.take(limit + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > limit {
        return Err(error);
    }
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return Err(error);
    };
    error.number = code(&v).filter(|n| *n != 0);
    if !status.is_success() || error.number.is_some() {
        return Err(error);
    }
    Ok(v)
}

fn integer(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.parse().ok())
}

fn code(v: &Value) -> Option<i64> {
    let parse = |value: &Value| value.as_i64().or_else(|| value.as_str()?.parse().ok());
    let errno = v.get("errno").and_then(parse);
    let pcs = v.get("error_code").and_then(parse);
    errno.filter(|n| *n != 0).or(pcs).or(errno)
}

fn auth_error(n: i64) -> bool {
    matches!(n, -6 | 110 | 20016 | 20017 | 31045)
}

fn api_error(n: i64) -> String {
    let reason = match n {
        n if auth_error(n) => "授权已失效，请重新授权并勾选网盘权限",
        -3 | -9 | 31066 | 31190 => "文件或目录不存在，请确认路径并刷新列表",
        -7 | 20011 | 31062 | 31064 => "路径无效或无权限，请检查应用名称与目录授权",
        -8 | 31061 => "目标已存在，未覆盖，请刷新并重新预览",
        -10 => "网盘剩余容量不足，请清理空间后重试",
        3 | 31023 => "接口请求参数被拒绝，请检查目录、文件名和应用设置",
        20012 | 31034 => "网盘访问过于频繁，请降低并发数并检查应用的调用配额",
        9013 => "达到百度网盘上传频率限制，请检查当日额度并稍后重试",
        111 => "网盘仍有操作正在进行，请稍后重试",
        31326 => "下载链接校验失败，请刷新文件列表后重试",
        31355 | 31360 | 31362 => "传输凭据无效或已过期，请重新运行任务",
        31364 | 31365 => "超出网盘上传限制，请检查账号会员等级与文件大小",
        _ => "操作失败，请检查应用权限、文件大小、配额及网络后重试",
    };
    format!("百度网盘（{n}）{reason}")
}

pub fn authorize_url(client_id: &str) -> Result<String> {
    if client_id.trim().is_empty() {
        return Err("请先填写百度应用 AppKey".into());
    }
    let mut url =
        Url::parse("https://openapi.baidu.com/oauth/2.0/authorize").map_err(|_| INVALID)?;
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", client_id.trim()),
        ("redirect_uri", "oob"),
        ("scope", "basic,netdisk"),
    ]);
    Ok(url.into())
}

pub fn exchange(key: &str, secret: &str, code: &str) -> Result<Credentials> {
    if key.trim().is_empty() || secret.trim().is_empty() || code.trim().is_empty() {
        return Err("请填写百度应用 AppKey、SecretKey 和浏览器返回的授权码".into());
    }
    let mut c = Credentials {
        client_id: key.trim().into(),
        client_secret: secret.trim().into(),
        ..Default::default()
    };
    request_token(&http()?, TOKEN, &mut c, Some(code.trim()))?;
    Ok(c)
}

fn request_token(
    http: &Http,
    endpoint: &str,
    c: &mut Credentials,
    auth_code: Option<&str>,
) -> Result<()> {
    if c.client_id.is_empty()
        || c.client_secret.is_empty()
        || (auth_code.is_none() && c.refresh_token.is_empty())
    {
        return Err("请重新授权百度网盘，或更新手动输入的访问令牌".into());
    }
    let req = http.get(endpoint).query(&[
        ("client_id", &c.client_id),
        ("client_secret", &c.client_secret),
    ]);
    let req = match auth_code {
        Some(code) => req.query(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", "oob"),
        ]),
        None => req.query(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", c.refresh_token.as_str()),
        ]),
    };
    let stage = if auth_code.is_some() {
        "兑换授权码"
    } else {
        "刷新授权"
    };
    let response = send(req).map_err(|e| format!("{stage} · {e}"))?;
    let v = response_json(response).map_err(|e| e.message(stage))?;
    let token = v["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("百度授权失败，请核对 AppKey 和 SecretKey，获取新的授权码后重试")?;
    c.access_token = token.into();
    // 百度的刷新凭据只能用一次，响应未发放新凭据时不得继续复用旧值。
    c.refresh_token = v["refresh_token"].as_str().unwrap_or_default().into();
    c.expires_at = now().saturating_add(integer(&v["expires_in"]).unwrap_or(30 * 86400));
    Ok(())
}

fn path_parts(path: &str) -> Result<(&str, &str)> {
    let (parent, name) = path
        .rsplit_once('/')
        .ok_or("请输入以 / 开头的百度网盘路径")?;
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
        return Err("百度网盘路径必须以 / 开头，不能包含空目录名、反斜杠、. 或 ..".into());
    }
    Ok(())
}

impl Client {
    fn parse_entry(row: &Value) -> Result<Entry> {
        let full = row["path"].as_str().ok_or(INVALID)?;
        validate_path(full)?;
        let id = integer(&row["fs_id"])
            .filter(|id| *id != 0)
            .ok_or(INVALID)?;
        let is_dir = integer(&row["isdir"]).filter(|n| *n <= 1).ok_or(INVALID)? == 1;
        let modified = integer(&row["local_mtime"])
            .filter(|n| *n != 0)
            .or_else(|| integer(&row["server_mtime"]))
            .unwrap_or_default();
        Ok(Entry {
            path: full.into(),
            id,
            is_dir,
            modified,
            size: if is_dir {
                0
            } else {
                integer(&row["size"]).ok_or(INVALID)?
            },
            md5: row["md5"].as_str().unwrap_or_default().into(),
        })
    }

    fn listed_entry(&self, path: &str, ctrl: &Control) -> Result<Entry> {
        let (parent, _) = path_parts(path)?;
        let mut found = None;
        self.list_each(parent, ctrl, &mut |rows| {
            for entry in rows.iter().filter(|entry| entry.path == path) {
                if found.replace(entry.clone()).is_some() {
                    return Err("目录复核返回重名文件".into());
                }
            }
            Ok(())
        })?;
        found.ok_or_else(|| "目录复核未找到文件，请重新预览".into())
    }

    pub fn stat(&self, path: &str, ctrl: &Control) -> Result<Entry> {
        validate_path(path)?;
        let target = json!([path]).to_string();
        let v = match self.json(ctrl, "查询文件信息", |token| {
            self.http.post(self.endpoint(FILE)).form(&[
                ("method", "filemetas"),
                ("access_token", token),
                ("target", target.as_str()),
            ])
        }) {
            Ok(v) => v,
            Err(error)
                if path != "/"
                    && [None, Some(3)].into_iter().any(|number| {
                        error
                            == (RemoteError {
                                status: 400,
                                number,
                            })
                            .message("查询文件信息")
                    }) =>
            {
                // Some Baidu accounts reject this read-only filemetas form
                // while accepting the ordinary directory listing. Recheck
                // exactly one parent directory and never retry a mutation.
                return self
                    .listed_entry(path, ctrl)
                    .map_err(|recheck| format!("{error}，目录复核失败 · {recheck}"));
            }
            Err(error) => return Err(error),
        };
        let info = v["info"]
            .as_array()
            .filter(|a| a.len() == 1)
            .ok_or(INVALID)?;
        if let Some(n) = code(&info[0]).filter(|n| *n != 0) {
            return Err(api_error(n));
        }
        let entry = Self::parse_entry(&info[0])?;
        if entry.path != path {
            return Err(INVALID.into());
        }
        Ok(entry)
    }

    pub fn account_id(&self, ctrl: &Control) -> Result<u64> {
        let v = self.json(ctrl, "查询账号", |token| {
            self.http
                .get(self.endpoint("https://pan.baidu.com/rest/2.0/xpan/nas"))
                .query(&[
                    ("method", "uinfo"),
                    ("access_token", token),
                    ("vip_version", "v2"),
                ])
        })?;
        let account = integer(&v["uk"]).filter(|id| *id != 0).ok_or(INVALID)?;
        let limit = match integer(&v["vip_type"]) {
            Some(0) => 4,
            Some(1) => 10,
            Some(2) => 20,
            _ => 0,
        };
        self.upload_limit_gib.store(limit, Ordering::Relaxed);
        let _ = self.verified_account.set(account);
        Ok(account)
    }
    // Vault checks the account once for each sibling. Never share this result
    // with an execution following a preview or a different task.
    pub(crate) fn task_account(&self, ctrl: &Control) -> Result<u64> {
        check(ctrl)?;
        self.verified_account
            .get()
            .copied()
            .map_or_else(|| self.account_id(ctrl), Ok)
    }

    pub fn new(credentials: Credentials) -> Result<Self> {
        if credentials.access_token.trim().is_empty() && credentials.refresh_token.trim().is_empty()
        {
            return Err("请先在云盘连接中完成百度网盘授权".into());
        }
        Ok(Self {
            http: http()?,
            auth: Arc::new(Mutex::new(credentials)),
            verified_account: Default::default(),
            directories: Default::default(),
            upload_limit_gib: Default::default(),
            upload_workers: Arc::new(AtomicUsize::new(4)),
            task_active: Default::default(),
            upload_active: Default::default(),
            #[cfg(test)]
            local_server: tests::endpoint(),
        })
    }

    pub fn credentials(&self) -> Credentials {
        self.auth.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 同一账号的独立任务共享令牌刷新和总请求额度，但不能沿用另一任务的目录缓存。
    pub fn sibling(&self) -> Self {
        Self {
            verified_account: Default::default(),
            directories: Default::default(),
            upload_workers: Arc::new(AtomicUsize::new(4)),
            task_active: Default::default(),
            ..self.clone()
        }
    }

    /// 同一个客户端内的分片、查询和下载共享并发配额，设为 1 时严格串行。
    pub fn set_workers(&self, n: usize) {
        self.upload_workers.store(n.clamp(1, 8), Ordering::Relaxed);
    }

    fn endpoint(&self, url: &str) -> String {
        #[cfg(test)]
        if let Some(local) = &self.local_server {
            return format!("{local}{}", Url::parse(url).unwrap().path());
        }
        url.to_owned()
    }

    // 一次只允许一个线程刷新，其他线程沿用已更新的令牌。
    fn token(&self, rejected: Option<&str>) -> Result<String> {
        let mut c = self.auth.lock().map_err(|_| INVALID)?;
        if c.access_token.is_empty()
            || rejected == Some(&c.access_token)
            || (c.expires_at > 0
                && c.expires_at <= now().saturating_add(60)
                && !c.refresh_token.is_empty())
        {
            request_token(&self.http, &self.endpoint(TOKEN), &mut c, None)?;
        }
        Ok(c.access_token.clone())
    }

    fn json(
        &self,
        ctrl: &Control,
        stage: &'static str,
        build: impl Fn(&str) -> RequestBuilder,
    ) -> Result<Value> {
        self.request(ctrl, stage, true, build)
    }

    fn request(
        &self,
        ctrl: &Control,
        stage: &'static str,
        retry: bool,
        build: impl Fn(&str) -> RequestBuilder,
    ) -> Result<Value> {
        let _permit = self.permit(ctrl)?;
        let mut token = self.token(None)?;
        for attempt in 0..2 {
            check(ctrl)?;
            let response = if retry {
                send_retry(ctrl, || build(&token)).map_err(|e| format!("{stage} · {e}"))?
            } else {
                let response = send(build(&token)).map_err(|e| format!("{stage} · {e}"))?;
                if matches!(response.status().as_u16(), 429 | 503 | 509) {
                    ctrl.throttle();
                }
                response
            };
            let v = match response_json(response) {
                Ok(v) => v,
                Err(e) => {
                    e.throttle(ctrl);
                    if e.auth() && attempt == 0 {
                        token = self
                            .token(Some(&token))
                            .map_err(|refresh| format!("{} · {refresh}", e.message(stage)))?;
                        continue;
                    }
                    return Err(e.message(stage));
                }
            };
            match code(&v) {
                Some(0) => return Ok(v),
                // PCS 分片上传成功响应只有 md5 和 request_id。
                None if stage == "上传分片"
                    && v["md5"].is_string()
                    && v.get("errno").is_none()
                    && v.get("error_code").is_none() =>
                {
                    return Ok(v)
                }
                _ => return Err(format!("{stage} · {INVALID}")),
            }
        }
        Err(INVALID.into())
    }

    fn post(&self, method: &str, body: &[(&str, &str)], ctrl: &Control) -> Result<Value> {
        let stage = match method {
            "precreate" => "预创建上传",
            "create" if body.contains(&("isdir", "1")) => "创建目录",
            _ => "合并上传分片",
        };
        self.request(ctrl, stage, false, |token| {
            self.http
                .post(self.endpoint(FILE))
                .query(&[("method", method), ("access_token", token)])
                .form(body)
        })
    }

    fn page(&self, path: &str, start: usize, limit: usize, ctrl: &Control) -> Result<Value> {
        self.json(ctrl, "读取目录", |token| {
            self.http.get(self.endpoint(FILE)).query(&[
                ("method", "list"),
                ("access_token", token),
                ("dir", path),
                ("order", "name"),
                ("start", &start.to_string()),
                ("limit", &limit.to_string()),
            ])
        })
    }

    pub fn list(&self, path: &str, ctrl: &Control) -> Result<Vec<Entry>> {
        let mut all = vec![];
        self.list_each(path, ctrl, &mut |rows| {
            all.extend_from_slice(rows);
            Ok(())
        })?;
        Ok(all)
    }

    /// Enumerate one directory without waiting for all pages.
    pub fn list_each(
        &self,
        path: &str,
        ctrl: &Control,
        consume: &mut dyn FnMut(&[Entry]) -> Result<()>,
    ) -> Result<()> {
        validate_path(path)?;
        let mut offset = 0;
        let mut ids = HashSet::new();
        loop {
            let page = self.page(path, offset, PAGE, ctrl)?;
            let rows = page["list"].as_array().ok_or(INVALID)?;
            let mut parsed = Vec::with_capacity(rows.len());
            for row in rows {
                let entry = Self::parse_entry(row)?;
                let (parent, name) = path_parts(&entry.path)?;
                if parent != path || name.is_empty() || !ids.insert(entry.id) {
                    return Err("百度网盘列表在扫描期间发生变化，请重新预览".into());
                }
                parsed.push(entry);
            }
            consume(&parsed)?;
            offset += parsed.len();
            if rows.len() < PAGE {
                break;
            }
            ctrl.preview_stage("扫描云端", &format!("已读取 {} 项，正在读取下一页", offset));
        }
        // 计划复查已经列过的目录无需再发 create 和冲突确认请求。
        if path.starts_with("/apps/") {
            self.directories
                .lock()
                .map_err(|_| INVALID)?
                .insert(path.into());
        }
        Ok(())
    }

    fn app_root(&self) -> Result<String> {
        let c = self.auth.lock().map_err(|_| INVALID)?;
        let name = c.app_name.trim();
        if name.is_empty() || name.contains('/') || validate_path(&format!("/{name}")).is_err() {
            return Err("请先填写百度网盘开放平台申请的应用名称，以确定可写目录".into());
        }
        Ok(format!("/apps/{name}"))
    }

    pub fn validate_writable(&self, path: &str) -> Result<()> {
        validate_path(path)?;
        let root = self.app_root()?;
        if path != root && !path.starts_with(&format!("{root}/")) {
            return Err(
                "百度网盘仅允许写入 /apps/应用名称/ 下的目录，请核对应用名称和目标路径".into(),
            );
        }
        Ok(())
    }

    pub(crate) fn listed_dirs(&self) -> Result<HashSet<String>> {
        Ok(self.directories.lock().map_err(|_| INVALID)?.clone())
    }

    pub(crate) fn reuse_listed_dirs(&self, dirs: &HashSet<String>) -> Result<()> {
        self.directories
            .lock()
            .map_err(|_| INVALID)?
            .extend(dirs.iter().cloned());
        Ok(())
    }

    pub fn mkdir(&self, path: &str, ctrl: &Control) -> Result<()> {
        self.validate_writable(path)?;
        if self.directories.lock().map_err(|_| INVALID)?.contains(path) {
            return check(ctrl);
        }
        let root = self.app_root()?;
        let mut current = root.clone();
        for part in path[root.len()..].split('/') {
            check(ctrl)?;
            if !part.is_empty() {
                current.push('/');
                current.push_str(part);
            }
            if self
                .directories
                .lock()
                .map_err(|_| INVALID)?
                .contains(&current)
            {
                continue;
            }
            let response = self.post(
                "create",
                &[
                    ("path", &current),
                    ("isdir", "1"),
                    ("size", "0"),
                    ("rtype", "0"),
                ],
                ctrl,
            );
            match response {
                Ok(v) if v["path"] == current && integer(&v["isdir"]) == Some(1) => (),
                Ok(_) => return Err(INVALID.into()),
                Err(e)
                    if e.starts_with(&api_error(-8))
                        || e.starts_with(&api_error(31061))
                        || current == root =>
                {
                    // 同名文件和同名目录会产生相同错误，只能将可枚举的目录视作成功。
                    if !self
                        .page(&current, 0, 1, ctrl)?
                        .get("list")
                        .is_some_and(Value::is_array)
                    {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
            self.directories
                .lock()
                .map_err(|_| INVALID)?
                .insert(current.clone());
        }
        Ok(())
    }

    pub fn move_file(&self, from: &str, to: &str, ctrl: &Control) -> Result<()> {
        self.validate_writable(from)?;
        self.validate_writable(to)?;
        if from == self.app_root()? || from == to {
            return Err("不能移动应用根目录或移动到原位置".into());
        }
        let (dest, name) = path_parts(to)?;
        self.mkdir(dest, ctrl)?;
        let files = json!([{"path":from,"dest":dest,"newname":name}]).to_string();
        let v = self.request(ctrl, "移动云端文件", false, |token| {
            self.http
                .post(self.endpoint(FILE))
                .query(&[
                    ("method", "filemanager"),
                    ("opera", "move"),
                    ("access_token", token),
                ])
                .form(&[("async", "0"), ("ondup", "fail"), ("filelist", &files)])
        })?;
        // 顶层返回 0 仅代表请求受理，要检查单个条目的实际结果。
        let info = v["info"]
            .as_array()
            .filter(|a| a.len() == 1)
            .ok_or(INVALID)?;
        match code(&info[0]).ok_or(INVALID)? {
            0 => Ok(()),
            n => Err(format!("{} · 移动云端文件", api_error(n))),
        }
    }
}
