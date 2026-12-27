//! A single chooser for saved destinations and new authorizations.
//! Keep the intent separate from the draft until a connection is actually chosen.
use super::*;

const PROVIDERS: &[(&str, &[&str])] = &[
    (
        "个人与团队网盘",
        &[
            "baidu",
            "alipan",
            "p115",
            "quark",
            "huaweidrive",
            "jianguoyun",
            "onedrive",
            "drive",
            "dropbox",
            "box",
            "pcloud",
            "yandex",
        ],
    ),
    ("对象存储", &["s3", "oss", "cos"]),
    (
        "服务器与网络存储",
        &["webdav", "sftp", "ftpes", "ftps", "ftp"],
    ),
    ("加密与压缩", &["crypt", "compress"]),
];

fn provider_label(key: &str) -> &'static str {
    match key {
        "baidu" => "百度网盘",
        "alipan" => "阿里云盘",
        "p115" => "115 网盘",
        "quark" => "夸克网盘（官方目录）",
        _ => bridge::Form::label(key),
    }
}

fn remote(name: &str) -> End {
    End {
        kind: Kind::Remote,
        path: format!("{name}:"),
        file: false,
    }
}

fn field(ui: &mut Ui, name: &str, value: &mut String, hint: &str, secret: bool) {
    ui.horizontal(|ui| {
        ui.add_sized([92., 28.], Label::new(name));
        ui.add_sized(
            [ui.available_width(), 28.],
            TextEdit::singleline(value).password(secret).hint_text(hint),
        );
    });
}

fn oauth_code(callback: &str, expected_state: &str, redirect: &str) -> Res<String> {
    let callback =
        reqwest::Url::parse(callback.trim()).map_err(|_| "请粘贴完整的 OAuth 回调地址")?;
    let redirect = reqwest::Url::parse(redirect.trim()).map_err(|_| "回调地址格式无效")?;
    if callback.scheme() != redirect.scheme()
        || callback.host_str() != redirect.host_str()
        || callback.port_or_known_default() != redirect.port_or_known_default()
        || callback.path() != redirect.path()
    {
        return Err("回调地址与已配置的地址不一致".into());
    }
    let pairs = callback.query_pairs().collect::<Vec<_>>();
    let state = pairs
        .iter()
        .find(|(k, _)| k == "state")
        .map(|x| x.1.as_ref())
        .unwrap_or("");
    if state != expected_state {
        return Err("OAuth state 不匹配，请重新开始授权".into());
    }
    pairs
        .iter()
        .find(|(k, _)| k == "code")
        .map(|x| x.1.to_string())
        .filter(|x| !x.is_empty())
        .ok_or("回调地址中没有授权码。请先在官方页面完成授权".into())
}

impl Accounts {
    fn read_baidu(&mut self, saved: Option<&baidu::Credentials>) {
        self.connected = saved.is_some();
        self.app = saved.map_or_else(String::new, |c| c.app_name.trim().to_owned());
        self.baidu_saved_key = saved
            .filter(|c| !c.client_secret.is_empty() && !c.client_id.trim().is_empty())
            .map(|c| c.client_id.trim().to_owned());
        // 仅回填公开的应用名称和 AppKey，SecretKey 不进入编辑框或撤销历史。
        self.cloud = baidu::Credentials {
            app_name: self.app.clone(),
            client_id: saved.map_or_else(String::new, |c| c.client_id.trim().to_owned()),
            ..Default::default()
        };
    }

    pub(super) fn count(&self) -> usize {
        self.names.len()
            + usize::from(self.connected)
            + usize::from(self.ali_connected)
            + usize::from(self.p115_connected)
    }
    pub(super) fn description(&self, end: &End) -> String {
        match end.kind {
            Kind::Baidu => format!(
                "百度网盘  ·  {}",
                if self.connected {
                    self.app.as_str()
                } else {
                    "待授权"
                }
            ),
            Kind::AliPan | Kind::P115 => format!("{}  ·  已连接", end.kind.label()),
            Kind::Remote => {
                let alias = end
                    .path
                    .split_once(':')
                    .map(|(name, _)| name)
                    .unwrap_or_default();
                if alias.is_empty() {
                    return "选择云盘或服务器".into();
                }
                match self.names.iter().find(|(n, _)| n == alias) {
                    Some((_, label)) if alias != *label => format!("{label}  ·  {alias}"),
                    _ => alias.to_string(),
                }
            }
            Kind::Local => end.kind.label().to_string(),
        }
    }
}

