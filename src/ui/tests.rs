use super::*;
use std::{fs, thread, time::Instant};
struct Case(PathBuf);
impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn make() -> (Case, Context, App) {
    let path =
        std::env::temp_dir().join(format!("FileFlow 界面回归 {:x}", getrandom::u64().unwrap()));
    let ctx = Context::default();
    let dir = path.join("data");
    fs::create_dir_all(&dir).unwrap();
    let app = App::new(&ctx, dir, vec![], None);
    (Case(path), ctx, app)
}
fn test_frame(
    ctx: &Context,
    app: &mut App,
    key: Option<(egui::Modifiers, Key)>,
    drop: Vec<PathBuf>,
) {
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800., 550.),
        )),
        ..Default::default()
    };
    if let Some((modifiers, key)) = key {
        input.modifiers = modifiers;
        input.events.push(egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        });
    }
    input.dropped_files = drop
        .into_iter()
        .map(|path| egui::DroppedFile {
            path: Some(path),
            ..Default::default()
        })
        .collect();
    let _ = ctx.run(input, |ctx| {
        app.tick(ctx);
        app.inputs(ctx);
        app.chrome(ctx);
        if app.wizard.is_some() && app.dialog == Dialog::None {
            app.wizard_ui(ctx)
        } else {
            app.dialogs(ctx);
        }
    });
}
fn wait(app: &mut App, ctx: &Context) {
    let start = Instant::now();
    while app.work.is_some() || !app.queue.empty() {
        app.tick(ctx);
        assert!(start.elapsed() < Duration::from_secs(20));
        thread::sleep(Duration::from_millis(10));
    }
}

// None represents the native close request, including Alt+F4.
fn close_frame(ctx: &Context, app: &mut App, key: Option<Key>) -> Vec<egui::ViewportCommand> {
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800., 550.),
        )),
        ..Default::default()
    };
    if let Some(key) = key {
        input.events.push(egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
    } else {
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .events
            .push(egui::ViewportEvent::Close);
    }
    let output = ctx.run(input, |ctx| app.draw(ctx));
    output.viewport_output[&egui::ViewportId::ROOT]
        .commands
        .clone()
}

#[test]
fn close_cancel_does_not_commit_or_discard_the_open_editor() {
    let (_dir, ctx, mut app) = make();
    app.new_job();
    app.edit().name = "尚未保存".into();
    let commands = close_frame(&ctx, &mut app, None);
    assert!(commands.contains(&egui::ViewportCommand::CancelClose));
    close_frame(&ctx, &mut app, Some(Key::R));
    close_frame(&ctx, &mut app, Some(Key::Escape));
    assert!(app.close_prompt.is_none() && !app.closing && !app.background);
    assert_eq!(app.job().name, "尚未保存");
    assert_eq!(app.settings.runtime.close_action, CloseAction::Ask);
    assert!(!app.dir.join("settings.json").exists());
    close_frame(&ctx, &mut app, None);
    let commands = close_frame(&ctx, &mut app, Some(Key::M));
    assert!(commands.contains(&egui::ViewportCommand::Minimized(true)));
    assert_eq!(app.settings.runtime.close_action, CloseAction::Ask);
    assert_eq!(app.job().name, "尚未保存");
}

#[test]
fn close_choice_roundtrips_and_can_be_reset() {
    for (key, action) in [
        (Key::T, CloseAction::Tray),
        (Key::M, CloseAction::Taskbar),
        (Key::X, CloseAction::Exit),
    ] {
        let (_dir, ctx, mut app) = make();
        close_frame(&ctx, &mut app, None);
        close_frame(&ctx, &mut app, Some(Key::R));
        close_frame(&ctx, &mut app, Some(key));
        assert_eq!(app.background, action == CloseAction::Tray);
        assert_eq!(app.closing, action == CloseAction::Exit);
        assert!(app.close_prompt.is_none());
        let mut restored = App::new(&ctx, app.dir.clone(), vec![], None);
        assert_eq!(restored.settings.runtime.close_action, action);
        let commands = close_frame(&ctx, &mut restored, None);
        assert!(restored.close_prompt.is_none());
        assert_eq!(restored.background, action == CloseAction::Tray);
        assert_eq!(restored.closing, action == CloseAction::Exit);
        assert_eq!(
            commands.contains(&egui::ViewportCommand::Minimized(true)),
            action == CloseAction::Taskbar
        );
        restored.open_preferences();
        restored.preferences.close_action = CloseAction::Ask;
        restored.save_preferences();
        assert_eq!(load(&app.dir).0.runtime.close_action, CloseAction::Ask);
    }
}

