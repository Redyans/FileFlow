//! Exercise the same endpoints used by manual previews and scheduled jobs.
#[cfg(windows)]
mod desktop;
use crate::{
    core::{format_bytes, format_duration, now_stamp, JobMode},
    engine::{self, Plan},
    store::{End, Job, Kind, Record, Trigger},
    Control,
};
use std::{
    fs,
    path::{Path, PathBuf},
};

struct Case {
    dir: PathBuf,
    data: PathBuf,
    src: PathBuf,
    dst: PathBuf,
    job: Job,
}

impl Case {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "FileFlow 集成 {name}-{}-{}",
            std::process::id(),
            now_stamp()
        ));
        fs::create_dir(&dir).unwrap();
        let data = dir.join("data");
        let src = dir.join("素材 A");
        let dst = dir.join("备份 B");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&src).unwrap();
        let job = Job {
            source: End::local(src.to_str().unwrap().into()),
            target: End::local(dst.to_str().unwrap().into()),
            verify: true,
            exclude: "*.tmp".into(),
            workers: 4,
            ..Default::default()
        };
        Self {
            dir,
            data,
            src,
            dst,
            job,
        }
    }

    fn preview(&self) -> Plan {
        engine::preview(&self.data, &self.job, &Control::default()).unwrap()
    }

    fn run(&self, p: Plan) {
        let t = p.totals();
        assert_eq!(t.conflicts, 0);
        let ctrl = Control::default();
        engine::run(&self.data, &self.job, Some(p), &ctrl)
            .unwrap_or_else(|e| panic!("{e}: {:?}", ctrl.errors()));
        let records = Record::recent(&self.data);
        let row = records.first().unwrap();
        assert_eq!(row.operation_count, t.count as u64);
        assert_eq!(row.completed_count, row.operation_count);
        assert_eq!(row.copied_bytes, t.bytes);
        assert_eq!(row.error_count, 0);
        assert_eq!(row.level, "INFO");
        let text = fs::read_to_string(self.data.join("logs/runs.jsonl")).unwrap();
        assert!(!text.contains("素材 A") && !text.contains("备份 B"));
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn archived(root: &Path, rel: &str, bytes: &[u8]) -> bool {
    fs::read_dir(root.join(".FileFlowTrash"))
        .unwrap()
        .any(|entry| fs::read(entry.unwrap().path().join(rel)).is_ok_and(|v| v == bytes))
}

// Only a tie with explicit deep verification can produce a local two-way conflict.
fn write_equal_time_conflict(case: &Case, name: &str, bytes: &[u8]) {
    let stamp = fs::metadata(case.src.join(name))
        .unwrap()
        .modified()
        .unwrap();
    let path = case.dst.join(name);
    fs::write(&path, bytes).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
}

#[test]
fn engine_backup_full_mirror_and_two_way_records() {
    let mut case = Case::new("模式");
    fs::write(case.src.join("资产 1.bin"), b"before").unwrap();
    fs::write(case.src.join("ignore.tmp"), b"skip").unwrap();
    let p = case.preview();
    assert_eq!(p.totals().count, 1);
    assert_eq!(p.row(0).1, "资产 1.bin");
    assert!(!case.dst.exists());
    case.run(p);
    assert_eq!(case.preview().totals().count, 0);
    assert!(!case.dst.join("ignore.tmp").exists());
    case.job.mode = JobMode::Full;
    let p = case.preview();
    assert_eq!(p.totals().replaced, 1);
    case.run(p);
    assert!(archived(&case.dst, "资产 1.bin", b"before"));
    case.job.mode = JobMode::Mirror;
    fs::write(case.dst.join("remove"), b"extra").unwrap();
    fs::write(case.dst.join("ignore.tmp"), b"keep").unwrap();
    fs::write(case.src.join("added"), b"new").unwrap();
    let p = case.preview();
    assert_eq!(p.totals().isolated, 1);
    assert_eq!(p.totals().count, 2);
    assert_eq!(p.totals().bytes, 3);
    case.run(p);
    assert!(archived(&case.dst, "remove", b"extra"));
    assert_eq!(fs::read(case.dst.join("ignore.tmp")).unwrap(), b"keep");
    case.job.mode = JobMode::TwoWay;
    write_equal_time_conflict(&case, "added", b"modified");
    fs::write(case.dst.join("other"), b"sibling").unwrap();
    let mut p = case.preview();
    assert_eq!(p.totals().count, 1);
    assert_eq!(p.totals().conflicts, 1);
    assert_eq!(p.conflict(0), "added");
    p.resolve(0, false);
    assert_eq!(p.totals().count, 2);
    assert_eq!(p.totals().replaced, 1);
    assert_eq!(p.totals().bytes, 15);
    case.run(p);
    assert_eq!(fs::read(case.src.join("added")).unwrap(), b"modified");
    assert!(archived(&case.src, "added", b"new"));
    assert_eq!(fs::read(case.src.join("other")).unwrap(), b"sibling");
    assert_eq!(case.preview().totals().count, 0);
}

#[test]
fn automation_requires_current_approval_and_protects_overwrites_and_conflicts() {
    let mut case = Case::new("计划");
    case.job.trigger = Trigger::Startup;
    fs::write(case.src.join("sample"), b"one").unwrap();
    let run = |job: &Job| engine::run(&case.data, job, None, &Control::default());
    assert!(run(&case.job).is_err());
    assert!(!case.dst.exists());
    case.job.approved = case.job.signature();
    run(&case.job).unwrap();
    fs::write(case.src.join("sample"), b"new").unwrap();
    assert!(run(&case.job).is_err());
    assert_eq!(fs::read(case.dst.join("sample")).unwrap(), b"one");
    case.job.auto_replace = true;
    assert!(!case.job.armed());
    case.job.approved = case.job.signature();
    run(&case.job).unwrap();
    assert_eq!(fs::read(case.dst.join("sample")).unwrap(), b"new");
    write_equal_time_conflict(&case, "sample", b"conflicting");
    case.job.mode = JobMode::TwoWay;
    case.job.approved = case.job.signature();
    assert!(run(&case.job).is_err());
    assert_eq!(fs::read(case.dst.join("sample")).unwrap(), b"conflicting");
    assert_eq!(fs::read(case.src.join("sample")).unwrap(), b"new");
}

#[test]
fn two_way_preview_direct_and_scheduled_jobs_agree_on_mtime() {
    use std::time::{Duration, UNIX_EPOCH};
    let mut case = Case::new("时间优先");
    case.job.mode = JobMode::TwoWay;
    case.job.verify = false;
    fs::create_dir(&case.dst).unwrap();
    let put = |root: &Path, name: &str, contents: &[u8], seconds: u64| {
        let path = root.join(name);
        fs::write(&path, contents).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds))
            .unwrap();
    };
    put(&case.src, "tie", b"short", 2);
    put(&case.dst, "tie", b"longer", 2);
    put(&case.src, "update", b"old", 1);
    put(&case.dst, "update", b"x", 2);
    let preview = case.preview();
    let ctrl = Control::default();
    ctrl.enable_preview();
    let direct = engine::preview_for_direct_execution(&case.data, &case.job, &ctrl, true).unwrap();
    assert_eq!(preview.totals().count, 1);
    assert_eq!(direct.totals().count, 1);
    assert_eq!(direct.totals().replaced, 1);
    assert_eq!(direct.row(0), preview.row(0));
    assert_eq!(direct.row(0).1, "update");
    assert_eq!(direct.row(0).2, 1);
    let details = ctrl.take_details();
    assert_eq!(details.counts.same, 1);
    assert!(details.rows.is_empty());
    case.run(direct);
    assert!(archived(&case.src, "update", b"old"));
    assert_eq!(fs::read(case.src.join("update")).unwrap(), b"x");

    put(&case.src, "update", b"new", 3);
    case.job.trigger = Trigger::Minutes;
    case.job.approved = case.job.signature();
    let run = |job: &Job| engine::run(&case.data, job, None, &Control::default());
    assert!(run(&case.job).is_err());
    assert_eq!(fs::read(case.dst.join("update")).unwrap(), b"x");
    case.job.auto_replace = true;
    case.job.approved = case.job.signature();
    run(&case.job).unwrap();
    assert_eq!(fs::read(case.dst.join("update")).unwrap(), b"new");
    assert!(archived(&case.dst, "update", b"x"));
    assert_eq!(fs::read(case.src.join("tie")).unwrap(), b"short");
    assert_eq!(fs::read(case.dst.join("tie")).unwrap(), b"longer");
    let after = case.preview().totals();
    assert_eq!((after.count, after.conflicts), (0, 0));
}

