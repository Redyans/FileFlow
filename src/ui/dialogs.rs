use super::*;

// 仅在后台兑换授权码时取出当前用户保存的密钥。换应用或改 AppKey 不能沿用旧密钥。
pub(super) fn baidu_secret<'a>(
    form: &'a baidu::Credentials,
    saved: Option<&'a baidu::Credentials>,
) -> Res<&'a str> {
    if !form.client_secret.trim().is_empty() {
        return Ok(form.client_secret.trim());
    }
    saved
        .filter(|s| {
            !s.client_id.is_empty()
                && s.client_id == form.client_id.trim()
                && s.app_name == form.app_name.trim()
                && !s.client_secret.trim().is_empty()
        })
        .map(|s| s.client_secret.trim())
        .ok_or_else(|| "找不到匹配此应用和 AppKey 的已保存密钥，请填写 SecretKey。".into())
}

pub(super) fn check_baidu_account(v: &Vault, account: u64) -> Res<()> {
    if account == 0 {
        return Err("未能核实百度账号，请检查授权范围。".into());
    }
    if v.baidu.is_some() && v.account != account {
        return Err(
            "账号与已保存的百度连接不符。请用原账号授权，或先移除旧连接再切换账号。".into(),
        );
    }
    Ok(())
}
fn field(ui: &mut Ui, name: &str, text: &mut String, hint: &str, secret: bool) {
    ui.horizontal(|ui| {
        ui.add_sized([92., 28.], Label::new(name));
        ui.add_sized(
            [ui.available_width(), 28.],
            TextEdit::singleline(text).password(secret).hint_text(hint),
        );
    });
}
impl App {
    pub(super) fn close_dialog(&mut self) {
        self.reset_provider();
        self.accounts.purpose = Purpose::Manage;
        self.folder = Folder::default();
        self.dialog = Dialog::None;
    }
    fn connect_baidu(&mut self) {
        let dir = self.dir.clone();
        let token = self.accounts.token;
        let form = self.accounts.cloud.clone();
        let code = self.accounts.code.clone();
        let name = form.app_name.trim().to_owned();
        if name.is_empty()
            || name.contains(['\\', '/'])
            || matches!(name.as_str(), "." | "..")
            || name.chars().any(char::is_control)
        {
            self.bad("请填写开放平台中的应用名称");
            return;
        }
        if token && form.access_token.trim().is_empty() {
            self.bad("请粘贴当前应用的访问令牌。");
            return;
        }
        if !token && (form.client_id.trim().is_empty() || code.trim().is_empty()) {
            self.bad("请确认 AppKey，并粘贴百度授权页返回的一次性授权码。");
            return;
        }
        self.work = Some(Work::spawn("验证百度网盘授权", move |c| {
            let mut auth = if token {
                baidu::Credentials {
                    access_token: form.access_token.trim().to_owned(),
                    ..Default::default()
                }
            } else {
                let saved = Vault::load(&dir)?;
                let secret = baidu_secret(&form, saved.baidu.as_ref())?;
                baidu::exchange(&form.client_id, secret, &code)?
            };
            auth.app_name = name.clone();
            let cl = baidu::Client::new(auth)?;
            cl.validate_writable(&format!("/apps/{name}"))?;
            let account = cl.account_id(c)?;
            c.check().map_err(err)?;
            let mut v = Vault::load(&dir)?;
            check_baidu_account(&v, account)?;
            v.account = account;
            v.baidu = Some(cl.credentials());
            v.save(&dir)?;
            Ok(Reply::Connected(name))
        }))
    }
    pub(super) fn baidu_form(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if self.accounts.connected {
                badge(ui, "重新授权", green());
                ui.label("仅更新已连接的账号。切换账号请先移除原连接。");
            } else {
                badge(ui, "未连接", dim());
                ui.label("使用百度官方授权，登录只在百度网页进行。");
            }
        });
        ui.separator();
        ui.horizontal(|ui| {
            heading(ui, "1   创建或选择个人应用");
            ui.hyperlink_to(
                "打开百度网盘控制台",
                "https://pan.baidu.com/union/console/applist",
            );
        });
        if self.accounts.connected {
            ui.weak("应用名称决定上传目录，重新授权不会改写任务路径。已有连接可返回直接使用。");
        } else {
            ui.weak("在百度网盘开放平台创建「个人使用 · 软件」应用。应用名称与控制台保持一致。");
        }
        field(
            ui,
            "应用名称",
            &mut self.accounts.cloud.app_name,
            "例如 我的备份",
            false,
        );
        ui.horizontal(|ui| {
            heading(ui, "2   授权");
            ui.selectable_value(&mut self.accounts.token, false, "授权码");
            ui.selectable_value(&mut self.accounts.token, true, "已有令牌");
        });
        if self.accounts.token {
            field(
                ui,
                "访问令牌",
                &mut self.accounts.cloud.access_token,
                "仅本人应用的 Access Token，过期后需更新",
                true,
            );
        } else {
            field(
                ui,
                "AppKey",
                &mut self.accounts.cloud.client_id,
                "应用的 AppKey，非数字 AppID",
                false,
            );
            let reusable = self.accounts.baidu_saved_key.as_deref()
                == Some(self.accounts.cloud.client_id.trim())
                && self.accounts.cloud.app_name.trim() == self.accounts.app;
            field(
                ui,
                "SecretKey",
                &mut self.accounts.cloud.client_secret,
                if reusable {
                    "已加密保存，留空沿用。密钥已更新时再填写"
                } else {
                    "请填写与 AppKey 对应的 SecretKey"
                },
                true,
            );
            ui.horizontal(|ui| {
                if ui.button("打开百度授权页").clicked() {
                    match baidu::authorize_url(&self.accounts.cloud.client_id) {
                        Ok(url) => ui.ctx().open_url(egui::OpenUrl::new_tab(url)),
                        Err(e) => self.bad(e),
                    }
                }
                ui.weak("确认网盘权限后，复制网页返回的授权码。");
            });
            field(
                ui,
                "授权码",
                &mut self.accounts.code,
                "一次有效，10 分钟内使用",
                true,
            );
        }
        ui.add_space(4.);
        ui.horizontal(|ui| {
            if ui
                .add(main_button(if self.accounts.connected {
                    "重新授权并保存"
                } else {
                    "连接百度网盘"
                }))
                .clicked()
            {
                self.connect_baidu()
            }
            ui.weak("密钥和令牌由当前 Windows 用户加密保存。");
        });
        ui.separator();
        ui.label("上传位置为 /apps/应用名称/，对应网盘中的「我的应用数据」。下载范围取决于应用权限。若无法读取已有资料，可先在百度网盘中复制到应用目录。");
        ui.colored_label(
            amber(),
            "上传时会跳过空文件。单文件上限随会员等级变化，最高 20 GB。",
        );
    }
    fn browser(&mut self, ui: &mut Ui) {
        let base = self.folder.base.clone();
        let mut next = None;
        let mut pick = None;
        let mut multi = false;
        ui.horizontal_wrapped(|ui| {
            if !self.restore {
                let parent = match base.kind {
                    Kind::Local => None,
                    Kind::Baidu | Kind::AliPan | Kind::P115 => {
                        base.path.trim_end_matches('/').rsplit_once('/').map(|x| {
                            if x.0.is_empty() {
                                "/".into()
                            } else {
                                x.0.to_owned()
                            }
                        })
                    }
                    Kind::Remote => base.path.split_once(':').and_then(|(name, tail)| {
                        if tail.trim_end_matches('/').is_empty() {
                            None
                        } else {
                            let p = tail
                                .trim_end_matches('/')
                                .rsplit_once('/')
                                .map(|x| x.0)
                                .unwrap_or_default();
                            Some(format!(
                                "{name}:{}",
                                if p.is_empty() && tail.starts_with('/') {
                                    "/"
                                } else {
                                    p
                                }
                            ))
                        }
                    }),
                };
                if ui
                    .add_enabled(parent.is_some(), Button::new("上一级"))
                    .clicked()
                {
                    next = Some(End {
                        path: parent.unwrap(),
                        ..base.clone()
                    })
                }
                if base.kind == Kind::Baidu && ui.button("应用目录").clicked() {
                    next = Some(End {
                        path: self.baidu_path(),
                        ..base.clone()
                    })
                }
                if base.kind == Kind::Baidu && ui.button("网盘根目录").clicked() {
                    next = Some(End {
                        path: "/".into(),
                        ..base.clone()
                    })
                }
                if ui
                    .add_enabled(self.marks.is_empty(), main_button("选择当前目录"))
                    .clicked()
                {
                    pick = Some(base.clone())
                }
            }
            if ui.button("刷新").clicked() {
                next = Some(base.clone())
            }
            ui.add(
                TextEdit::singleline(&mut self.search)
                    .hint_text("筛选名称")
                    .desired_width(140.),
            );
        });
        trim(ui, &base.path, blue());
        if self.source_side && !self.restore {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        !self.marks.is_empty(),
                        Button::new(format!("使用勾选项 ({})", self.marks.len())),
                    )
                    .clicked()
                {
                    multi = true;
                }
                if ui.button("清除勾选").clicked() {
                    self.marks.clear();
                }
                ui.weak("勾选同一目录下的项目。确认后替换包含规则。");
            });
        }
        if self.restore {
            ui.label("选择一次执行中保留的旧文件，创建独立的单向恢复任务。请指定新的恢复目录。");
        }
        // Build the browser index only when the query or browser mode changes.
        // The previous implementation lowercased every item and allocated a
        // new row vector on every frame, which becomes visible with large cloud
        // directories even while the user is only scrolling.
        let search = self.search.to_lowercase();
        if browser_filter_cache_stale(
            self.browser_filter_search.as_deref(),
            &search,
            self.browser_filter_restore,
            self.restore,
            self.browser_filter_source_side,
            self.source_side,
            self.browser_rows.len(),
            self.folder.items.len(),
        ) {
            self.browser_filter_search = Some(search.clone());
            self.browser_filter_restore = self.restore;
            self.browser_filter_source_side = self.source_side;
            self.browser_rows.clear();
            self.browser_rows.reserve(self.folder.items.len());
            for (i, (name, is_dir, _)) in self.folder.items.iter().enumerate() {
                if (!self.restore || *is_dir)
                    && (*is_dir || self.source_side)
                    && (search.is_empty() || name.to_lowercase().contains(&search))
                {
                    self.browser_rows.push(i);
                }
            }
            if self.restore {
                self.browser_rows
                    .sort_unstable_by(|a, b| self.folder.items[*b].0.cmp(&self.folder.items[*a].0));
            }
        }
        let rows_len = self.browser_rows.len();
        if rows_len == 0 {
            ui.weak("没有匹配项。当前文件夹可能为空，或超出可见范围。");
        }
        ScrollArea::vertical()
            .id_salt("folders")
            .max_height((ui.ctx().content_rect().height() - 270.).max(125.))
            .show_rows(ui, 28., rows_len, |ui, range| {
                for i in range {
                    let (name, folder, size) = &self.folder.items[self.browser_rows[i]];
                    ui.horizontal(|ui| {
                        if self.restore {
                            if ui.button("恢复此批次").clicked() {
                                pick = Some(base.child(name))
                            }
                            if let Ok(n) = name.parse::<u64>() {
                                ui.label(platform::display_time(n));
                            }
                            trim(ui, name, dim());
                        } else {
                            if self.source_side {
                                let pattern = if *folder {
                                    format!("./{name}/**")
                                } else {
                                    format!("./{name}")
                                };
                                let mut mark = self.marks.contains(&pattern);
                                if ui
                                    .add_enabled(
                                        !name.contains(['*', '?', '\\', '/', '\r', '\n']),
                                        egui::Checkbox::without_text(&mut mark),
                                    )
                                    .on_hover_text(format!("勾选 {name}"))
                                    .changed()
                                {
                                    if mark {
                                        self.marks.insert(pattern);
                                    } else {
                                        self.marks.remove(&pattern);
                                    }
                                }
                            }
                            if ui
                                .add_enabled(
                                    self.marks.is_empty(),
                                    Button::new(if *folder {
                                        "选择目录"
                                    } else {
                                        "选择文件"
                                    }),
                                )
                                .clicked()
                            {
                                let mut child = base.child(name);
                                child.file = !*folder;
                                pick = Some(child)
                            }
                            if *folder {
                                if ui
                                    .add(
                                        Label::new(RichText::new(name).color(blue()))
                                            .sense(egui::Sense::click())
                                            .truncate(),
                                    )
                                    .on_hover_text("打开文件夹")
                                    .clicked()
                                {
                                    next = Some(base.child(name))
                                }
                            } else {
                                ui.weak(format_bytes(*size));
                                trim(ui, name, text());
                            }
                        }
                    });
                }
            });
        if multi {
            self.edit().include = self.marks.iter().cloned().collect::<Vec<_>>().join("\n");
            self.edit().root_only = false;
            self.assign(true, base.clone());
            self.close_dialog();
            self.info("已按所选项目生成包含规则");
        } else if let Some(e) = next {
            self.browse(e)
        }
        if let Some(e) = pick {
            if self.restore {
                self.close_dialog();
                self.fresh(Job {
                    name: "恢复旧版本".into(),
                    source: e,
                    ..Default::default()
                });
                self.wizard.as_mut().unwrap().step = 2;
            } else {
                self.assign(self.source_side, e);
                self.close_dialog()
            }
        }
    }
    pub(super) fn dialogs(&mut self, ctx: &Context) {
        if self.dialog == Dialog::None {
            return;
        }
        let mode = self.dialog;
        let modal = egui::Modal::new(egui::Id::new("active_dialog")).show(ctx, |ui| {
            let width: f32 = if matches!(mode, Dialog::Browse | Dialog::Connections | Dialog::Preferences) {
                646.
            } else {
                455.
            };
            ui.set_width(width.min(ctx.content_rect().width() - 55.));
            ui.horizontal(|ui| {
                heading(
                    ui,
                    match mode {
                        Dialog::Connections => self.connection_title(),
                        Dialog::Browse if self.restore => "版本恢复",
                        Dialog::Browse if self.source_side => "选择源文件或目录",
                        Dialog::Browse => "选择目标目录",
                        Dialog::About => concat!("关于 FileFlow  ·  v", env!("CARGO_PKG_VERSION")),
                        Dialog::Remove => "移除任务",
                        Dialog::Forget => "移除连接",
                        Dialog::Preferences => "性能与常驻",
                        _ => "",
                    },
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(self.work.is_none(), Button::new("关闭"))
                        .clicked()
                    {
                        self.close_dialog()
                    }
                });
            });
            ui.separator();
            ui.add_enabled_ui(self.work.is_none(), |ui| match mode {
                Dialog::Connections => self.connection_panel(ui),
                Dialog::Browse => self.browser(ui),
                Dialog::Preferences => self.preferences_panel(ui),
                Dialog::About => {
                    ui.label(
                        "1   从「云盘上传」「云盘下载」或任务向导选择网盘、服务器和本地目录。",
                    );
                    ui.label("2   按 F5 可预览差异。双向同步按修改时间保留较新版本，默认跳过同时间文件。");
                    ui.label("3   按 Ctrl+Enter 执行。收起到托盘后继续传输，退出程序时停止。");
                    ui.label("恢复旧版请打开「传输」菜单，选择版本区，再指定独立的恢复目录。");
                    ui.label("自动执行需在「设置与计划」选择触发方式，再手动执行一次。");
                    ui.label("「虚拟盘」将本机文件夹显示在「此电脑」。登录后自动恢复请勾选「设置 → 开机启动」。正常退出时解除本程序创建的盘符。");
                    ui.separator();
                    ui.weak("当前数据、日志和断点目录");
                    ui.label(self.dir.display().to_string());
                }
                Dialog::Remove => {
                    ui.label(format!(
                        "从列表移除「{}」及其计划？保留所有实际文件。",
                        self.job().name
                    ));
                    if ui.button("确认移除").clicked() {
                        self.settings.jobs.remove(self.settings.chosen);
                        if self.settings.jobs.is_empty() {
                            self.settings.jobs.push(Job::default())
                        }
                        self.settings.chosen =
                            self.settings.chosen.min(self.settings.jobs.len() - 1);
                        self.clear();
                        self.close_dialog();
                        self.save();
                    }
                }
                Dialog::Forget => self.forget_panel(ui),
                Dialog::None => {}
            });
            if let Some(w) = &self.work {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(&w.label);
                    if ui.button("停止").clicked() {
                        w.ctrl.cancel()
                    }
                });
            } else if matches!(mode, Dialog::Connections | Dialog::Browse) {
                trim(ui, &self.status, if self.error { red() } else { dim() });
            }
        });
        if modal.should_close() && self.work.is_none() && self.dialog == mode {
            self.close_dialog()
        }
    }
}