#[test]
fn close_to_tray_keeps_direct_execution_running_without_a_window() {
    let (dir, ctx, mut app) = make();
    let src = dir.0.join("后台源");
    let dst = dir.0.join("后台目标");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("继续.txt"), b"tray").unwrap();
    app.edit().source = End::local(src.display().to_string());
    app.edit().target = End::local(dst.display().to_string());
    app.confirm();
    let ctrl = app.work.as_ref().unwrap().ctrl.clone();
    close_frame(&ctx, &mut app, None);
    close_frame(&ctx, &mut app, Some(Key::Escape));
    assert!(!ctrl.cancelled() && !app.closing);
    close_frame(&ctx, &mut app, None);
    close_frame(&ctx, &mut app, Some(Key::T));
    assert!(app.background && app.close_prompt.is_none());
    assert!(!close_frame(&ctx, &mut app, None).contains(&egui::ViewportCommand::CancelClose));
    let start = Instant::now();
    while app.work.is_some() || !app.queue.empty() {
        app.tick_tasks();
        assert!(start.elapsed() < Duration::from_secs(20));
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fs::read(dst.join("继续.txt")).unwrap(), b"tray");
    assert!(app.last_run.as_deref().is_some_and(|s| s.contains("完成")));
}

#[test]
fn close_prompt_does_not_interrupt_a_preview_and_explicit_exit_never_prompts_again() {
    let (dir, ctx, mut app) = make();
    let src = dir.0.join("只看预览");
    let dst = dir.0.join("不应写入");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("文件"), b"only preview").unwrap();
    app.edit().source = End::local(src.display().to_string());
    app.edit().target = End::local(dst.display().to_string());
    app.preview();
    wait(&mut app, &ctx);
    close_frame(&ctx, &mut app, None);
    close_frame(&ctx, &mut app, Some(Key::Escape));
    assert!(app.plan.is_some());
    assert!(app.prepare_tray());
    assert!(app.plan.is_some() && !dst.exists());
    app.begin_exit();
    close_frame(&ctx, &mut app, None);
    assert!(app.closing && !app.background && app.close_prompt.is_none());
}