#[test]
fn watch_partial_plan_requires_approval_and_never_isolates_other_files() {
    let mut case = Case::new("实时增量保护");
    case.job.trigger = Trigger::Watch;
    case.job.mode = JobMode::Mirror;
    fs::write(case.src.join("x"), b"new").unwrap();
    fs::create_dir(&case.dst).unwrap();
    fs::write(case.dst.join("x"), b"old").unwrap();
    fs::write(case.dst.join("other"), b"keep").unwrap();
    let run = |job: &Job| {
        engine::run_with_changes(
            &case.data,
            job,
            None,
            &Control::default(),
            Some(&[PathBuf::from("x")]),
        )
    };
    assert!(run(&case.job).is_err());
    case.job.approved = case.job.signature();
    assert!(run(&case.job).is_err());
    assert_eq!(fs::read(case.dst.join("x")).unwrap(), b"old");
    case.job.auto_replace = true;
    assert!(run(&case.job).is_err());
    case.job.approved = case.job.signature();
    assert!(run(&case.job).unwrap().starts_with("实时增量"));
    assert_eq!(fs::read(case.dst.join("x")).unwrap(), b"new");
    assert!(archived(&case.dst, "x", b"old"));
    assert_eq!(fs::read(case.dst.join("other")).unwrap(), b"keep");
    fs::remove_file(case.src.join("x")).unwrap();
    assert!(run(&case.job).is_err());
    assert_eq!(fs::read(case.dst.join("x")).unwrap(), b"new");
}

