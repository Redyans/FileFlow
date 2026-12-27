use super::*;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::{
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

const BIN_HASH: &str = "46bf0c4068a33961f49416df98b2b48cd8c8a71570f42d1ecb4c59452d94de3f";
const CANCELLED: &str = "操作已取消";
const ENGINE: &str = "通用云连接器异常，请从完整发布包恢复 tools/rclone/rclone.exe";

// A queued job resolves its claims and then previews/executes on the same
// short-lived worker. Never pin a binary on the GUI or service control thread.
thread_local! {
    static JOB_BINARY: std::cell::RefCell<Option<Bundled>> = const { std::cell::RefCell::new(None) };
}

#[derive(Clone)]
pub(super) struct Bundled {
    path: PathBuf,
    file: Arc<fs::File>,
}

#[cfg(windows)]
fn identity(file: &fs::File) -> Option<(Vec<u16>, u64, [u8; 16])> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, GetFinalPathNameByHandleW, FILE_ID_INFO,
        VOLUME_NAME_GUID,
    };
    paths::check_single_link(file).ok()?;
    let h = file.as_raw_handle();
    let mut id = FILE_ID_INFO::default();
    let mut name = vec![0u16; 1024];
    // SAFETY: the live file owns h, and both buffers are sized as requested.
    let n = unsafe {
        if GetFileInformationByHandleEx(
            h,
            FileIdInfo,
            std::ptr::from_mut(&mut id).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        ) == 0
        {
            return None;
        }
        GetFinalPathNameByHandleW(h, name.as_mut_ptr(), name.len() as u32, VOLUME_NAME_GUID)
    } as usize;
    if n == 0 || n >= name.len() || id.VolumeSerialNumber == 0 || id.FileId.Identifier == [0; 16] {
        return None;
    }
    name.truncate(n);
    Some((name, id.VolumeSerialNumber, id.FileId.Identifier))
}

impl Bundled {
    pub(super) fn pin_for_job(&self) {
        JOB_BINARY.with(|slot| *slot.borrow_mut() = Some(self.clone()));
    }

    fn matches(&self, path: &Path, file: &fs::File) -> bool {
        #[cfg(windows)]
        if path == self.path {
            return identity(&self.file).is_some_and(|id| identity(file) == Some(id));
        }
        false
    }

    // Each new handle denies concurrent writes and deletes, including via
    // hard links. Missing/ambiguous file identity always forces a full hash.
    fn open(path: PathBuf) -> Result<Self, String> {
        let file = paths::open_read(&path).map_err(|_| ENGINE)?;
        let reuse = JOB_BINARY.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|b| b.matches(&path, &file))
        });
        if !reuse {
            verify(&file)?;
        }
        Ok(Self {
            path,
            file: Arc::new(file),
        })
    }

    fn spawn(&self, cmd: &mut Command) -> Result<Child, String> {
        // Re-open just before launch in case an ancestor directory changed.
        let current = paths::open_read(&self.path).map_err(|_| ENGINE)?;
        if !self.matches(&self.path, &current) {
            verify(&current)?;
        }
        cmd.spawn().map_err(|_| ENGINE.into())
    }
}

pub(super) fn bundled() -> Result<Bundled, String> {
    #[cfg(test)]
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    #[cfg(not(test))]
    let base = std::env::current_exe()
        .map_err(|_| ENGINE)?
        .parent()
        .ok_or(ENGINE)?
        .to_path_buf();
    Bundled::open(base.join("tools").join("rclone").join("rclone.exe"))
}