#[test]
fn close_legacy_tray_opt_in_and_action_override() {
    let (_dir, _ctx, app) = make();
    for (legacy, action) in [("true", CloseAction::Tray), ("false", CloseAction::Ask)] {
        let json = format!(r#"{{"schema_version":4,"runtime":{{"close_to_tray":{legacy}}}}}"#);
        fs::write(app.dir.join("settings.json"), json).unwrap();
        assert_eq!(load(&app.dir).0.runtime.close_action, action);
    }
    fs::write(
        app.dir.join("settings.json"),
        r#"{"schema_version":4,"runtime":{"close_to_tray":true,"close_action":"Ask"}}"#,
    )
    .unwrap();
    assert_eq!(load(&app.dir).0.runtime.close_action, CloseAction::Ask);
}

#[test]
fn runtime_preferences_round_trip_without_changing_approvals() {
    let (_dir, ctx, mut app) = make();
    app.settings.jobs[0].trigger = Trigger::Minutes;
    app.settings.jobs[0].approved = app.job().signature();
    let original = app.job().clone();
    assert!(!app.settings.runtime.quiet_login);
    assert_eq!(app.settings.runtime.close_action, CloseAction::Ask);
    app.open_preferences();
    app.preferences.quiet_login = true;
    test_frame(
        &ctx,
        &mut app,
        Some((egui::Modifiers::NONE, Key::Escape)),
        vec![],
    );
    assert!(!app.settings.runtime.quiet_login);
    app.open_preferences();
    app.preferences.quiet_login = true;
    app.preferences.close_action = CloseAction::Tray;
    app.preferences.isolation_limit = 0;
    app.preferences.policy.max_workers = 1024;
    app.preferences.policy.preset = crate::performance::Preset::Game;
    test_frame(&ctx, &mut app, None, vec![]);
    app.save_preferences();
    let (saved, warning) = load(&app.dir);
    assert!(warning.is_empty());
    assert_eq!(saved.jobs[0], original);
    assert!(saved.jobs[0].armed());
    assert_eq!(saved.runtime, app.queue.options);
    assert_eq!(saved.runtime.policy.max_workers, 32);
    assert_eq!(saved.runtime.isolation_limit, 1);
    assert!(saved.runtime.quiet_login);
    assert_eq!(saved.runtime.close_action, CloseAction::Tray);
    assert!(app.prepare_tray());
}
#[test]
fn drag_two_folders_preview_execute_and_save_no_os_input() {
    let (dir, ctx, mut app) = make();
    let src = dir.0.join("工作 文件");
    let dst = dir.0.join("备份 测试");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("测试.txt"), b"hello").unwrap();
    test_frame(&ctx, &mut app, None, vec![src.clone(), dst.clone()]);
    assert_eq!(app.job().source.path, src.display().to_string());
    assert_eq!(app.job().target.path, dst.display().to_string());
    test_frame(
        &ctx,
        &mut app,
        Some((egui::Modifiers::NONE, Key::F5)),
        vec![],
    );
    wait(&mut app, &ctx);
    assert!(!app.error, "{}", app.status);
    assert_eq!(app.plan.as_ref().unwrap().1.totals().count, 1);
    assert!(!dst.exists());
    test_frame(
        &ctx,
        &mut app,
        Some((egui::Modifiers::CTRL, Key::Enter)),
        vec![],
    );
    wait(&mut app, &ctx);
    assert_eq!(fs::read(dst.join("测试.txt")).unwrap(), b"hello");
    test_frame(
        &ctx,
        &mut app,
        Some((egui::Modifiers::CTRL, Key::N)),
        vec![],
    );
    assert!(app.wizard.is_some());
    app.edit().source = End::local(src.display().to_string());
    app.edit().target = End::local(dst.display().to_string());
    test_frame(
        &ctx,
        &mut app,
        Some((egui::Modifiers::CTRL, Key::S)),
        vec![],
    );
    assert_eq!(load(&app.dir).0.jobs.len(), 2);
    app.connections();
    test_frame(
        &ctx,
        &mut app,
        Some((egui::Modifiers::NONE, Key::Escape)),
        vec![],
    );
    assert!(app.dialog == Dialog::None);
}

#[test]
fn execute_without_preview_scans_in_background_then_starts_transfer() {
    let (dir, ctx, mut app) = make();
    let src = dir.0.join("直接同步源");
    let dst = dir.0.join("直接同步目标");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("资料.txt"), b"direct-start").unwrap();
    app.edit().source = End::local(src.display().to_string());
    app.edit().target = End::local(dst.display().to_string());

    app.confirm();
    assert!(app.work.is_some());
    assert_eq!(app.work.as_ref().unwrap().label, "检查差异并执行");
    wait(&mut app, &ctx);

    assert_eq!(fs::read(dst.join("资料.txt")).unwrap(), b"direct-start");
    assert!(app.plan.is_none());
    assert!(!app.execute_after_preview);
    assert!(app.last_run.as_deref().is_some_and(|s| s.contains("完成")));
    assert!(app.recent_transfer.iter().any(|(_, row)| {
        row.name == "资料.txt" && row.action == "复制到目标" && row.status == "已完成"
    }));
}