#[test]
fn refuses_internal_data_as_endpoint_and_invalid_cloud_combinations() {
    let mut case = Case::new("保护");
    let invalid = |job: &Job| assert!(engine::validate(&case.data, job).is_err());
    let saved = case.job.target.clone();
    case.job.target = End::local(case.data.join("logs").to_str().unwrap().into());
    invalid(&case.job);
    case.job.target = End::local(case.dir.to_str().unwrap().into());
    invalid(&case.job);
    case.job.target = saved;
    case.job.target.file = true;
    invalid(&case.job);
    case.job.source = End {
        kind: Kind::Baidu,
        path: "/文件".into(),
        file: false,
    };
    case.job.target = End {
        kind: Kind::Remote,
        path: "连接:文件".into(),
        file: false,
    };
    invalid(&case.job);
    case.job.target = End::local(case.dst.to_str().unwrap().into());
    let ctrl = Control::default();
    assert!(engine::preview(&case.data, &case.job, &ctrl).is_err());
    assert!(!case.dst.exists());
}

#[test]
fn display_units_and_durations_have_safe_bounds() {
    assert_eq!(format_bytes(0), "0 B");
    assert_eq!(format_bytes(1023), "1023 B");
    assert_eq!(format_bytes(1024), "1.0 KiB");
    assert_eq!(format_bytes(1536 * 1024), "1.5 MiB");
    assert_eq!(format_bytes(1024 * 1024 * 1024), "1.0 GiB");
    for n in [f64::NAN, f64::INFINITY, -1.0, 0.0] {
        assert_eq!(format_duration(n), "—");
    }
    assert_eq!(format_duration(60.0), "1 分 0 秒");
    assert_eq!(format_duration(3660.0), "1 小时 1 分");
}

#[test]
fn webdav_loopback_engine_round_trip_and_stale_plan() {
    let mut case = Case::new("WebDAV");
    let _server = crate::bridge::engine_fixture(&case.dir);
    let remote = case.dir.join("网盘/数据");
    let name = "模型 01.bin";
    let payload: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(case.src.join(name), &payload).unwrap();
    case.job.target = End {
        kind: Kind::Remote,
        path: "演示云:数据".into(),
        file: false,
    };
    let p = case.preview();
    assert_eq!(p.totals().count, 1);
    assert_eq!(p.totals().bytes, payload.len() as u64);
    assert!(!remote.join(name).exists());
    case.run(p);
    assert!(fs::read(remote.join(name)).unwrap() == payload);
    assert_eq!(case.preview().totals().count, 0);
    case.job.source = case.job.target.clone();
    case.job.target = End::local(case.dst.to_str().unwrap().into());
    let p = case.preview();
    assert_eq!(p.totals().count, 1);
    case.run(p);
    assert!(fs::read(case.dst.join(name)).unwrap() == payload);
    fs::write(remote.join(name), b"new").unwrap();
    let stale = case.preview();
    fs::write(case.dst.join(name), b"keep").unwrap();
    assert!(engine::run(&case.data, &case.job, Some(stale), &Control::default()).is_err());
    assert_eq!(fs::read(case.dst.join(name)).unwrap(), b"keep");
}

#[test]
fn legacy_settings_keep_the_chosen_copy_direction() {
    let case = Case::new("配置迁移");
    for (name, expected) in [
        ("twoway", JobMode::TwoWay),
        ("TwoWay", JobMode::TwoWay),
        ("two_way", JobMode::TwoWay),
        ("Mirror", JobMode::Mirror),
        ("mirror", JobMode::Mirror),
        ("backup", JobMode::Backup),
    ] {
        let config = serde_json::json!({
            "schema_version":1,
            "source":case.job.source.path,
            "target":case.job.target.path,
            "mode":name,
            "workers":6,
            "exclude_patterns":"*.tmp"
        });
        fs::write(case.data.join("settings.json"), config.to_string()).unwrap();
        let (settings, warning) = crate::store::load(&case.data);
        assert!(warning.is_empty(), "{warning}");
        let job = &settings.jobs[0];
        assert_eq!(job.mode, expected, "legacy token {name}");
        assert_eq!(job.source.path, case.job.source.path);
        assert_eq!(job.target.path, case.job.target.path);
        assert_eq!(job.workers(), 6);
        assert_eq!(job.exclude, "*.tmp");
        assert!(!job.armed());
    }
}

