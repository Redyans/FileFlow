use super::*;
use egui::{TextEdit, Ui};
use serde_json::{json, Value};

const SERVICES: &[(&str, &str)] = &[
    ("webdav", "WebDAV / Nextcloud"),
    ("sftp", "SFTP"),
    ("ftpes", "FTP 显式 TLS"),
    ("ftps", "FTP 隐式 TLS"),
    ("ftp", "FTP 明文"),
    ("s3", "Amazon S3 / 兼容对象存储"),
    ("oss", "阿里云 OSS"),
    ("cos", "腾讯云 COS"),
    ("onedrive", "OneDrive"),
    ("huaweidrive", "华为云盘"),
    ("jianguoyun", "坚果云"),
    ("box", "Box"),
    ("pcloud", "pCloud"),
    ("yandex", "Yandex Disk"),
    ("drive", "Google 云端硬盘"),
    ("dropbox", "Dropbox"),
    ("crypt", "加密目录"),
    ("compress", "压缩目录"),
];

#[test]
fn wizard_resets_fields_and_limits_vendor_hosts() {
    let mut form = Form::default();
    for (kind, _) in Form::services() {
        form.pass = "old-secret".into();
        form.address = "old-host".into();
        form.user = "old-user".into();
        form.select_service(kind);
        assert_eq!(form.kind(), kind);
        assert!(form.pass.is_empty() && form.address.is_empty() && form.user.is_empty());
    }
    for (kind, region, provider, host) in [
        (
            "oss",
            "cn-hangzhou",
            "Alibaba",
            "oss-cn-hangzhou.aliyuncs.com",
        ),
        (
            "cos",
            "ap-guangzhou",
            "TencentCOS",
            "cos.ap-guangzhou.myqcloud.com",
        ),
    ] {
        form.select_service(kind);
        form.name = "测试桶".into();
        form.user = "example".into();
        form.pass = "example".into();
        form.region = "https://custom.invalid/".into();
        assert!(form.settings().is_err());
        form.region = region.into();
        let s = form.settings().unwrap();
        assert_eq!(s["type"], "s3");
        assert_eq!(s["parameters"]["provider"], provider);
        assert_eq!(s["parameters"]["endpoint"], host);
    }
}

/// Volatile editor state. Credentials are intentionally never Debug or Serialize.
#[derive(Clone, Default)]
pub struct Form {
    pub name: String,
    service: usize,
    address: String,
    pub(super) port: String,
    user: String,
    pass: String,
    pub(super) host_keys: String,
    region: String,
    drive_id: String,
    nextcloud: bool,
    allow_plain: bool,
    pub(super) allow_fxp: bool,
    pub(super) local_store: bool,
    pub(super) existing_store: bool,
    confirm: String,
}

fn field(ui: &mut Ui, title: &str, text: &mut String, hint: &str, password: bool) {
    ui.horizontal(|ui| {
        ui.add_sized([85., 24.], egui::Label::new(title));
        ui.add(
            TextEdit::singleline(text)
                .password(password)
                .hint_text(hint)
                .desired_width(ui.available_width().min(500.)),
        )
        .on_hover_text(hint);
    });
}

fn safe_url(s: &str, allow_plain: bool) -> bool {
    reqwest::Url::parse(s).is_ok_and(|url| {
        url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && (url.scheme() == "https" || (allow_plain && url.scheme() == "http"))
    })
}

pub(super) fn valid_name(s: &str) -> bool {
    (2..=48).contains(&s.chars().count())
        && s.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
        && !s.starts_with('-')
        && !s.eq_ignore_ascii_case("baidu")
}