#[test]
fn retry_after_restart_only_transfers_rechecked_files_and_clears_manifest() {
    let (dir, ctx, mut app) = make();
    let src = dir.0.join("重试 源");
    let dst = dir.0.join("重试 目标");
    fs::create_dir_all(src.join("子目录")).unwrap();
    let file = "子目录/正在修改.txt";
    fs::write(src.join(file), b"first").unwrap();
    fs::write(src.join("good.txt"), b"good").unwrap();
    app.edit().source = End::local(src.display().to_string());
    app.edit().target = End::local(dst.display().to_string());
    app.preview();
    wait(&mut app, &ctx);
    fs::write(src.join(file), b"changed-after-preview").unwrap();
    app.confirm();
    wait(&mut app, &ctx);
    assert!(app.page == Page::Issues);
    assert_eq!(app.pending.get(app.job()).unwrap(), [file]);
    assert_eq!(fs::read(dst.join("good.txt")).unwrap(), b"good");
    assert!(!dst.join(file).exists());
    let data = app.dir.clone();
    drop(app);
    fs::write(src.join("new.txt"), b"unrelated").unwrap();
    let mut app = App::new(&ctx, data.clone(), vec![], None);
    app.page = Page::Issues;
    test_frame(&ctx, &mut app, None, vec![]);
    assert_eq!(app.pending.get(app.job()).unwrap(), [file]);
    app.retry_failed();
    wait(&mut app, &ctx);
    assert!(app.plan.as_ref().unwrap().1.is_retry());
    assert_eq!(app.plan.as_ref().unwrap().1.totals().count, 1);
    assert!(!dst.join(file).exists());
    app.confirm();
    wait(&mut app, &ctx);
    assert_eq!(fs::read(dst.join(file)).unwrap(), b"changed-after-preview");
    assert!(!dst.join("new.txt").exists());
    assert!(app.pending.get(app.job()).is_none());
    assert!(!data.join("retry.dpapi").exists());
}

#[test]
fn cancelling_an_active_retry_preserves_previous_files() {
    let (dir, ctx, mut app) = make();
    let src = dir.0.join("源");
    let dst = dir.0.join("目标");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("one.txt"), b"one").unwrap();
    app.edit().source = End::local(src.display().to_string());
    app.edit().target = End::local(dst.display().to_string());
    let job = app.job().clone();
    app.update_retry_files(&job, Some(vec!["one.txt".into(), "two.txt".into()]));
    app.retry_failed();
    wait(&mut app, &ctx);
    app.confirm();
    app.queue_tick();
    app.queue.cancel_all();
    wait(&mut app, &ctx);
    assert_eq!(
        crate::retry::Pending::load(&app.dir).get(&job).unwrap(),
        ["one.txt", "two.txt"]
    );
}

#[test]
fn incomplete_retry_list_never_reuses_old_candidates() {
    let (_dir, _ctx, mut app) = make();
    let job = app.job().clone();
    app.update_retry_files(&job, Some(vec!["old.txt".into()]));
    assert!(app.dir.join("retry.dpapi").exists());
    app.update_retry_files(&job, None);
    assert!(app.pending.get(&job).is_none());
    assert!(!app.dir.join("retry.dpapi").exists());
    assert!(app.issues.iter().any(|e| e.contains("完整预览")));
}

#[test]
fn execute_toolbar_is_enabled_without_preview_and_blocked_for_queued_task() {
    let (_dir, _ctx, mut app) = make();
    assert!(!app.can_start());
    app.edit().source.path = r"C:\资料".into();
    app.edit().target.path = r"D:\备份".into();
    assert!(app.can_start());
    assert!(app.plan.is_none());

    let job = app.job().clone();
    app.queue.push(job, None).unwrap();
    assert!(!app.can_start());
}