#[test]
fn empty_source_does_no_work_and_never_empties_a_mirror() {
    let mut case = Case::new("空目录");
    let empty = case.preview();
    assert_eq!(empty.totals().count, 0);
    case.run(empty);
    fs::create_dir_all(&case.dst).unwrap();
    fs::write(case.dst.join("保留"), b"preserve").unwrap();
    case.job.mode = JobMode::Mirror;
    assert!(engine::preview(&case.data, &case.job, &Control::default()).is_err());
    assert_eq!(fs::read(case.dst.join("保留")).unwrap(), b"preserve");
}

#[test]
fn damaged_settings_are_preserved_before_defaults_can_be_saved() {
    use crate::store::{load, save, Settings};
    let case = Case::new("配置损坏");
    let path = case.data.join("settings.json");
    let broken = b"{\"schema_version\":2,\"jobs\":[";
    fs::write(&path, broken).unwrap();
    assert!(save(&case.data, &Settings::default()).is_err());
    assert_eq!(fs::read(&path).unwrap(), broken);
    let (mut settings, warning) = load(&case.data);
    assert!(!warning.is_empty());
    assert_eq!(settings.jobs, vec![Job::default()]);
    assert!(!path.exists());
    let saved = fs::read_dir(&case.data)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(saved
        .file_name()
        .unwrap()
        .to_string_lossy()
        .ends_with(".invalid.json"));
    assert_eq!(fs::read(&saved).unwrap(), broken);
    settings.jobs = vec![case.job.clone()];
    save(&case.data, &settings).unwrap();
    let (restored, warning) = load(&case.data);
    assert!(warning.is_empty());
    assert_eq!(restored.jobs, settings.jobs);
    assert_eq!(fs::read(saved).unwrap(), broken);
}

#[test]
fn rotated_record_excludes_private_names_and_errors() {
    let mut case = Case::new("日志");
    case.job.name = "保密名称".into();
    let log_dir = case.data.join("logs");
    fs::create_dir(&log_dir).unwrap();
    let log = log_dir.join("runs.jsonl");
    let prev = log_dir.join("runs.previous.jsonl");
    fs::write(&prev, b"old").unwrap();
    let limit = 4 * 1024 * 1024;
    fs::File::create(&log).unwrap().set_len(limit).unwrap();
    let ctrl = Control::default();
    ctrl.fail("token=private-placeholder, error=保密文件".into());
    let record = Record::new(
        &case.job,
        &ctrl,
        1,
        std::time::Instant::now(),
        "失败",
        false,
    );
    record.log(&case.data).unwrap();
    assert_eq!(fs::metadata(&prev).unwrap().len(), limit);
    let text = fs::read_to_string(&log).unwrap();
    assert_eq!(text.lines().count(), 1);
    for marker in [
        "素材 A",
        "备份 B",
        "保密名称",
        "保密文件",
        "private-placeholder",
        "token=",
    ] {
        assert!(!text.contains(marker));
    }
    let recent = Record::recent(&case.data);
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].level, "WARN");
    assert_eq!(recent[0].error_count, 1);
    assert_eq!(recent[0].job, case.job.signature()[..8]);
}

#[cfg(windows)]
#[test]
fn blocked_portable_configuration_path_uses_private_local_appdata() {
    use std::{os::windows::process::CommandExt, process::Command};
    const PROBE: &str = "fileflow-test-config-probe.exe";
    let exe = std::env::current_exe().unwrap();
    if exe.file_name().unwrap() == PROBE {
        let dir = crate::store::location().unwrap();
        let wanted = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap()).join("FileFlow");
        assert_eq!(dir, wanted);
        crate::store::save(&dir, &crate::store::Settings::default()).unwrap();
        return;
    }
    let case = Case::new("后备配置目录");
    let portable = case.dir.join("便携 程序");
    let profile = case.dir.join("独立 用户目录");
    fs::create_dir(&portable).unwrap();
    let child = portable.join(PROBE);
    fs::copy(exe, &child).unwrap();
    // A read-only file blocks the usual directory without changing any system
    // ACLs. The child alone receives the private profile directory.
    let blocker = portable.join("data");
    fs::write(&blocker, b"private").unwrap();
    let permissions = fs::metadata(&blocker).unwrap().permissions();
    let mut read_only = permissions.clone();
    read_only.set_readonly(true);
    fs::set_permissions(&blocker, read_only).unwrap();
    let result = Command::new(child)
        .creation_flags(0x08000000)
        .env("LOCALAPPDATA", &profile)
        .args([
            "--exact",
            "tests_integration::blocked_portable_configuration_path_uses_private_local_appdata",
            "--nocapture",
        ])
        .output();
    fs::set_permissions(&blocker, permissions).unwrap();
    let output = result.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(profile.join("FileFlow/settings.json").is_file());
    assert_eq!(fs::read(&blocker).unwrap(), b"private");
}