impl Form {
    #[cfg(test)]
    pub fn services() -> Vec<(&'static str, &'static str)> {
        SERVICES.to_vec()
    }
    pub fn select_service(&mut self, kind: &str) {
        *self = Self {
            service: SERVICES
                .iter()
                .position(|(id, _)| *id == kind)
                .unwrap_or_default(),
            ..Default::default()
        };
    }
    pub(crate) fn kind(&self) -> &'static str {
        SERVICES[self.service].0
    }
    pub fn label(key: &str) -> &'static str {
        SERVICES
            .iter()
            .find_map(|(id, label)| (*id == key).then_some(*label))
            .unwrap_or("云盘")
    }
    pub fn browser_auth(&self) -> bool {
        matches!(
            self.kind(),
            "onedrive" | "drive" | "dropbox" | "huaweidrive" | "box" | "pcloud" | "yandex"
        )
    }
    pub fn ui(&mut self, ui: &mut Ui) {
        field(
            ui,
            "连接名称",
            &mut self.name,
            "2–48 个汉字、字母、数字、下划线或连字符",
            false,
        );
        match self.kind() {
            "jianguoyun" => {
                field(ui, "登录账号", &mut self.user, "坚果云登录邮箱", false);
                field(
                    ui,
                    "应用密码",
                    &mut self.pass,
                    "第三方应用管理生成的密码",
                    true,
                );
                ui.weak("在坚果云网页版的「账户信息 → 安全选项 → 第三方应用管理」生成应用密码。");
                ui.weak(
                    "使用官方 WebDAV 地址 https://dav.jianguoyun.com/dav/，频繁请求可能触发限流。",
                );
            }
            "webdav" | "sftp" | "ftpes" | "ftps" | "ftp" => {
                let kind = self.kind();
                if kind == "webdav" {
                    field(
                        ui,
                        "服务地址",
                        &mut self.address,
                        "https://主机/远端目录/",
                        false,
                    );
                    ui.checkbox(&mut self.nextcloud, "使用 Nextcloud 协议扩展");
                } else {
                    field(
                        ui,
                        "主机",
                        &mut self.address,
                        "主机名或 IP，不含协议和路径",
                        false,
                    );
                    let default_port = self.default_port();
                    field(ui, "端口", &mut self.port, default_port, false);
                }
                field(ui, "用户名", &mut self.user, "登录名", false);
                field(ui, "密码", &mut self.pass, "账号密码或应用专用密码", true);
                if kind == "ftp" {
                    ui.checkbox(
                        &mut self.allow_fxp,
                        "允许 FXP 直传（仅限受信任的 FTP 服务器）",
                    );
                    if self.allow_fxp {
                        ui.weak(
                            "两端均需启用。当前 Windows 用户将额外加密保存直传所需的连接信息。",
                        );
                    }
                }
                if kind == "sftp" {
                    field(
                        ui,
                        "主机公钥",
                        &mut self.host_keys,
                        "ssh-ed25519 AAAA…（从管理员处获取）",
                        false,
                    );
                    ui.weak("填写 OpenSSH 格式主机公钥，或留空以使用当前用户的 .ssh/known_hosts。");
                }
            }
            "s3" => {
                field(
                    ui,
                    "服务地址",
                    &mut self.address,
                    "AWS 留空，兼容存储填写 https://主机",
                    false,
                );
                field(ui, "区域", &mut self.region, "默认 us-east-1", false);
                field(ui, "Access Key", &mut self.user, "访问密钥 ID", false);
                field(ui, "Secret Key", &mut self.pass, "访问密钥", true);
                ui.weak("任务路径使用「连接名称:桶名/目录」。受限账号可直接输入桶名。");
            }
            "oss" | "cos" => {
                let oss = self.kind() == "oss";
                field(
                    ui,
                    "地域代码",
                    &mut self.region,
                    if oss {
                        "如 cn-hangzhou"
                    } else {
                        "如 ap-guangzhou"
                    },
                    false,
                );
                field(
                    ui,
                    if oss { "AccessKey ID" } else { "SecretId" },
                    &mut self.user,
                    "访问密钥 ID",
                    false,
                );
                field(
                    ui,
                    if oss { "密钥 Secret" } else { "SecretKey" },
                    &mut self.pass,
                    "访问密钥",
                    true,
                );
                ui.weak(if oss{
                    "杭州示例  oss-cn-hangzhou.aliyuncs.com  ·  路径填写「连接名称:桶名/目录」。"
                }else{
                    "广州示例  cos.ap-guangzhou.myqcloud.com  ·  路径填写「连接名称:桶名-APPID/目录」。"
                });
            }
            "crypt" | "compress" => {
                ui.horizontal(|ui| {
                    let previous = self.local_store;
                    ui.selectable_value(&mut self.local_store, false, "已建连接");
                    ui.selectable_value(&mut self.local_store, true, "本机 / NAS");
                    if self.local_store != previous {
                        self.address.clear();
                        self.existing_store = false;
                    }
                    if self.local_store && ui.button("选择目录…").clicked() {
                        if let Some(path) = crate::platform::pick(false) {
                            self.address = path.to_string_lossy().into_owned();
                            self.existing_store = false;
                        }
                    }
                });
                field(
                    ui,
                    "底层目录",
                    &mut self.address,
                    if self.local_store {
                        r"如 D:\资料保险箱 或 \\NAS\共享\资料保险箱"
                    } else {
                        "已建连接名:专用目录"
                    },
                    false,
                );
                if self.local_store {
                    ui.checkbox(
                        &mut self.existing_store,
                        "恢复已有目录（确认该目录内只含原连接生成的文件）",
                    );
                }
                if self.kind() == "crypt" {
                    field(
                        ui,
                        "加密密码",
                        &mut self.pass,
                        "至少 12 个字符，请另行妥善备份",
                        true,
                    );
                    field(ui, "再次输入", &mut self.confirm, "确认加密密码", true);
                    ui.weak("加密文件名、目录名和内容。遗失密码无法恢复。新设备上使用同一底层目录及密码重新添加。");
                } else {
                    ui.weak(
                        "Zstandard 压缩。专用目录内的索引文件需保留，通过本连接读取时自动解压。",
                    );
                }
                ui.weak("首次请用空目录。源和目标不得与底层目录重叠。不要同时更改底层文件。");
            }
            _ => {
                if self.kind() == "onedrive" {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("账号区域");
                        ui.selectable_value(&mut self.region, String::new(), "全球版");
                        ui.selectable_value(&mut self.region, "cn".into(), "世纪互联");
                        ui.selectable_value(&mut self.region, "us".into(), "美国政府云");
                    });
                    field(
                        ui,
                        "Drive ID",
                        &mut self.drive_id,
                        "可选，留空使用微软返回的第一个盘",
                        false,
                    );
                    ui.weak("个人版和多数企业账号使用全球版。多个网盘可用不同的连接名与 Drive ID 添加。");
                }
                if self.kind() == "drive" {
                    ui.weak("请使用自己的 Google 桌面应用。先启用 Google Drive API，再创建 OAuth 桌面客户端。");
                    ui.hyperlink_to(
                        "查看 Google 桌面应用创建步骤",
                        "https://rclone.org/drive/#making-your-own-client-id",
                    );
                    self.oauth_fields(ui);
                    field(
                        ui,
                        "共享盘 ID",
                        &mut self.drive_id,
                        "可选，留空使用「我的云端硬盘」",
                        false,
                    );
                } else {
                    ui.weak("默认使用随附连接器的应用。若组织限制应用或遇到频率限制，可填写自己的应用密钥。");
                    ui.collapsing("自有 OAuth 应用（可选）", |ui| {
                        self.oauth_fields(ui)
                    });
                }
            }
        }
        if self.plain() {
            ui.checkbox(
                &mut self.allow_plain,
                egui::RichText::new("允许明文传输账号和文件，仅限可信网络")
                    .color(egui::Color32::from_rgb(255, 185, 101)),
            );
        }
    }

    fn oauth_fields(&mut self, ui: &mut Ui) {
        field(ui, "Client ID", &mut self.user, "应用客户端 ID", false);
        field(ui, "Client Secret", &mut self.pass, "应用客户端密钥", true);
        if self.kind() != "drive" {
            let callback = match self.kind() {
                "onedrive" | "pcloud" | "dropbox" => "http://localhost:53682/",
                _ => "http://127.0.0.1:53682/",
            };
            ui.weak(format!("自建应用的本机授权回调地址为 {callback}"));
        }
    }
    fn plain(&self) -> bool {
        self.kind() == "ftp"
            || (matches!(self.kind(), "webdav" | "s3")
                && self
                    .address
                    .trim()
                    .to_ascii_lowercase()
                    .starts_with("http://"))
    }

    fn default_port(&self) -> &'static str {
        match self.kind() {
            "sftp" => "22",
            "ftps" => "990",
            _ => "21",
        }
    }

    fn settings(&self) -> Result<Value, String> {
        let name = self.name.trim();
        let kind = self.kind();
        let addr = self.address.trim();
        let user = self.user.trim();
        if !valid_name(name) {
            return Err("连接名称须为 2–48 个汉字、字母、数字、下划线或连字符，不能以连字符开头，baidu 为保留名".into());
        }
        if self.plain() && !self.allow_plain {
            return Err(
                "连接未启用加密。请优先使用 HTTPS、SFTP 或 FTPS，或确认允许明文传输".into(),
            );
        }
        if [
            &self.address,
            &self.user,
            &self.pass,
            &self.host_keys,
            &self.region,
        ]
        .iter()
        .any(|v| v.chars().any(|c| matches!(c, '\0' | '\n' | '\r')))
        {
            return Err("连接参数不能包含换行符或空字符".into());
        }
        if matches!(
            kind,
            "sftp" | "ftp" | "ftpes" | "ftps" | "s3" | "oss" | "cos" | "jianguoyun"
        ) && (user.is_empty() || self.pass.is_empty())
        {
            return Err("请填写用户名和密码，S3 请填写访问密钥".into());
        }
        if self.browser_auth()
            && ((kind == "drive" && user.is_empty())
                || (user.is_empty() != self.pass.trim().is_empty()))
        {
            return Err("请填写完整的 OAuth 客户端 ID 与密钥，然后在浏览器中完成授权".into());
        }
        let drive = self.drive_id.trim();
        if !drive.is_empty()
            && (drive.len() > 256
                || !drive
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"!-_~=".contains(&c)))
        {
            return Err("请填写纯网盘 ID，不能填写网址、文件夹路径或授权链接".into());
        }
        let mut params = match kind {
            "jianguoyun" => {
                json!({"url":"https://dav.jianguoyun.com/dav/","vendor":"other","user":user,"pass":self.pass})
            }
            "webdav" => {
                if !safe_url(addr, self.allow_plain) {
                    return Err("请输入完整的 WebDAV 地址。用户名、密码请分开填写".into());
                }
                json!({"url":addr,"vendor":if self.nextcloud {"nextcloud"} else {"other"},"user":user,"pass":self.pass})
            }
            "sftp" | "ftp" | "ftps" | "ftpes" => {
                if addr.is_empty() || addr.contains(['\\', '/', '@', ' ']) {
                    return Err("请填写主机名或 IP，端口单独填写".into());
                }
                let port = if self.port.trim().is_empty() {
                    self.default_port()
                } else {
                    self.port.trim()
                };
                if !port.parse::<u16>().is_ok_and(|p| p > 0) {
                    return Err("端口范围为 1–65535".into());
                }
                let mut p = json!({"host":addr,"port":port,"user":user,"pass":self.pass});
                if kind == "sftp" {
                    // Only the SFTP subsystem is used. Do not execute shell commands on the server.
                    p["shell_type"] = json!("none");
                    p["disable_hashcheck"] = json!("true");
                    p["skip_links"] = json!("true");
                    if self.host_keys.trim().is_empty() {
                        let file = std::env::var_os("USERPROFILE")
                            .map(PathBuf::from)
                            .unwrap_or_default()
                            .join(".ssh")
                            .join("known_hosts");
                        if !file.is_absolute() || !file.is_file() {
                            return Err("缺少 known_hosts，请向管理员确认主机公钥后填写".into());
                        }
                        p["known_hosts_file"] = json!(file);
                    } else {
                        p["host_keys"] = json!(self.host_keys.trim());
                    }
                } else {
                    p["tls"] = json!((kind == "ftps").to_string());
                    p["explicit_tls"] = json!((kind == "ftpes").to_string());
                }
                p
            }
            "s3" => {
                if !addr.is_empty() && !safe_url(addr, self.allow_plain) {
                    return Err("请使用完整的 S3 服务地址，或留空使用 AWS".into());
                }
                json!({"provider":if addr.is_empty() {"AWS"} else {"Other"},"endpoint":addr,"region":if self.region.trim().is_empty() {"us-east-1"} else {self.region.trim()},"access_key_id":user,"secret_access_key":self.pass,"env_auth":"false"})
            }
            "oss" | "cos" => {
                let region = self.region.trim();
                if region.is_empty()
                    || region.len() > 40
                    || region.starts_with('-')
                    || region.ends_with('-')
                    || region.starts_with("oss-")
                    || !region
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                {
                    return Err(
                        "请填写桶的地域代码，例如 cn-hangzhou 或 ap-guangzhou，不能输入网址".into(),
                    );
                }
                let (provider, host) = if kind == "oss" {
                    ("Alibaba", format!("oss-{region}.aliyuncs.com"))
                } else {
                    ("TencentCOS", format!("cos.{region}.myqcloud.com"))
                };
                json!({"provider":provider,"endpoint":host,"access_key_id":user,"secret_access_key":self.pass,"env_auth":"false"})
            }
            "crypt" => {
                if self.pass.chars().count() < 12 || self.pass != self.confirm {
                    return Err("加密密码最少 12 个字符，两次输入必须一致".into());
                }
                json!({"remote":addr, "password":self.pass, "filename_encryption":"standard","directory_name_encryption":"true"})
            }
            "compress" => json!({"remote":addr,"mode":"zstd","level":"2"}),
            "drive" => {
                json!({"scope":"drive","skip_gdocs":"true","skip_shortcuts":"true","config_is_local":"true","config_change_team_drive":"false","team_drive":drive})
            }
            "onedrive" => {
                let region = match self.region.as_str() {
                    "" | "global" => "global",
                    "cn" => "cn",
                    "us" => "us",
                    _ => return Err("请选择有效的 OneDrive 服务区域".into()),
                };
                let mut p = json!({"region":region,"config_is_local":"true","config_type":"onedrive","config_drive_ok":"true"});
                if !drive.is_empty() {
                    p["config_type"] = json!("driveid");
                    p["config_driveid_fixed"] = json!(drive);
                }
                p
            }
            _ => json!({"config_is_local":"true"}),
        };
        if self.browser_auth() && !user.is_empty() {
            params["client_id"] = json!(user);
            params["client_secret"] = json!(self.pass.trim());
        }
        let provider = match kind {
            "jianguoyun" => "webdav",
            "ftps" | "ftpes" => "ftp",
            "oss" | "cos" => "s3",
            _ => kind,
        };
        Ok(json!({"name":name,"type":provider,"parameters":params,"opt":{"obscure":true}}))
    }
}