#[test]
fn execute_without_preview_replaces_without_dialog_and_keeps_old_version() {
    let (dir, ctx, mut app) = make();
    let src = dir.0.join("直接替换源");
    let dst = dir.0.join("直接替换目标");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("资料.txt"), b"new-version-expanded").unwrap();
    fs::write(dst.join("资料.txt"), b"old-version").unwrap();
    app.edit().source = End::local(src.display().to_string());
    app.edit().target = End::local(dst.display().to_string());

    app.confirm();
    wait(&mut app, &ctx);
    assert!(matches!(app.dialog, Dialog::None));
    assert_eq!(
        fs::read(dst.join("资料.txt")).unwrap(),
        b"new-version-expanded"
    );
    assert!(dst.join(".FileFlowTrash").exists());
}
#[test]
fn preview_then_execute_runs_current_changes_without_dialog_or_extra_files() {
    let (dir, ctx, mut app) = make();
    let src = dir.0.join("源");
    let dst = dir.0.join("目标");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("doc.pur"), b"new-version").unwrap();
    fs::write(dst.join("doc.pur"), b"old").unwrap();
    app.edit().source = End::local(src.display().to_string());
    app.edit().target = End::local(dst.display().to_string());
    app.preview();
    wait(&mut app, &ctx);
    fs::write(src.join("later.txt"), b"unrelated").unwrap();
    app.confirm();
    assert!(app.dialog == Dialog::None && app.work.is_none() && !app.queue.empty());
    wait(&mut app, &ctx);
    assert_eq!(fs::read(dst.join("doc.pur")).unwrap(), b"new-version");
    assert!(!dst.join("later.txt").exists());
    assert!(app.dialog == Dialog::None);
}

#[test]
fn old_preview_is_not_bound_to_new_input() {
    let (dir, ctx, mut app) = make();
    let src = dir.0.join("src");
    fs::create_dir(&src).unwrap();
    app.edit().source = End::local(src.display().to_string());
    app.edit().target = End::local(dir.0.join("dest").display().to_string());
    app.preview();
    app.edit().source.path.clear();
    wait(&mut app, &ctx);
    assert!(app.plan.is_none());
}
#[test]
fn worker_drop_cancels_while_paused() {
    let work: Work<()> = Work::spawn("cancel", |c| {
        c.pause(true);
        c.check().map_err(err)
    });
    let start = Instant::now();
    drop(work);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn drive_draft_stays_local_and_rejects_recursive_paths() {
    let (dir, ctx, mut app) = make();
    app.edit().source = End::local(dir.0.join("源").display().to_string());
    app.edit().target = End::local(r"V:\备份".into());
    let saved = app.job().clone();
    app.modify(wizard::DRIVE);
    app.edit().virtual_drive = Some(crate::virtual_drive::Mapping {
        enabled: true,
        source: true,
        letter: 'V',
    });
    test_frame(&ctx, &mut app, None, vec![]);
    app.finish_wizard(false);
    assert!(app.error && app.status.contains("原始路径"));
    assert_eq!(app.wizard.as_ref().unwrap().step, wizard::DRIVE);
    assert_eq!(app.settings.jobs[0], saved);
    assert!(!app.dir.join("settings.json").exists());
    app.cancel_wizard();
    assert_eq!(app.job(), &saved);
}

#[test]
fn wizard_ribbon_navigation_cancel_and_multiselect_filters() {
    let (dir, ctx, mut app) = make();
    let mut run = |events: Vec<egui::Event>| {
        let input = egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280., 800.),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            app.chrome(ctx);
            if app.wizard.is_some() {
                app.wizard_ui(ctx)
            }
        });
    };
    run(vec![]);
    run(vec![]);
    let pos = egui::pos2(51., 65.);
    run(vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        run(vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }]);
    }
    assert!(app.wizard.is_some());
    let src = dir.0.join("资料");
    fs::create_dir_all(src.join("素材")).unwrap();
    fs::create_dir(src.join("排除")).unwrap();
    for file in [
        "说明.txt",
        "排除/说明.txt",
        "素材/a.png",
        "素材/b.tmp",
        "略过.exe",
    ] {
        fs::write(src.join(file), b"x").unwrap();
    }
    for step in 0..wizard::STEPS.len() {
        app.wizard.as_mut().unwrap().step = step;
        test_frame(&ctx, &mut app, None, vec![]);
    }
    app.edit().source = End::local(src.display().to_string());
    app.edit().target = End::local(dir.0.join("备份").display().to_string());
    app.edit().include = "./说明.txt\n./素材/**".into();
    app.edit().exclude = "*.tmp".into();
    app.finish_wizard(true);
    wait(&mut app, &ctx);
    assert!(!app.error, "{}", app.status);
    assert_eq!(app.plan.as_ref().unwrap().1.totals().count, 2);
    app.modify(3);
    app.edit().root_only = true;
    app.finish_wizard(true);
    wait(&mut app, &ctx);
    assert_eq!(app.plan.as_ref().unwrap().1.totals().count, 1);
    let j = app.job().clone();
    app.modify(1);
    app.edit().source.path.clear();
    app.cancel_wizard();
    assert_eq!(app.job(), &j);
    app.quick(true);
    assert!(app.wizard.is_none());
    assert!(app.accounts.provider.is_none());
    assert!(app.dialog == Dialog::Connections);
}