#[cfg(windows)]
fn exclusive(path: &Path) -> fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(path)
        .unwrap()
}
fn until(mut f: impl FnMut() -> bool) {
    let t = std::time::Instant::now();
    while !f() {
        assert!(t.elapsed().as_secs() < 20, "等待超时");
        std::thread::sleep(std::time::Duration::from_millis(10))
    }
}
#[test]
fn queue_retries_only_the_stale_file_without_arming_the_schedule() {
    let mut case = Case::new("重试限于失败项");
    case.job.trigger = Trigger::Minutes;
    case.job.retries = 0;
    let changed = case.src.join("改动.bin");
    fs::write(&changed, b"before").unwrap();
    fs::write(case.src.join("完成.bin"), b"keep").unwrap();
    let full = case.preview();
    fs::write(&changed, b"after").unwrap();

    let run = |plan| {
        let mut queue = crate::queue::Queue::default();
        queue.push(case.job.clone(), Some(plan)).unwrap();
        let mut result = None;
        until(|| {
            result = queue
                .tick(&case.data, std::slice::from_ref(&case.job))
                .pop();
            result.is_some()
        });
        result.unwrap()
    };
    let failed = run(full);
    assert!(failed.result.is_err());
    assert!(!failed.retry && !failed.cancelled && failed.approved.is_none());
    assert!(failed.failed_paths_complete);
    assert_eq!(failed.failed_paths, ["改动.bin"]);
    assert!(failed.issues.iter().any(|e| e.contains("改动.bin")));
    assert_eq!(fs::read(case.dst.join("完成.bin")).unwrap(), b"keep");
    fs::write(case.src.join("完成.bin"), b"later").unwrap();

    let retry = engine::preview_retry(
        &case.data,
        &case.job,
        &failed.failed_paths,
        &Control::default(),
    )
    .unwrap();
    assert_eq!(retry.totals().count, 1);
    let done = run(retry);
    done.result.unwrap();
    assert!(done.retry && done.approved.is_none());
    assert!(done.failed_paths.is_empty());
    assert_eq!(fs::read(case.dst.join("改动.bin")).unwrap(), b"after");
    assert_eq!(fs::read(case.dst.join("完成.bin")).unwrap(), b"keep");
}
#[cfg(windows)]
#[test]
fn deferred_lock_finishes_other_files_before_retry() {
    let mut case = Case::new("补传");
    case.job.workers = 1;
    case.job.retries = 1;
    let p = case.src.join("a.bin");
    fs::write(&p, b"locked").unwrap();
    fs::write(case.src.join("b.bin"), b"ready").unwrap();
    let locked = exclusive(&p);
    let plan = case.preview();
    let ctrl = Control::default();
    std::thread::scope(|s| {
        let h = s.spawn(|| engine::run(&case.data, &case.job, Some(plan), &ctrl));
        until(|| ctrl.pending() == 1 && ctrl.progress().0 == 1);
        assert!(case.dst.join("b.bin").exists() && !case.dst.join("a.bin").exists());
        drop(locked);
        h.join().unwrap().unwrap();
    });
    assert_eq!(fs::read(case.dst.join("a.bin")).unwrap(), b"locked");
    assert_eq!(ctrl.progress(), (2, 11, 0, 0));
}
#[cfg(windows)]
#[test]
fn mirror_keeps_extra_files_if_target_stays_locked() {
    let mut case = Case::new("占用镜像");
    case.job.mode = JobMode::Mirror;
    case.job.verify = false;
    case.job.retries = 0;
    fs::create_dir_all(&case.dst).unwrap();
    fs::write(case.dst.join("extra"), b"keep").unwrap();
    fs::write(case.dst.join("replace"), b"old").unwrap();
    fs::write(case.src.join("replace"), b"new bytes").unwrap();
    let plan = case.preview();
    let held = exclusive(&case.dst.join("replace"));
    let c = Control::default();
    assert!(engine::run(&case.data, &case.job, Some(plan), &c).is_err());
    assert_eq!(c.progress().3, 1);
    drop(held);
    assert_eq!(fs::read(case.dst.join("extra")).unwrap(), b"keep");
    assert_eq!(fs::read(case.dst.join("replace")).unwrap(), b"old");
}
#[cfg(windows)]
#[test]
fn queue_runs_disjoint_jobs_waits_on_overlaps_and_stops() {
    use crate::queue::Queue;
    let mut case = Case::new("队列");
    case.job.verify = false;
    case.job.retries = 8;
    let held = case.src.join("locked");
    fs::write(&held, b"x").unwrap();
    let _locked = exclusive(&held);
    let mut jobs = vec![case.job.clone()];
    for (name, dest) in [
        ("同目录", "备份 B"),
        ("独立任务", "另一目录"),
        ("候选", "独立目标"),
    ] {
        let source = case.dir.join(name);
        fs::create_dir(&source).unwrap();
        fs::write(source.join("payload"), b"test").unwrap();
        jobs.push(Job {
            name: name.into(),
            source: End::local(source.display().to_string()),
            target: End::local(case.dir.join(dest).display().to_string()),
            ..Default::default()
        });
    }
    let mut q = Queue::default();
    let push = |q: &mut Queue, i: usize| {
        let j = jobs[i].clone();
        let plan = engine::preview(&case.data, &j, &Control::default()).unwrap();
        q.push(j, Some(plan)).unwrap();
    };
    push(&mut q, 0);
    q.tick(&case.data, &jobs);
    until(|| q.entries[0].ctrl().unwrap().pending() > 0);
    for i in 1..4 {
        push(&mut q, i)
    }
    q.tick(&case.data, &jobs);
    assert!(q.entries[3].work.is_none());
    q.stop(3);
    until(|| q.entries[1].state() == "等待目录" && case.dir.join("另一目录/payload").exists());
    assert!(!case.dst.join("payload").exists());
    q.stop(0);
    let mut results = vec![];
    until(|| {
        results.extend(q.tick(&case.data, &jobs));
        q.empty()
    });
    assert_eq!(results.iter().filter(|r| r.result.is_ok()).count(), 2);
    assert_eq!(fs::read(case.dst.join("payload")).unwrap(), b"test");
    assert!(!case.dir.join("独立目标").exists());
}
#[cfg(windows)]
#[test]
fn loopback_remote_skips_locked_sources_then_completes() {
    let mut case = Case::new("远端补传");
    let _server = crate::bridge::engine_fixture(&case.dir);
    let a = case.src.join("a");
    fs::write(&a, b"file A").unwrap();
    fs::write(case.src.join("b"), b"file B").unwrap();
    case.job.target = End {
        kind: Kind::Remote,
        path: "演示云:数据".into(),
        file: false,
    };
    case.job.verify = false;
    let remote = case.dir.join("网盘/数据");
    let plan = case.preview();
    let held = exclusive(&a);
    let c = Control::default();
    std::thread::scope(|s| {
        let h = s.spawn(|| engine::run(&case.data, &case.job, Some(plan), &c));
        until(|| (c.pending() > 0 && remote.join("b").exists()) || h.is_finished());
        assert!(!remote.join("a").exists());
        drop(held);
        h.join().unwrap().unwrap();
    });
    assert_eq!(fs::read(remote.join("a")).unwrap(), b"file A");
}