fn verify(f: &fs::File) -> Result<(), String> {
    let mut hash = blake3::Hasher::new();
    hash.update_reader(f).map_err(|_| ENGINE)?;
    if hash.finalize().to_hex().as_str() != BIN_HASH {
        return Err(ENGINE.into());
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod binary_tests {
    use super::*;
    use std::io::Seek;

    #[test]
    fn bundled_job_reuses_only_pinned_binary_until_thread_exit() {
        let held = thread::spawn(|| {
            let first = bundled().unwrap();
            let recognized = identity(&first.file).is_some();
            let owner = Arc::downgrade(&first.file);
            first.pin_for_job();
            drop(first);
            assert!(owner.upgrade().is_some());
            let next = bundled().unwrap();
            let offset = (&*next.file).stream_position().unwrap();
            // A reused handle is freshly opened at zero. Filesystems without a
            // reliable identity must instead read through EOF.
            assert_eq!(
                offset,
                if recognized {
                    0
                } else {
                    next.file.metadata().unwrap().len()
                }
            );
            owner
        })
        .join()
        .unwrap();
        assert!(held.upgrade().is_none());
    }

    #[test]
    fn bundled_rejects_replacement_and_ambiguous_identity() {
        let name = format!("FileFlow 校验-{}-{}", std::process::id(), now_stamp());
        let path = std::env::temp_dir().join(name);
        let other = path.with_extension("other");
        let link = path.with_extension("link");
        fs::write(&path, b"sample").unwrap();
        fs::write(&other, b"change").unwrap();
        assert!(Bundled::open(path.clone()).is_err());
        let linked = fs::hard_link(&path, &link).is_ok();
        {
            let bundle = Bundled {
                path: path.clone(),
                file: Arc::new(paths::open_read(&path).unwrap()),
            };
            assert!(!bundle.matches(&path, &paths::open_read(&other).unwrap()));
            assert!(fs::OpenOptions::new().write(true).open(&path).is_err());
            if linked {
                assert!(identity(&bundle.file).is_none());
                assert!(fs::OpenOptions::new().write(true).open(&link).is_err());
            }
        }
        if linked {
            fs::remove_file(link).unwrap();
        }
        fs::remove_file(other).unwrap();
        fs::remove_file(path).unwrap();
    }
}

struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn reason(log: &str, code: i32) -> String {
    let s = log.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| s.contains(w));
    let msg = if has(&["decrypt", "configuration password"]) {
        "连接配置无法解密，请切回原 Windows 用户或重新添加连接"
    } else if has(&["host key", "knownhosts", "hostkey"]) {
        "SFTP 主机公钥校验失败，请联系管理员核对公钥"
    } else if has(&["certificate", "x509"]) {
        "服务器证书校验失败，请检查主机名和证书有效期"
    } else if has(&[
        "401 ",
        "403 ",
        "authorization",
        "unauthorized",
        "authenticate",
        "access denied",
        "permission denied",
        "login incorrect",
        "invalid_grant",
        "530 ",
    ]) {
        "登录或访问被拒绝，请核对凭据、授权范围和目录权限"
    } else if has(&[
        "timed out",
        "timeout",
        "refused",
        "no such host",
        "unreachable",
        "connectex",
    ]) {
        "网络连接失败，请核对服务地址、端口和网络状态"
    } else if code == 3 || has(&["directory not found", "file not found", "404 "]) {
        "找不到远端路径，请检查账号、目录和读写权限"
    } else if has(&["quota", "insufficient storage", "no space", "disk full"]) {
        "目标存储空间不足，请清理后重试"
    } else if has(&["backup-dir", "overlap"]) {
        "服务不支持此位置的版本隔离，或路径重叠。为保护旧文件已停止操作"
    } else if has(&["oauth", "token"]) {
        "未完成浏览器授权，请重新添加连接"
    } else {
        "请检查连接、路径及读写权限，重新预览后重试"
    };
    format!("云端操作失败（{code}），{msg}")
}

// Bind to an OS-assigned loopback port with a one-use random password.
// Only the connector child receives the key. Credentials never enter argv.
struct Rpc {
    key: String,
    url: Option<String>,
}
impl Rpc {
    fn attach(cmd: &mut Command) -> Result<Self, String> {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|_| "创建临时连接失败")?;
        let key = blake3::hash(&bytes).to_hex().to_string();
        cmd.args(["--rc-user=fileflow", "--rc-addr=127.0.0.1:0"])
            .env("RCLONE_RC_PASS", &key);
        Ok(Self { key, url: None })
    }
    fn discover(&mut self, line: &str) {
        if let Some(port) = line
            .strip_prefix("Serving remote control on http://127.0.0.1:")
            .and_then(|s| s.strip_suffix('/'))
            .and_then(|s| s.parse::<u16>().ok())
        {
            self.url = Some(format!("http://127.0.0.1:{port}"));
        }
    }
    fn post(&self, path: &str, data: &Value, seconds: u64) -> Result<(), String> {
        let url = self.url.as_ref().ok_or("连接器未就绪")?;
        let response = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(seconds))
            .build()
            .map_err(|_| "无法初始化连接器")?
            .post(format!("{url}/{path}"))
            .basic_auth("fileflow", Some(&self.key))
            .json(data)
            .send()
            .map_err(|_| "本机连接器无响应，请检查网络及授权页面")?;
        if response.status().is_success() {
            Ok(())
        } else {
            let code = response.status().as_u16();
            Err(reason(
                &response.text().unwrap_or_default(),
                i32::from(code),
            ))
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Batch {
    pub action: &'static str,
    pub files: u64,
    pub bytes: u64,
    pub count: u64,
    pub size: u64,
}

impl Client {
    pub(super) fn require_encrypted(&self) -> Result<(), String> {
        let mut head = [0; 128];
        let n = fs::File::open(&self.config)
            .and_then(|mut f| f.read(&mut head))
            .map_err(|_| "连接配置不可读")?;
        if !String::from_utf8_lossy(&head[..n])
            .starts_with("# Encrypted rclone configuration File\n\nRCLONE_ENCRYPT_V0:\n")
        {
            return Err(
                "连接配置格式异常，原文件已保留。请检查 data/remotes.conf 或从备份恢复".into(),
            );
        }
        Ok(())
    }

    pub(super) fn command(&self) -> Command {
        let mut cmd = Command::new(&self.exe.path);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        cmd.env_clear();
        for name in [
            "SystemRoot",
            "WINDIR",
            "SystemDrive",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
            "TEMP",
            "TMP",
            "ProgramData",
            "HOMEPATH",
            "HOMEDRIVE",
            "LANG",
        ] {
            if let Some(v) = std::env::var_os(name) {
                cmd.env(name, v);
            }
        }
        if let Some(win) = std::env::var_os("SystemRoot") {
            cmd.env("PATH", Path::new(&win).join("System32"));
        }
        cmd.env("RCLONE_CONFIG_PASS", &self.password)
            .arg("--config")
            .arg(&self.config)
            .arg("--cache-dir")
            .arg(self.config.with_file_name("rclone-cache"))
            .args([
                "--ask-password=false",
                "--use-json-log",
                "--contimeout=15s",
                "--timeout=90s",
                "--retries=3",
                "--retries-sleep=500ms",
                "--low-level-retries=4",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    pub(super) fn configure_remote(&self, ctrl: &Control, data: &Value) -> Result<(), String> {
        self.require_encrypted()?;
        ctrl.check().map_err(|_| CANCELLED)?;
        let mut cmd = self.command();
        cmd.arg("rcd").stdout(Stdio::null());
        let mut rpc = Rpc::attach(&mut cmd)?;
        let mut child = Running(self.exe.spawn(&mut cmd)?);
        let mut err = BufReader::new(child.0.stderr.take().ok_or(ENGINE)?);
        let (tx, rx) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                let result = (|| -> Result<(), String> {
                    let mut line = String::new();
                    while err.read_line(&mut line).map_err(|_| ENGINE)? > 0 {
                        if let Ok(v) = serde_json::from_str::<Value>(&line) {
                            rpc.discover(v["msg"].as_str().unwrap_or_default());
                            if rpc.url.is_some() {
                                return rpc.post("config/create", data, 300);
                            }
                        }
                        line.clear();
                    }
                    Err("启动连接器失败，请检查连接配置和本机端口权限".into())
                })();
                let _ = tx.send(result);
            });
            let mut child = child;
            loop {
                if ctrl.cancelled() {
                    return Err(CANCELLED.into());
                }
                match rx.recv_timeout(Duration::from_millis(70)) {
                    Ok(result) => return result,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err(ENGINE.into()),
                    Err(_) => {
                        if child.0.try_wait().ok().flatten().is_some() {
                            return Err(ENGINE.into());
                        }
                    }
                }
            }
        })
    }

    // Drain both pipes concurrently. The only paths sent to the transfer engine
    // are those in the reviewed UTF-8 manifest streamed via standard input.
    pub(super) fn run(
        &self,
        ctrl: &Control,
        args: &[&str],
        input: &[u8],
        batch: Option<Batch>,
        mut stdout: impl FnMut(&str) -> Result<(), String> + Send,
    ) -> Result<i32, String> {
        ctrl.check().map_err(|_| CANCELLED)?;
        if self.config.try_exists().map_err(|_| "连接配置不可读")? {
            self.require_encrypted()?;
        }
        let mut cmd = self.command();
        #[cfg(windows)]
        if ctrl.low_priority() {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::{
                BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW,
            };
            cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        }
        cmd.args(args);
        if batch.is_some() {
            cmd.args(["--stats=350ms", "--stats-log-level=NOTICE"]);
        }
        if !input.is_empty() {
            cmd.stdin(Stdio::piped());
        }
        let mut child = Running(self.exe.spawn(&mut cmd)?);
        let writer = child.0.stdin.take();
        let out = child.0.stdout.take().ok_or(ENGINE)?;
        let err = child.0.stderr.take().ok_or(ENGINE)?;
        thread::scope(|scope| {
            let write = scope.spawn(move || writer.map_or(Ok(()), |mut w| w.write_all(input)));
            let read = scope.spawn(move || {
                for line in BufReader::new(out).lines() {
                    let line = line.map_err(|_| "目录清单编码错误")?;
                    stdout(&line)?;
                }
                Ok::<_, String>(())
            });
            let (tx, rx) = mpsc::sync_channel(128);
            let log = scope.spawn(move || {
                for line in BufReader::new(err).lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
            let mut tail = String::new();
            let mut exit = None;
            let mut child = child;
            let mut disconnected = false;
            while exit.is_none() || !disconnected {
                if ctrl.cancelled() {
                    return Err(CANCELLED.into());
                }
                match rx.recv_timeout(Duration::from_millis(60)) {
                    Ok(line) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&line) {
                            if let Some(b) = batch.filter(|_| v["stats"].is_object()) {
                                let st = &v["stats"];
                                ctrl.set(
                                    b.files + st["transfers"].as_u64().unwrap_or(0).min(b.count),
                                    b.bytes + st["bytes"].as_u64().unwrap_or(0).min(b.size),
                                );
                                let rows = st["transferring"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .take(32)
                                    .filter_map(|item| {
                                        Some(crate::transfer_stats::FileProgress {
                                            name: item["name"].as_str()?.to_owned(),
                                            action: b.action.into(),
                                            status: "传输中".into(),
                                            error: None,
                                            transferred: item["bytes"].as_u64().unwrap_or_default(),
                                            size: item["size"].as_u64().unwrap_or_default(),
                                            speed: item["speedAvg"]
                                                .as_f64()
                                                .or_else(|| item["speed"].as_f64())
                                                .unwrap_or_default(),
                                        })
                                    })
                                    .collect();
                                ctrl.set_external(rows);
                            }
                        }
                        if line.contains("429 Too Many Requests")
                            || line.contains("503 Service Unavailable")
                            || line.contains("rateLimitExceeded")
                        {
                            ctrl.throttle();
                        }
                        if tail.len() > 32768 {
                            tail.clear();
                        }
                        tail.push_str(&line);
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        disconnected = true;
                        if exit.is_none() {
                            thread::sleep(Duration::from_millis(10));
                        }
                    }
                    _ => {}
                }
                if exit.is_none() {
                    exit = child.0.try_wait().map_err(|_| ENGINE)?;
                }
            }
            ctrl.set_external(vec![]);
            let _ = log.join();
            read.join().map_err(|_| ENGINE)??;
            let code = exit.and_then(|status| status.code()).unwrap_or(-1);
            // Code 3 means the directory was absent. Only the planner may treat
            // that as an empty destination. 'check' uses code 1 for differences.
            if code != 0
                && !(args[0] == "lsjson" && code == 3)
                && !(args[0] == "check" && code == 1)
            {
                return Err(reason(&tail, code));
            }
            if code == 0 {
                write
                    .join()
                    .map_err(|_| ENGINE)?
                    .map_err(|_| "向连接器提交文件清单失败")?;
            }
            Ok(code)
        })
    }
}