#[test]
fn cloud_chooser_preserves_draft_and_assigns_only_the_requested_side() {
    let (_dir, ctx, mut app) = make();
    let original = app.job().clone();
    app.quick(true);
    assert!(app.accounts.provider.is_none());
    assert!(app.accounts.purpose == Purpose::Quick { upload: true });
    assert!(app.wizard.is_none());
    test_frame(&ctx, &mut app, None, vec![]);
    for (key, _) in bridge::Form::services() {
        app.select_provider(key);
        assert_eq!(app.accounts.other.kind(), key);
        assert!(!app.accounts.other.name.is_empty());
        test_frame(&ctx, &mut app, None, vec![]);
    }
    app.select_provider("baidu");
    app.accounts.cloud.client_secret = "example".into();
    app.accounts.code = "example".into();
    app.select_provider("onedrive");
    assert!(app.accounts.code.is_empty() && app.accounts.cloud.client_secret.is_empty());
    app.close_dialog();
    assert_eq!(app.job(), &original);
    app.quick(false);
    app.select_provider("drive");
    app.remote_added("团队盘".into(), "Google 云端硬盘");
    assert_eq!(app.job().source.kind, Kind::Remote);
    assert_eq!(app.job().source.path, "团队盘:");
    assert_eq!(app.job().target, End::default());
    app.edit().source.path.push_str("资料/图标");
    let original_source = app.job().source.clone();
    app.pick_connection(true);
    app.use_connection(End {
        kind: Kind::Remote,
        path: "团队盘:".into(),
        file: false,
    });
    assert_eq!(app.job().source, original_source);
    app.pick_connection(false);
    app.select_provider("dropbox");
    app.remote_added("Dropbox".into(), "Dropbox");
    assert_eq!(app.job().source, original_source);
    assert_eq!(app.job().target.path, "Dropbox:");
    app.cancel_wizard();
    app.quick(true);
    app.select_provider("baidu");
    app.baidu_connected("个人备份".into());
    assert_eq!(app.job().target.kind, Kind::Baidu);
    assert_eq!(app.job().target.path, "/apps/个人备份/FileFlow");
    assert_eq!(app.accounts.count(), 3);
    app.cancel_wizard();
    app.connections();
    app.select_provider("dropbox");
    assert_eq!(app.accounts.other.name, "Dropbox-2");
    app.close_dialog();
    assert_eq!(app.job(), &original);
}

#[test]
fn cloud_chooser_reads_existing_encrypted_remote_and_tests_browsing() {
    let (dir, ctx, mut app) = make();
    let _server = bridge::engine_fixture(&dir.0);
    app.quick(false);
    wait(&mut app, &ctx);
    assert!(!app.error, "{}", app.status);
    assert!(app.accounts.loaded);
    assert!(app
        .accounts
        .names
        .iter()
        .any(|(_, k)| *k == "WebDAV / Nextcloud"));
    test_frame(&ctx, &mut app, None, vec![]);
    let (name, _) = app.accounts.names.first().unwrap().clone();
    app.use_connection(End {
        kind: Kind::Remote,
        path: format!("{name}:"),
        file: false,
    });
    app.open_picker(true, false);
    wait(&mut app, &ctx);
    assert!(!app.error, "{}", app.status);
    assert!(app.dialog == Dialog::Browse);
    assert!(app.folder.items.iter().any(|(n, d, _)| n == "数据" && *d));
}