#[test]
fn automatic_mirror_blocks_bulk_isolation_before_copy_and_accepts_explicit_review() {
    let mut case = Case::new("隔离阈值");
    case.job.trigger = Trigger::Minutes;
    case.job.mode = JobMode::Mirror;
    case.job.auto_replace = true;
    case.job.approved = case.job.signature();
    fs::create_dir(&case.dst).unwrap();
    fs::write(case.src.join("new"), b"new").unwrap();
    for i in 0..5 {
        fs::write(case.dst.join(format!("old-{i}")), b"old").unwrap();
    }
    let p = case.preview();
    assert!(p.bulk_isolation(20));
    let failure = engine::run(&case.data, &case.job, None, &Control::default()).unwrap_err();
    assert!(failure.contains("批量隔离保护"));
    assert!(!case.dst.join("new").exists());
    assert!(case.dst.join("old-0").exists());
    assert_eq!(Record::recent(&case.data)[0].result, "批量隔离保护");
    case.run(p);
    assert!(archived(&case.dst, "old-0", b"old"));
    fs::write(case.dst.join("extra"), b"extra").unwrap();
    let p = case.preview();
    assert!(!p.bulk_isolation(20));
    assert!(p.bulk_isolation(1));
    assert!(engine::run_queued(&case.data, &case.job, None, &Control::default(), None, 1).is_err());
    assert!(case.dst.join("extra").exists());
}