#[derive(Default)]
struct AuthMarkers {
    authorized: bool,
    drive_id: bool,
    drive_type: bool,
}
impl AuthMarkers {
    fn observe(&mut self, line: &str) {
        match line.trim() {
            "token = XXX" => self.authorized = true,
            "drive_id = XXX" => self.drive_id = true,
            "drive_type = personal" | "drive_type = business" | "drive_type = documentLibrary" => {
                self.drive_type = true
            }
            _ => {}
        }
    }
    fn require_complete(&self, provider: &str) -> Result<(), String> {
        if !self.authorized {
            return Err("浏览器授权没有完成，已保留原有连接。请重新授权并允许本机回调".into());
        }
        if provider == "onedrive" && !(self.drive_id && self.drive_type) {
            return Err("未能确认 OneDrive 网盘，请核对账号区域、网盘权限和 Drive ID".into());
        }
        Ok(())
    }
}
impl Client {
    pub fn profiles(&self, ctrl: &Control) -> Result<Vec<(String, &'static str)>, String> {
        Ok(self.connections(ctrl)?.profiles())
    }
    pub fn list_remotes(&self, ctrl: &Control) -> Result<Vec<String>, String> {
        Ok(self.connections(ctrl)?.names())
    }

    pub fn create(&self, form: &Form, ctrl: &Control) -> Result<(), String> {
        let mut settings = form.settings()?;
        let direct = if form.kind() == "ftp" && form.allow_fxp {
            Some(super::fxp::Registration::prepare(self, &mut settings)?)
        } else {
            None
        };
        let accounts = self.connections(ctrl)?;
        let remotes = accounts.names();
        if remotes
            .iter()
            .any(|s| s.eq_ignore_ascii_case(form.name.trim()))
        {
            return Err("连接名称已存在，请更换名称".into());
        }
        if matches!(form.kind(), "crypt" | "compress") {
            let backing = form.address.trim();
            if form.local_store {
                let path = self.check_store(backing, ctrl)?;
                if !form.existing_store
                    && fs::read_dir(&path).map_err(|_| DIR_ERR)?.next().is_some()
                {
                    return Err(
                        "请选择空目录。恢复原连接时，请确认目录内容并勾选「恢复已有目录」".into(),
                    );
                }
            } else {
                let (_, path) = parse_remote(backing, &remotes)?;
                if path.trim_matches('/').is_empty() || reserved(path) {
                    return Err("底层目录请填写已建连接及普通专用子目录".into());
                }
                accounts.validate(self, ctrl, &[backing])?;
            }
        }
        if !self.config.exists() {
            let input = format!("{}\n{}\n", self.password, self.password);
            self.run(
                ctrl,
                &["config", "encryption", "set"],
                input.as_bytes(),
                None,
                |_| Ok(()),
            )?;
            self.require_encrypted()?;
        }
        // OAuth can be cancelled or denied after rclone has already created a section.
        // Authorize in a separate encrypted file so incomplete accounts never replace
        // the known-good configuration or disarm previously scheduled tasks.
        let original = fs::read(&self.config).map_err(|_| "无法读取原连接配置")?;
        let mut staged = self.config.clone();
        staged.set_file_name(format!(
            "authorize-{:016x}.conf",
            getrandom::u64().map_err(|_| "无法创建临时授权文件")?
        ));
        let mut copy = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&staged)
            .map_err(|_| "无法创建临时授权文件")?;
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
                let _ = fs::remove_file(self.0.with_extension("conf.old"));
            }
        }
        let staged = Cleanup(staged);
        std::io::Write::write_all(&mut copy, &original).map_err(|_| "无法写入临时授权文件")?;
        drop(copy);
        let authorized = Self {
            exe: self.exe.clone(),
            config: staged.0.clone(),
            password: self.password.clone(),
        };
        authorized.configure_remote(ctrl, &settings)?;
        if let Some(registration) = &direct {
            if authorized.connections(ctrl)?.fxp(form.name.trim()) != Some(registration.id.as_str())
            {
                return Err("FTP 连接无法绑定 FXP，请检查连接器版本".into());
            }
        }
        if !authorized
            .list_remotes(ctrl)?
            .iter()
            .any(|n| n == form.name.trim())
        {
            return Err("未能保存连接，请检查配置目录权限".into());
        }
        if form.browser_auth() {
            // A new section alone does not prove OAuth completed. Only inspect
            // rclone's redacted field names and markers, never the credential.
            let mut auth = AuthMarkers::default();
            authorized.run(
                ctrl,
                &["config", "redacted", form.name.trim()],
                &[],
                None,
                |line| {
                    auth.observe(line);
                    Ok(())
                },
            )?;
            auth.require_complete(form.kind())?;
        }
        if fs::read(&self.config).map_err(|_| "无法读取连接配置")? != original {
            return Err("授权期间连接配置已改变，请等待其他任务完成后重试".into());
        }
        ctrl.check().map_err(err)?;
        fs::rename(&staged.0, &self.config)
            .map_err(|_| "写入连接配置失败，请检查权限或关闭占用配置的程序")?;
        if let Some(registration) = direct {
            registration.commit();
        }
        Ok(())
    }

    pub fn remove(&self, name: &str, ctrl: &Control) -> Result<(), String> {
        let accounts = self.connections(ctrl)?;
        if accounts.used(name) {
            return Err("此连接仍被加密或压缩目录使用，请先移除依赖它的连接".into());
        }
        if !accounts.names().iter().any(|s| s == name) {
            return Err("连接不存在".into());
        }
        self.run(ctrl, &["config", "delete", name], &[], None, |_| Ok(()))?;
        if let Some(id) = accounts.fxp(name) {
            super::fxp::remove(self, id)?;
        }
        if self.list_remotes(ctrl)?.iter().any(|s| s == name) {
            return Err("未能移除连接，请检查配置目录权限".into());
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn sample(
        kind: &str,
        name: &str,
        address: &str,
        user: &str,
        password: &str,
    ) -> Form {
        Form {
            service: SERVICES.iter().position(|(id, _)| *id == kind).unwrap(),
            name: name.into(),
            address: address.into(),
            user: user.into(),
            pass: password.into(),
            confirm: password.into(),
            allow_plain: true,
            ..Form::default()
        }
    }
}

#[test]
fn oauth_profiles_and_jianguoyun_use_the_reviewed_backends() {
    let mut form = Form::default();
    for provider in [
        "onedrive",
        "drive",
        "dropbox",
        "huaweidrive",
        "box",
        "pcloud",
        "yandex",
    ] {
        form.select_service(provider);
        assert!(form.browser_auth());
        form.name = "团队网盘".into();
        if provider == "drive" {
            assert!(form.settings().is_err());
            form.user = "fixture-app.invalid".into();
            form.pass = "fixture-only".into();
            assert_eq!(
                form.settings().unwrap()["parameters"]["client_id"],
                "fixture-app.invalid"
            );
        }
        let settings = form.settings().unwrap();
        assert_eq!(settings["type"], provider);
        assert_eq!(settings["parameters"]["config_is_local"], "true");
        assert!(settings["parameters"].get("pass").is_none());
    }
    form.select_service("jianguoyun");
    assert!(!form.browser_auth());
    form.name = "个人文件".into();
    assert!(form.settings().is_err());
    form.user = "account@example.invalid".into();
    form.pass = "fixture-only".into();
    let settings = form.settings().unwrap();
    assert_eq!(settings["type"], "webdav");
    assert_eq!(
        settings["parameters"]["url"],
        "https://dav.jianguoyun.com/dav/"
    );
    assert_eq!(settings["opt"]["obscure"], true);
}

#[test]
fn oauth_requires_completed_account_and_selects_configured_drive() {
    let mut f = Form::default();
    f.select_service("onedrive");
    f.name = "示例".into();
    assert_eq!(f.settings().unwrap()["parameters"]["region"], "global");
    assert_eq!(
        f.settings().unwrap()["parameters"]["config_type"],
        "onedrive"
    );
    f.region = "cn".into();
    f.drive_id = "b!fixture_123-456".into();
    let onedrive = f.settings().unwrap();
    assert_eq!(onedrive["parameters"]["region"], "cn");
    assert_eq!(onedrive["parameters"]["config_type"], "driveid");
    assert_eq!(
        onedrive["parameters"]["config_driveid_fixed"],
        "b!fixture_123-456"
    );
    f.drive_id = "https://example.invalid".into();
    assert!(f.settings().is_err());
    f.select_service("drive");
    assert!(f.drive_id.is_empty());
    f.name = "Google云端硬盘".into();
    f.user = "fixture-app.invalid".into();
    f.pass = "fixture-only".into();
    f.drive_id = "fixture_123".into();
    let google = f.settings().unwrap();
    assert_eq!(google["parameters"]["team_drive"], "fixture_123");
    let mut auth = AuthMarkers::default();
    auth.observe("type = onedrive");
    assert!(auth.require_complete("onedrive").is_err());
    auth.observe("token = XXX");
    assert!(auth.require_complete("huaweidrive").is_ok());
    assert!(auth.require_complete("onedrive").is_err());
    auth.observe("drive_id = XXX");
    auth.observe("drive_type = personal");
    assert!(auth.require_complete("onedrive").is_ok());
}