#[cfg(windows)]
#[test]
fn active_queue_can_open_a_second_task_and_cancel() {
    use std::os::windows::fs::OpenOptionsExt;
    let (dir, ctx, mut app) = make();
    let src = dir.0.join("上传资料");
    fs::create_dir_all(&src).unwrap();
    let file = src.join("文档.docx");
    fs::write(&file, b"locked").unwrap();
    let _held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(file)
        .unwrap();
    app.edit().source = End::local(src.display().to_string());
    app.edit().target = End::local(dir.0.join("另一个盘").display().to_string());
    app.preview();
    wait(&mut app, &ctx);
    app.confirm();
    assert!(
        app.queue.entries[0].work.is_some(),
        "manual execution should start without an extra frame"
    );
    app.tick(&ctx);
    assert!(app.page == Page::Transfers);
    assert_eq!(app.queue.entries.len(), 1);
    let start = Instant::now();
    while app.queue.entries[0].ctrl().unwrap().pending() == 0 {
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(10));
    }
    test_frame(&ctx, &mut app, None, vec![]);
    test_frame(
        &ctx,
        &mut app,
        Some((egui::Modifiers::CTRL, Key::N)),
        vec![],
    );
    assert!(app.wizard.is_some());
    app.cancel_wizard();
    app.queue.pause_all(true);
    test_frame(&ctx, &mut app, None, vec![]);
    assert_eq!(app.queue.entries[0].state(), "已暂停");
    app.queue.cancel_all();
    wait(&mut app, &ctx);
    assert!(app.queue.empty());
    assert!(!dir.0.join("另一个盘/文档.docx").exists());
}

#[test]
fn baidu_saved_account_reuse_keeps_existing_tasks_and_draft_paths() {
    let (_dir, ctx, mut app) = make();
    let mut vault = Vault::default();
    vault.account = 42;
    vault.baidu = Some(baidu::Credentials {
        app_name: "测试备份".into(),
        client_id: "offline-key".into(),
        client_secret: "offline-placeholder".into(),
        access_token: "offline-token".into(),
        ..Default::default()
    });
    vault.save(&app.dir).unwrap();
    let original = Job {
        name: "上传到 百度网盘  ·  测试备份".into(),
        source: End::local(r"D:\资料".into()),
        target: End {
            kind: Kind::Baidu,
            path: "/apps/测试备份/FileFlow/已有".into(),
            file: false,
        },
        ..Job::default()
    };
    app.settings.jobs[0] = original.clone();
    app.quick(true);
    app.select_provider("baidu");
    assert!(app.work.is_none() && app.dialog == Dialog::None);
    assert_eq!(app.job().target.path, "/apps/测试备份/FileFlow-2");
    assert!(app.accounts.cloud.client_secret.is_empty());
    assert!(app.accounts.cloud.access_token.is_empty());
    app.cancel_wizard();
    app.quick(false);
    app.select_provider("baidu");
    assert_eq!(app.job().source.path, "/apps/测试备份");
    app.edit().source.file = true;
    app.edit().source.path = "/其他目录/资料.txt".into();
    let download = app.job().source.clone();
    app.pick_connection(true);
    app.select_provider("baidu");
    assert_eq!(app.job().source, download);
    app.cancel_wizard();
    app.new_job();
    app.pick_connection(false);
    app.select_provider("baidu");
    assert_eq!(app.job().target.path, "/apps/测试备份/FileFlow-2");
    app.cancel_wizard();
    app.modify(2);
    app.pick_connection(false);
    app.select_provider("baidu");
    assert_eq!(app.job(), &original);
    app.edit().target.path = "/apps/旧名称/资料/一 二".into();
    app.pick_connection(false);
    app.select_provider("baidu");
    test_frame(&ctx, &mut app, None, vec![]);
    assert_eq!(app.job().target.path, "/apps/旧名称/资料/一 二");
    assert_eq!(
        app.baidu_repair(&app.job().target.path).unwrap(),
        "/apps/测试备份/资料/一 二"
    );
    app.finish_wizard(false);
    assert!(app.error && app.wizard.is_some());
    app.cancel_wizard();
    assert_eq!(app.settings.jobs, vec![original]);
    app.connections();
    app.reauthorize_baidu();
    test_frame(&ctx, &mut app, None, vec![]);
    assert_eq!(app.accounts.provider, Some("baidu"));
    assert_eq!(app.accounts.cloud.client_id, "offline-key");
    assert_eq!(app.accounts.baidu_saved_key.as_deref(), Some("offline-key"));
    assert!(app.accounts.cloud.client_secret.is_empty());
    assert!(app.accounts.cloud.access_token.is_empty());
    assert!(app.work.is_none());
}