#[test]
fn watch_waits_for_closed_writer_and_can_cancel_while_waiting() {
    use std::{io::Write, thread, time::Duration};
    let mut case = Case::new("写入稳定");
    case.job.trigger = Trigger::Watch;
    case.job.approved = case.job.signature();
    let file = case.src.join("x");
    let mut writer = fs::File::create(&file).unwrap();
    writer.write_all(b"first").unwrap();
    let run = |c: &Control| {
        engine::run_with_changes(&case.data, &case.job, None, c, Some(&[PathBuf::from("x")]))
    };
    let ctrl = Control::default();
    thread::scope(|s| {
        let worker = s.spawn(|| run(&ctrl));
        until(|| !ctrl.wait_message().is_empty());
        thread::sleep(Duration::from_millis(220));
        assert!(!case.dst.join("x").exists());
        writer.write_all(b" second").unwrap();
        drop(writer);
        worker.join().unwrap().unwrap();
    });
    assert_eq!(fs::read(case.dst.join("x")).unwrap(), b"first second");
    let _writer = fs::OpenOptions::new().append(true).open(&file).unwrap();
    let ctrl = Control::default();
    thread::scope(|s| {
        let worker = s.spawn(|| run(&ctrl));
        until(|| !ctrl.wait_message().is_empty());
        ctrl.cancel();
        assert!(worker.join().unwrap().is_err());
        assert!(ctrl.wait_message().is_empty());
    });
}

#[test]
fn queue_local_bandwidth_is_shared_and_game_runs_one_job() {
    use crate::{performance::Preset, queue::Queue};
    let case = Case::new("任务限速");
    fs::write(case.src.join("a"), vec![2u8; 256 * 1024]).unwrap();
    fs::write(case.src.join("b"), vec![3u8; 256 * 1024]).unwrap();
    let mut q = Queue::default();
    q.options.policy.preset = Preset::Game;
    q.options.policy.local_mib = 1;
    let mut other = case.job.clone();
    other.target = End::local(case.dir.join("other").display().to_string());
    q.push(case.job.clone(), Some(case.preview())).unwrap();
    let p = engine::preview(&case.data, &other, &Control::default()).unwrap();
    q.push(other.clone(), Some(p)).unwrap();
    let jobs = [case.job.clone(), other];
    let start = std::time::Instant::now();
    q.tick(&case.data, &jobs);
    assert!(q.entries[1].work.is_none());
    q.stop(1);
    until(|| {
        for done in q.tick(&case.data, &jobs) {
            done.result.unwrap();
        }
        q.empty()
    });
    assert!(start.elapsed() >= std::time::Duration::from_millis(460));
    assert_eq!(fs::metadata(case.dst.join("a")).unwrap().len(), 256 * 1024);
    q.pause_all(true);
    q.tick(&case.data, &jobs);
    assert!(q.held());
}

#[test]
fn old_job_approval_and_new_toggles_round_trip() {
    use crate::store::{load, save};
    let mut case = Case::new("旧版计划");
    case.job.trigger = Trigger::Startup;
    case.job.approved = case.job.signature();
    let v = serde_json::json!({"schema_version":2,"chosen":0,"jobs":[case.job]});
    assert!(v["jobs"][0].get("vss").is_none());
    assert!(v["jobs"][0].get("adaptive").is_none());
    fs::write(case.data.join("settings.json"), v.to_string()).unwrap();
    let (mut settings, warn) = load(&case.data);
    assert!(warn.is_empty());
    assert!(settings.jobs[0].armed());
    assert_eq!(settings.schema_version, 4);
    assert!(settings.jobs[0].virtual_drive.is_none());
    settings.jobs[0].virtual_drive = Some(crate::virtual_drive::Mapping {
        enabled: true,
        source: true,
        letter: 'V',
    });
    save(&case.data, &settings).unwrap();
    let (mut settings, warning) = load(&case.data);
    assert!(warning.is_empty());
    assert_eq!(settings.jobs[0].virtual_drive.as_ref().unwrap().letter, 'V');
    settings.jobs[0].virtual_drive.as_mut().unwrap().letter = 'W';
    assert_eq!(settings.jobs[0].approved, case.job.approved);
    assert!(settings.jobs[0].armed());
    settings.jobs[0].adaptive = false;
    settings.jobs[0].vss = true;
    settings.jobs[0].delay_locked = false;
    assert!(!settings.jobs[0].armed());
    save(&case.data, &settings).unwrap();
    assert_eq!(load(&case.data).0.jobs, settings.jobs);
}