impl App {
    pub(super) fn reset_provider(&mut self) {
        self.accounts.cloud.client_secret.clear();
        self.accounts.cloud.access_token.clear();
        self.accounts.code.clear();
        self.accounts.token = false;
        self.accounts.other = Default::default();
        self.accounts.provider = None;
        self.accounts.selected = None;
        self.accounts.oauth_state.clear();
        self.accounts.qr = None;
    }
    pub(super) fn select_provider(&mut self, key: &'static str) {
        if key == "baidu" && self.accounts.connected {
            if self.accounts.purpose != Purpose::Manage {
                self.use_connection(self.baidu_root());
            } else {
                self.reauthorize_baidu();
            }
            return;
        }
        self.reset_provider();
        self.accounts.provider = Some(key);
        if key != "baidu" && key != "alipan" && key != "p115" && key != "quark" {
            self.accounts.other.select_service(key);
            let alias = match key {
                "s3" => "S3",
                "webdav" => "WebDAV",
                "ftpes" => "FTPes",
                "ftps" => "FTPs",
                "ftp" => "FTP",
                "drive" => "Google云端硬盘",
                "oss" => "阿里云OSS",
                "cos" => "腾讯云COS",
                "yandex" => "YandexDisk",
                _ => provider_label(key),
            };
            let mut name = alias.to_string();
            let mut index = 2;
            while self
                .accounts
                .names
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case(&name))
            {
                name = format!("{alias}-{index}");
                index += 1;
            }
            self.accounts.other.name = name;
        }
        self.info("仅在你发起授权、测试、浏览或执行任务时联网");
    }
    pub(super) fn reauthorize_baidu(&mut self) {
        self.reset_provider();
        match Vault::load(&self.dir) {
            Ok(v) => {
                self.accounts.read_baidu(v.baidu.as_ref());
                self.accounts.provider = Some("baidu");
                self.info("请在百度网页确认当前账号，授权完成前将保留原连接。");
            }
            Err(e) => self.bad(e),
        }
    }
    pub(super) fn quick(&mut self, upload: bool) {
        self.manage_connections(Purpose::Quick { upload });
    }
    pub(super) fn pick_connection(&mut self, source: bool) {
        self.manage_connections(Purpose::Wizard { source });
    }
    pub(super) fn connections(&mut self) {
        self.manage_connections(Purpose::Manage);
    }
    fn manage_connections(&mut self, purpose: Purpose) {
        self.reset_provider();
        self.accounts.purpose = purpose;
        self.dialog = Dialog::Connections;
        self.info("选择服务后再授权，已有连接可以直接使用");
        if !self.accounts.loaded {
            self.refresh_remotes()
        }
    }
    fn refresh_remotes(&mut self) {
        let dir = self.dir.clone();
        match Vault::load(&dir) {
            Ok(v) => {
                self.accounts.read_baidu(v.baidu.as_ref());
                self.accounts.ali_connected = v.ali.is_some();
                self.accounts.p115_connected = v.p115.is_some();
            }
            Err(e) => {
                self.accounts.read_baidu(None);
                self.bad(e);
                return;
            }
        }
        if !dir.join("remotes.conf").exists() {
            self.accounts.loaded = true;
            self.accounts.names.clear();
            return;
        }
        self.work = Some(Work::spawn("读取本机已保存的连接", move |c| {
            Ok(Reply::Remotes(Vault::bridge(&dir)?.profiles(c)?))
        }));
    }
    pub(super) fn connection_title(&self) -> &'static str {
        match self.accounts.purpose {
            Purpose::Manage => "连接管理",
            Purpose::Quick { upload: true } => "云盘上传  ·  选择目标连接",
            Purpose::Quick { upload: false } => "云盘下载  ·  选择源连接",
            Purpose::Wizard { source: true } => "选择源连接",
            Purpose::Wizard { source: false } => "选择目标连接",
        }
    }
    pub(super) fn use_connection(&mut self, end: End) {
        let purpose = self.accounts.purpose;
        if end.kind == Kind::Baidu && self.accounts.app.trim().is_empty() {
            self.bad("无法确定百度应用目录，请在已保存的连接中重新授权。");
            return;
        }
        self.close_dialog();
        match purpose {
            Purpose::Quick { upload } => {
                let name = self.accounts.description(&end);
                let (source, target) = if upload {
                    let to = if end.kind == Kind::Baidu {
                        self.baidu_default_target()
                    } else {
                        end
                    };
                    (End::default(), to)
                } else {
                    (end, End::default())
                };
                self.fresh(Job {
                    name: if upload {
                        format!("上传到 {name}")
                    } else {
                        format!("从 {name} 下载")
                    },
                    source,
                    target,
                    ..Default::default()
                });
                self.wizard.as_mut().unwrap().step = 1;
                self.info(if upload {
                    "请选择上传的本地文件夹或文件"
                } else {
                    "请浏览网盘选择需要下载的文件或目录"
                });
            }
            Purpose::Wizard { source } => {
                let prev = if source {
                    &self.job().source
                } else {
                    &self.job().target
                };
                if end.kind == Kind::Baidu {
                    // 同一账号下重选连接只确认服务。保留手填路径、旧应用路径及单文件标记。
                    if prev.kind != Kind::Baidu || prev.path.is_empty() {
                        let dest = if source {
                            end
                        } else {
                            self.baidu_default_target()
                        };
                        self.assign(source, dest);
                    }
                    self.info("已使用百度网盘连接，请核对目录。");
                    return;
                }
                if !(prev.kind == end.kind
                    && (prev.path == end.path
                        || match end.kind {
                            Kind::Remote => prev.path.starts_with(&end.path),
                            _ => false,
                        }))
                {
                    self.assign(source, end);
                }
                self.info("已选择连接，可浏览或输入目录");
            }
            Purpose::Manage => {}
        }
    }
    fn connection_changed(&mut self) -> bool {
        self.clear();
        self.pending.clear_cloud();
        if self.pending.save(&self.dir).is_err() {
            self.issues
                .insert(0, "无法更新失败清单，请检查数据目录权限".into());
        }
        self.settings.disarm_cloud();
        if let Some(w) = self.wizard.as_mut() {
            w.draft.approved.clear();
        }
        self.reset_provider();
        self.save()
    }
    fn complete_connection(&mut self, end: End) {
        if self.connection_changed() {
            if self.accounts.purpose == Purpose::Manage {
                self.info("已保存，可测试连接或新建上传、下载任务。云端计划需重新预览并执行。");
            } else {
                self.use_connection(end);
            }
        }
    }
    fn baidu_root(&self) -> End {
        End {
            kind: Kind::Baidu,
            path: self.baidu_path(),
            file: false,
        }
    }
    pub(super) fn baidu_default_target(&self) -> End {
        let root = self.baidu_root();
        // 不按任务名称猜测目标。新建时避开其他任务使用的同名子目录及其下级。
        let used: std::collections::HashSet<_> = self
            .settings
            .jobs
            .iter()
            .flat_map(|job| [&job.source, &job.target])
            .filter(|end| end.kind == Kind::Baidu)
            .filter_map(|end| {
                end.path
                    .strip_prefix(&root.path)?
                    .strip_prefix('/')?
                    .split('/')
                    .next()
            })
            .map(str::to_ascii_lowercase)
            .collect();
        let mut label = String::from("FileFlow");
        let mut i = 2;
        while used.contains(&label.to_ascii_lowercase()) {
            label = format!("FileFlow-{i}");
            i += 1;
        }
        root.child(&label)
    }
    pub(super) fn baidu_connected(&mut self, app: String) {
        self.accounts.connected = true;
        self.accounts.app = app.clone();
        self.accounts.cloud.app_name = app;
        self.complete_connection(self.baidu_root());
    }
    fn native_root(kind: Kind) -> End {
        End {
            kind,
            path: "/".into(),
            file: false,
        }
    }
    pub(super) fn native_connected(&mut self, kind: Kind) {
        match kind {
            Kind::AliPan => self.accounts.ali_connected = true,
            Kind::P115 => self.accounts.p115_connected = true,
            _ => return,
        }
        self.complete_connection(Self::native_root(kind));
    }
    pub(super) fn remote_added(&mut self, name: String, label: &'static str) {
        let end = remote(&name);
        self.accounts.names.push((name, label));
        self.accounts.names.sort();
        self.complete_connection(end);
    }
    pub(super) fn remote_removed(&mut self, name: String) {
        self.accounts.names.retain(|(n, _)| n != &name);
        if self.connection_changed() {
            self.info("已移除本机连接，远端文件保持原样");
        }
    }
    pub(super) fn forget_panel(&mut self, ui: &mut Ui) {
        let selected = self.accounts.selected.clone();
        let selected_kind = self.accounts.selected_kind;
        let name = selected
            .as_deref()
            .unwrap_or_else(|| selected_kind.map(Kind::label).unwrap_or("百度网盘"));
        ui.label(format!("移除「{name}」的本机连接配置？已存文件会保留。移除加密连接前请确认掌握恢复所需的密码。"));
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.queue.cloud_busy(), Button::new("确认移除"))
                .clicked()
            {
                self.dialog = Dialog::Connections;
                let dir = self.dir.clone();
                if let Some(kind) = selected_kind {
                    match Vault::load(&self.dir).and_then(|mut v| {
                        match kind {
                            Kind::AliPan => {
                                v.ali = None;
                                v.ali_account = 0;
                            }
                            Kind::P115 => {
                                v.p115 = None;
                                v.p115_account = 0;
                            }
                            _ => return Err("连接类型不匹配".into()),
                        }
                        v.save(&self.dir)
                    }) {
                        Ok(()) => {
                            if kind == Kind::AliPan {
                                self.accounts.ali_connected = false;
                            }
                            if kind == Kind::P115 {
                                self.accounts.p115_connected = false;
                            }
                            self.accounts.selected_kind = None;
                            if self.connection_changed() {
                                self.info(format!("已移除本机{}授权", kind.label()));
                            }
                        }
                        Err(e) => self.bad(e),
                    }
                } else if let Some(name) = selected {
                    self.work = Some(Work::spawn("移除连接", move |c| {
                        Vault::bridge(&dir)?.remove(&name, c)?;
                        Ok(Reply::RemoteRemoved(name))
                    }))
                } else {
                    match Vault::load(&dir).and_then(|mut v| {
                        v.baidu = None;
                        v.account = 0;
                        v.save(&dir)
                    }) {
                        Ok(()) => {
                            self.accounts.read_baidu(None);
                            if self.connection_changed() {
                                self.info("已移除本机百度网盘授权")
                            }
                        }
                        Err(e) => self.bad(e),
                    }
                }
            }
            if ui.button("取消").clicked() {
                self.accounts.selected = None;
                self.accounts.selected_kind = None;
                self.dialog = Dialog::Connections;
            }
        });
    }
    fn saved_row(&mut self, ui: &mut Ui, end: End, name: &str, label: &str) {
        ui.horizontal(|ui| {
            ui.add_sized(
                [155., 28.],
                Label::new(RichText::new(name).color(blue())).truncate(),
            )
            .on_hover_text(name);
            ui.add_sized(
                [136., 28.],
                Label::new(RichText::new(label).color(dim())).truncate(),
            )
            .on_hover_text(label);
            match self.accounts.purpose {
                Purpose::Manage if self.wizard.is_none() => {
                    for (title, upload) in [("上传", true), ("下载", false)] {
                        if ui.button(title).clicked() {
                            self.accounts.purpose = Purpose::Quick { upload };
                            self.use_connection(end.clone());
                        }
                    }
                }
                Purpose::Manage => {}
                _ => {
                    if ui.add(main_button("使用此连接")).clicked() {
                        self.use_connection(end.clone())
                    }
                }
            }
            if ui
                .add_enabled(!self.queue.cloud_busy(), Button::new("测试"))
                .on_hover_text("读取根目录，检查连接和访问权限")
                .clicked()
            {
                let dir = self.dir.clone();
                let base = end.clone();
                self.work = Some(Work::spawn("测试连接", move |c| {
                    Ok(Reply::Tested(engine::browse(&dir, base, c)?.items.len()))
                }));
            }
            if end.kind == Kind::Baidu
                && ui
                    .add_enabled(!self.queue.cloud_busy(), Button::new("重新授权"))
                    .on_hover_text("更新当前百度账号的授权。更换账号请先移除原连接。")
                    .clicked()
            {
                self.reauthorize_baidu();
            }
            if end.kind == Kind::AliPan
                && ui
                    .add_enabled(!self.queue.cloud_busy(), Button::new("授权"))
                    .clicked()
            {
                self.select_provider("alipan");
            }
            if end.kind == Kind::P115
                && ui
                    .add_enabled(!self.queue.cloud_busy(), Button::new("扫码"))
                    .clicked()
            {
                self.select_provider("p115");
            }
            if ui
                .add_enabled(!self.queue.cloud_busy(), Button::new("移除…"))
                .clicked()
            {
                self.accounts.selected = (end.kind == Kind::Remote).then(|| name.to_string());
                self.accounts.selected_kind =
                    matches!(end.kind, Kind::AliPan | Kind::P115).then_some(end.kind);
                self.dialog = Dialog::Forget;
            }
        });
    }
    fn saved_connections(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            heading(ui, "已保存的连接");
            if self.accounts.loaded {
                badge(
                    ui,
                    &format!("{} 个", self.accounts.count()),
                    if self.accounts.count() == 0 {
                        dim()
                    } else {
                        green()
                    },
                );
            }
            if ui
                .small_button("刷新")
                .on_hover_text("读取本机保存的连接列表")
                .clicked()
            {
                self.refresh_remotes()
            }
        });
        if self.accounts.count() > 0 {
            let mut rows = Vec::<(End, String, String)>::new();
            if self.accounts.connected {
                rows.push((
                    self.baidu_root(),
                    self.accounts.app.clone(),
                    "百度网盘".into(),
                ));
            }
            if self.accounts.ali_connected {
                rows.push((
                    Self::native_root(Kind::AliPan),
                    "阿里云盘".into(),
                    "官方 OpenAPI".into(),
                ));
            }
            if self.accounts.p115_connected {
                rows.push((
                    Self::native_root(Kind::P115),
                    "115 网盘".into(),
                    "官方 PKCE".into(),
                ));
            }
            for (name, label) in &self.accounts.names {
                rows.push((remote(name), name.clone(), (*label).into()));
            }
            ScrollArea::vertical()
                .id_salt("saved_accounts")
                .max_height(114.)
                .show_rows(ui, 28., rows.len(), |ui, range| {
                    for i in range {
                        let (end, name, label) = rows[i].clone();
                        self.saved_row(ui, end, &name, &label);
                    }
                });
        } else if self.accounts.loaded {
            ui.weak("还没有连接。选择下方的服务，授权后即可使用。");
        }
        ui.separator();
    }
    fn gallery(&mut self, ui: &mut Ui) {
        let busy = self.queue.cloud_busy();
        let compact = ui.ctx().content_rect().height() < 620.;
        let button_height = if compact { 27. } else { 32. };
        ui.spacing_mut().item_spacing.y = if compact { 4. } else { 6. };
        for &(title, keys) in PROVIDERS {
            if !compact {
                ui.add_space(3.);
            }
            ui.label(RichText::new(title).color(blue()).size(13.));
            for row in keys.chunks(3) {
                ui.columns(3, |cols| {
                    for (col, &key) in cols.iter_mut().zip(row) {
                        let saved = key == "baidu" && self.accounts.connected;
                        let reuse = saved && self.accounts.purpose != Purpose::Manage;
                        let label = if reuse {
                            "百度网盘 · 已连接"
                        } else if saved {
                            "重新授权百度网盘"
                        } else {
                            provider_label(key)
                        };
                        let hint = match key {
                            "baidu" if reuse => "使用已保存的百度网盘连接，无需重复授权",
                            "baidu" if saved => "更新当前百度账号的授权，原任务路径保持不变",
                            "baidu" => "使用百度开放平台个人应用授权",
                            "jianguoyun" => "使用坚果云 WebDAV 应用密码",
                            "s3" | "oss" | "cos" => "使用对象存储访问密钥",
                            "webdav" | "ftp" | "ftps" | "ftpes" | "sftp" => "填写服务器地址和账号",
                            "crypt" | "compress" => "为本机、NAS 或已保存的连接添加独立目录",
                            "alipan" => "使用个人阿里云盘官方 OpenAPI 和自有应用授权",
                            "p115" => "使用 115 官方 PKCE 扫码授权，需审核应用 AppID",
                            "quark" => "通过夸克官方客户端同步目录，再作为本地路径使用",
                            _ => "在浏览器中登录并确认授权",
                        };
                        if col
                            .add_enabled_ui(reuse || !busy, |ui| {
                                ui.add_sized(
                                    [ui.available_width(), button_height],
                                    Button::new(label),
                                )
                            })
                            .inner
                            .on_hover_text(hint)
                            .clicked()
                        {
                            self.select_provider(key);
                        }
                    }
                });
            }
        }
    }
    fn alipan_form(&mut self, ui: &mut Ui) {
        ui.label("使用阿里云盘官方 OpenAPI。请先在开发者门户创建并获批自己的桌面应用。");
        ui.hyperlink_to("打开开发者门户", "https://www.alipan.com/developer");
        field(
            ui,
            "Client ID",
            &mut self.accounts.ali_auth.client_id,
            "你的应用 Client ID",
            false,
        );
        field(
            ui,
            "Client Secret",
            &mut self.accounts.ali_auth.client_secret,
            "仅保存在本机 DPAPI 连接库",
            true,
        );
        field(
            ui,
            "回调地址",
            &mut self.accounts.ali_auth.redirect_uri,
            "与开放平台配置完全一致",
            false,
        );
        if ui.button("打开官方授权页面").clicked() {
            let mut random = [0u8; 32];
            if getrandom::fill(&mut random).is_ok() {
                self.accounts.oauth_state = random.iter().map(|v| format!("{v:02x}")).collect();
                match crate::native::ali::authorize_url(
                    &self.accounts.ali_auth,
                    &self.accounts.oauth_state,
                ) {
                    Ok(url) => ui.ctx().open_url(egui::OpenUrl::new_tab(url)),
                    Err(e) => self.bad(e),
                }
            } else {
                self.bad("无法生成安全授权状态，请重试");
            }
        }
        field(
            ui,
            "回调网址",
            &mut self.accounts.code,
            "粘贴授权完成后浏览器显示的完整回调地址",
            false,
        );
        if ui.add(main_button("验证并保存阿里云盘连接")).clicked() {
            match oauth_code(
                &self.accounts.code,
                &self.accounts.oauth_state,
                &self.accounts.ali_auth.redirect_uri,
            ) {
                Err(e) => self.bad(e),
                Ok(code) => {
                    let dir = self.dir.clone();
                    let mut auth = self.accounts.ali_auth.clone();
                    self.work = Some(Work::spawn("验证阿里云盘授权", move |c| {
                        crate::native::ali::exchange(&mut auth, &code, c)?;
                        let cl = crate::native::client(
                            Kind::AliPan,
                            std::sync::Arc::new(std::sync::Mutex::new(auth.clone())),
                        )?;
                        let account = cl.account_id(c)?;
                        if account == 0 {
                            return Err("未能核实阿里云盘账号，请检查授权范围".into());
                        }
                        let mut v = Vault::load(&dir)?;
                        v.ali_account = account;
                        v.ali = Some(auth);
                        v.save(&dir)?;
                        Ok(Reply::NativeConnected(Kind::AliPan))
                    }));
                }
            }
        }
        ui.weak(
            "只接受与应用配置一致的回调地址，并校验 OAuth state。真实授权依赖自己的应用审批权限。",
        );
    }
    fn p115_form(&mut self, ui: &mut Ui) {
        ui.label("使用 115 官方 OAuth 2.0 + PKCE 扫码授权。需先实名入驻并通过应用审核。");
        ui.hyperlink_to("打开 115 开放平台", "https://open.115.com/");
        field(
            ui,
            "AppID",
            &mut self.accounts.p115_auth.client_id,
            "你的审核通过应用 AppID",
            false,
        );
        ui.weak("此授权流程不需要 AppSecret。平台未公开固定并发或带宽保证。");
        if self.accounts.qr.is_none() {
            if ui.add(main_button("生成官方扫码授权二维码")).clicked() {
                let auth = self.accounts.p115_auth.clone();
                self.work = Some(Work::spawn("向 115 请求授权二维码", move |c| {
                    crate::native::p115::begin(&auth, c).map(Reply::NativeQr)
                }));
            }
            return;
        }
        let qr = self.accounts.qr.as_ref().unwrap();
        if let Ok(code) = qrcode::QrCode::new(qr.payload.as_bytes()) {
            let side = 208.;
            let (rect, _) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
            ui.painter().rect_filled(rect, 4., Color::WHITE);
            let scale = side / code.width() as f32;
            for y in 0..code.width() {
                for x in 0..code.width() {
                    if code[(x, y)] == qrcode::Color::Dark {
                        let module = egui::Rect::from_min_size(
                            rect.min + egui::vec2(x as f32 * scale, y as f32 * scale),
                            egui::vec2(scale, scale),
                        );
                        ui.painter().rect_filled(module, 0., Color::BLACK);
                    }
                }
            }
            ui.label("请用 115 客户端扫码并确认授权。二维码内容不会写入日志。");
        } else {
            ui.colored_label(red(), "二维码内容无效，请重新生成。");
        }
        ui.horizontal(|ui| {
            if ui.add(main_button("我已扫码，完成授权")).clicked() {
                let mut auth = self.accounts.p115_auth.clone();
                let qr = self.accounts.qr.as_ref().unwrap().clone();
                let dir = self.dir.clone();
                self.work = Some(Work::spawn("等待 115 官方扫码授权", move |c| {
                    crate::native::p115::finish(&mut auth, &qr, c)?;
                    let cl = crate::native::client(
                        Kind::P115,
                        std::sync::Arc::new(std::sync::Mutex::new(auth.clone())),
                    )?;
                    let account = cl.account_id(c)?;
                    if account == 0 {
                        return Err("未能核实 115 账号，请重新扫码".into());
                    }
                    let mut v = Vault::load(&dir)?;
                    v.p115_account = account;
                    v.p115 = Some(auth);
                    v.save(&dir)?;
                    Ok(Reply::NativeConnected(Kind::P115))
                }));
            }
            if ui.button("重新生成二维码").clicked() {
                self.accounts.qr = None;
            }
        });
    }
    fn quark_guide(&mut self, ui: &mut Ui) {
        ui.label("当前未核实到面向普通 Windows 第三方客户端的通用官方文件 API 授权。");
        ui.hyperlink_to("打开夸克网盘官方页面", "https://pan.quark.cn/");
        ui.label("可先用夸克官方客户端同步或下载到本地目录，再在 FileFlow 任务里选择该文件夹。");
        ui.weak("夸克网盘 Skill 授权码适用于 Skill 专用流程，不能作为通用登录凭证。");
    }
    fn bridge_form(&mut self, ui: &mut Ui) {
        let oauth = self.accounts.other.browser_auth();
        self.accounts.other.ui(ui);
        ui.add_space(5.);
        if oauth {
            ui.weak("请在浏览器中核对服务商、登录账号与申请权限，仅在官方页面登录。");
        }
        if ui
            .add(main_button(if oauth {
                "打开浏览器并授权"
            } else {
                "保存连接"
            }))
            .clicked()
        {
            let form = self.accounts.other.clone();
            let dir = self.dir.clone();
            self.work = Some(Work::spawn(
                if oauth {
                    "请在浏览器中完成授权，完成后会自动返回"
                } else {
                    "保存连接"
                },
                move |c| {
                    let cl = Vault::bridge(&dir)?;
                    cl.create(&form, c)?;
                    Ok(Reply::RemoteAdded(
                        form.name.trim().into(),
                        bridge::Form::label(form.kind()),
                    ))
                },
            ));
        }
        ui.weak("连接信息加密保存在当前 Windows 用户下。请保留随附的 tools 目录。");
    }
    pub(super) fn connection_panel(&mut self, ui: &mut Ui) {
        let busy = self.queue.cloud_busy() || self.work.is_some();
        if busy {
            ui.colored_label(
                amber(),
                "云端任务进行中，可选择已有连接。请等待任务结束后再添加、测试、授权或移除连接。",
            );
        }
        let max_height =
            (ui.ctx().content_rect().height() - if busy { 205. } else { 175. }).max(140.);
        let key = self.accounts.provider;
        if let Some(key) = key {
            ui.horizontal(|ui| {
                if ui.button("返回选择").clicked() {
                    self.reset_provider();
                    self.info("选择现有连接或添加新服务");
                    return;
                }
                heading(ui, provider_label(key));
            });
            if self.accounts.provider.is_none() {
                return;
            }
            ScrollArea::vertical()
                .id_salt(("auth", key))
                .max_height(max_height)
                .show(ui, |ui| {
                    ui.add_enabled_ui(!busy, |ui| {
                        if key == "baidu" {
                            self.baidu_form(ui)
                        } else if key == "alipan" {
                            self.alipan_form(ui)
                        } else if key == "p115" {
                            self.p115_form(ui)
                        } else if key == "quark" {
                            self.quark_guide(ui)
                        } else {
                            self.bridge_form(ui)
                        }
                    });
                });
        } else {
            ScrollArea::vertical()
                .id_salt("connection_catalog")
                .max_height(max_height + 30.)
                .show(ui, |ui| {
                    self.saved_connections(ui);
                    self.gallery(ui);
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gallery_exposes_every_reviewed_service_once() {
        let mut keys = PROVIDERS
            .iter()
            .flat_map(|(_, members)| members.iter().copied())
            .collect::<Vec<_>>();
        keys.sort();
        let mut expected = bridge::Form::services()
            .into_iter()
            .map(|x| x.0)
            .collect::<Vec<_>>();
        expected.push("baidu");
        expected.extend(["alipan", "p115", "quark"]);
        expected.sort();
        assert_eq!(keys, expected);
    }

    #[test]
    fn alipan_callback_requires_matching_redirect_and_state() {
        let valid = oauth_code(
            "https://localhost/callback?code=one-time&state=expected",
            "expected",
            "https://localhost/callback",
        )
        .unwrap();
        assert_eq!(valid, "one-time");
        assert!(oauth_code(
            "https://localhost/callback?code=one-time&state=wrong",
            "expected",
            "https://localhost/callback",
        )
        .is_err());
        assert!(oauth_code(
            "https://evil.example/callback?code=one-time&state=expected",
            "expected",
            "https://localhost/callback",
        )
        .is_err());
    }
}