#[test]
fn baidu_repair_respects_component_boundaries_and_never_suggests_root() {
    let (_dir, _, mut app) = make();
    app.accounts.connected = true;
    app.accounts.app = "备份".into();
    for (old, expected) in [
        ("/apps/备份2/a/b", "/apps/备份/a/b"),
        ("/我的应用数据/旧应用/资料", "/apps/备份/资料"),
        ("/照片/2026", "/apps/备份/照片/2026"),
        ("/apps/旧应用", "/apps/备份/FileFlow"),
        ("/", "/apps/备份/FileFlow"),
    ] {
        assert_eq!(app.baidu_repair(old).as_deref(), Some(expected));
    }
    for path in [
        "/apps/备份",
        "/apps/备份/已选/",
        "/apps/备份/../越界",
        "a//b",
        r"a\b",
    ] {
        assert!(app.baidu_repair(path).is_none());
    }
    app.edit().source = End::local(r"D:\测试".into());
    app.edit().target = End {
        kind: Kind::Baidu,
        path: "/apps/备份".into(),
        file: false,
    };
    app.edit().mode = JobMode::Mirror;
    app.modify(2);
    app.finish_wizard(false);
    assert!(app.wizard.is_none());
    assert_eq!(app.job().target.path, "/apps/备份");
}

#[test]
fn baidu_saved_secret_requires_the_same_app_and_key_and_account_guard() {
    let saved = baidu::Credentials {
        app_name: "测试".into(),
        client_id: "same-key".into(),
        client_secret: "offline-example".into(),
        ..Default::default()
    };
    let mut form = baidu::Credentials {
        app_name: saved.app_name.clone(),
        client_id: saved.client_id.clone(),
        ..Default::default()
    };
    assert!(dialogs::baidu_secret(&form, None).is_err());
    assert!(dialogs::baidu_secret(&form, Some(&saved)).is_ok_and(|s| s == saved.client_secret));
    form.client_id = "other".into();
    assert!(dialogs::baidu_secret(&form, Some(&saved)).is_err());
    form.client_id = saved.client_id.clone();
    form.app_name = "另一应用".into();
    assert!(dialogs::baidu_secret(&form, Some(&saved)).is_err());
    form.client_secret = "updated".into();
    assert!(dialogs::baidu_secret(&form, Some(&saved)).is_ok_and(|s| s == "updated"));
    let mut vault = Vault::default();
    assert!(dialogs::check_baidu_account(&vault, 0).is_err());
    assert!(dialogs::check_baidu_account(&vault, 42).is_ok());
    vault.account = 42;
    vault.baidu = Some(saved);
    assert!(dialogs::check_baidu_account(&vault, 42).is_ok());
    assert!(dialogs::check_baidu_account(&vault, 123).is_err());
}

#[test]
fn browser_filter_cache_rebuilds_after_directory_invalidation() {
    assert!(browser_filter_cache_stale(
        None, "", false, false, false, false, 0, 3
    ));
    assert!(!browser_filter_cache_stale(
        Some(""),
        "",
        false,
        false,
        false,
        false,
        3,
        3
    ));
    assert!(browser_filter_cache_stale(
        Some(""),
        "",
        false,
        false,
        false,
        false,
        4,
        3
    ));
}