#[cfg(windows)]
#[test]
#[ignore = "在当前 Windows 会话临时映射一个空闲盘符，仅供独立验证"]
fn virtual_drive_watch_mirror_round_trip() {
    use crate::{
        platform,
        queue::Queue,
        schedule::Schedule,
        virtual_drive::{Mapping, Session},
    };
    let mut case = Case::new("虚拟盘 实时镜像");
    let drives = platform::drives();
    assert_ne!(drives, 0, "无法确认当前盘符占用情况");
    let letter = (b'I'..=b'Z')
        .rev()
        .find(|&l| drives & (1u32 << (l - b'A')) == 0)
        .expect("找不到空闲的测试盘符");
    let root = PathBuf::from(format!("{}:\\", char::from(letter)));
    case.job.virtual_drive = Some(Mapping {
        enabled: true,
        source: true,
        letter: char::from(letter),
    });
    case.job.mode = JobMode::Mirror;
    case.job.trigger = Trigger::Watch;
    case.job.auto_replace = true;
    let mut session = Session::default();
    let warnings = session.sync(std::slice::from_ref(&case.job));
    assert!(warnings.is_empty(), "{warnings:?}");
    let expected = fs::canonicalize(&case.src).unwrap();
    let verify_root = || assert_eq!(fs::canonicalize(&root).unwrap(), expected);
    verify_root();
    fs::write(root.join("始终保留.txt"), b"keep").unwrap();

    // 通过队列执行人工确认的预览，取回批准结果，避免测试绕过首轮授权。
    let mut queue = Queue::default();
    assert!(!case.job.armed());
    queue.push(case.job.clone(), Some(case.preview())).unwrap();
    until(|| {
        for done in queue.tick(&case.data, std::slice::from_ref(&case.job)) {
            done.result.unwrap();
            case.job = done.approved.expect("手动镜像完成后应启用实时监控");
        }
        queue.empty()
    });
    assert!(case.job.armed());
    let mut scheduler = Schedule::new(vec![case.job.clone()]);
    let mut sync_once = |partial: bool| {
        until(|| {
            if let Some(warning) = scheduler.warning() {
                panic!("监控异常：{warning}");
            }
            if let Some((due, batch)) = scheduler.pop_batch_for(&queue) {
                assert_eq!(due, case.job);
                queue.push_with_batch(due, None, batch).unwrap();
            }
            let completed = queue.tick(&case.data, std::slice::from_ref(&case.job));
            let finished = !completed.is_empty();
            for done in completed {
                let msg = done.result.unwrap();
                assert_eq!(msg.starts_with("实时增量"), partial, "{msg}");
                assert!(done.approved.is_none());
            }
            finished && queue.empty()
        });
    };
    // 先消费监听建立后的补扫，后续每一步必须由新的文件系统通知触发。
    sync_once(false);
    let old = "稿件 中文.txt";
    let new = "改名 后.txt";
    verify_root();
    fs::write(root.join(old), b"version 1").unwrap();
    sync_once(true);
    assert_eq!(fs::read(case.dst.join(old)).unwrap(), b"version 1");
    verify_root();
    fs::write(root.join(old), b"version 2").unwrap();
    sync_once(true);
    assert_eq!(fs::read(case.dst.join(old)).unwrap(), b"version 2");
    assert!(archived(&case.dst, old, b"version 1"));
    verify_root();
    fs::rename(root.join(old), root.join(new)).unwrap();
    sync_once(false);
    assert!(!case.dst.join(old).exists());
    assert_eq!(fs::read(case.dst.join(new)).unwrap(), b"version 2");
    assert!(archived(&case.dst, old, b"version 2"));
    verify_root();
    fs::remove_file(root.join(new)).unwrap();
    sync_once(false);
    assert!(!case.src.join(new).exists());
    assert!(!case.dst.join(new).exists());
    assert!(archived(&case.dst, new, b"version 2"));
    assert_eq!(fs::read(case.dst.join("始终保留.txt")).unwrap(), b"keep");
    drop(scheduler);
    assert!(session.clear().is_empty());
    assert_eq!(platform::drives() & (1u32 << (letter - b'A')), 0);
    assert_eq!(fs::read(case.src.join("始终保留.txt")).unwrap(), b"keep");
}
#[test]
fn queue_hold_stops_dispatch_and_drops_changed_jobs() {
    let mut case = Case::new("全队暂停");
    let mut q = crate::queue::Queue::default();
    fs::write(case.src.join("待复制"), b"data").unwrap();
    q.push(case.job.clone(), Some(case.preview())).unwrap();
    q.pause_all(true);
    q.tick(&case.data, std::slice::from_ref(&case.job));
    assert!(q.entries[0].work.is_none());
    case.job.name.push('2');
    q.pause_all(false);
    assert!(q.tick(&case.data, &[case.job.clone()])[0].result.is_err());
    assert!(q.empty());
    assert!(!case.dst.exists());
}
