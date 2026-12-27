use super::*;
use std::sync::atomic::AtomicU64;
use transfer::retry_operation;

fn build_plan(source: &Path, target: &Path, mode: JobMode) -> io::Result<Plan> {
    build_plan_cancelable(
        source,
        target,
        mode,
        &FilterRules::default(),
        false,
        &Control::default(),
    )
}
fn execute_for_test(_source: &Path, _target: &Path, plan: &Plan) {
    let ctrl = Control::default();
    execute_plan(plan, 3, &ctrl).unwrap_or_else(|e| panic!("{e}: {:?}", ctrl.errors()));
    assert_eq!(ctrl.progress().0 as usize, plan.operations.len());
    assert_eq!(ctrl.progress().1, plan.total_bytes);
}
fn generation(target: &Path) -> PathBuf {
    let mut dirs = fs::read_dir(target.join(TRASH)).unwrap();
    let first = dirs.next().unwrap().unwrap().path();
    assert!(dirs.next().is_none(), "one version directory per job");
    first
}

struct TestDir(PathBuf);
impl TestDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "fileflow-test-{label}-{}-{}",
            std::process::id(),
            now_stamp()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn put(root: &Path, relative: &str, bytes: &[u8]) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = File::create(path).unwrap();
    file.write_all(bytes).unwrap();
}

#[cfg(windows)]
#[test]
fn copy_acl_applies_to_staged_files_and_only_new_directories() {
    let dir = TestDir::new("copy-acl");
    let source = dir.path().join("源");
    let target = dir.path().join("目标");
    put(&source, "资料/新增.txt", b"first");
    put(&source, "资料/替换.txt", b"replacement");
    let ctrl = Control::default();
    assert!(!ctrl.copy_acl());
    ctrl.configure(
        &Default::default(),
        &crate::store::Job {
            copy_acl: true,
            ..Default::default()
        },
    );
    let run = |plan: &Plan| {
        execute_plan(plan, 3, &ctrl).unwrap_or_else(|e| panic!("{e}: {:?}", ctrl.errors()));
    };
    run(&build_plan(&source, &target, JobMode::Backup).unwrap());
    for path in ["", "资料", "资料/新增.txt", "资料/替换.txt"] {
        let (_, expected) = acl::inspect(&source.join(path));
        let (protected, current) = acl::inspect(&target.join(path));
        assert!(protected, "target DACL was not protected for {path}");
        assert_eq!(current, expected, "source ACEs differ for {path}");
    }

    put(&target, "现有/其他.txt", b"existing");
    put(&source, "现有/复制.txt", b"new");
    let previous = acl::inspect(&target.join("现有"));
    put(&source, "资料/替换.txt", b"replacement2");
    run(&build_plan(&source, &target, JobMode::Backup).unwrap());
    assert_eq!(previous, acl::inspect(&target.join("现有")));
    assert!(acl::inspect(&target.join("资料/替换.txt")).0);
    assert_eq!(
        fs::read(target.join("资料/替换.txt")).unwrap(),
        b"replacement2"
    );
    assert_eq!(
        fs::read(generation(&target).join("资料/替换.txt")).unwrap(),
        b"replacement"
    );
}

#[test]
fn preview_reports_filtered_scans_and_one_result_per_pair_without_execution_noise() {
    let dir = TestDir::new("preview-events");
    let a = dir.path().join("源");
    let b = dir.path().join("目标");
    put(&a, "new.txt", b"new");
    put(&a, "skip.tmp", b"temp");
    put(&a, "same.txt", b"same");
    put(&b, "same.txt", b"same");
    put(&b, "old.txt", b"removed");
    put(&b, ".FileFlowTrash/private", b"private");
    let ctrl = Control::default();
    ctrl.enable_preview();
    let plan = build_plan_cancelable(
        &a,
        &b,
        JobMode::Mirror,
        &FilterRules::from_text("", "*.tmp"),
        true,
        &ctrl,
    )
    .unwrap();
    assert_eq!(ctrl.progress().2, 4);
    let rows = ctrl.preview_rows();
    assert_eq!(rows.len(), 8);
    for (stage, name, size, action) in [
        ("扫描源目录", "new.txt", 3, "已扫描"),
        ("扫描源目录", "skip.tmp", 4, "跳过"),
        ("扫描源目录", "same.txt", 4, "已扫描"),
        ("扫描目标目录", "same.txt", 4, "已扫描"),
        ("扫描目标目录", "old.txt", 7, "已扫描"),
        ("比较差异", "new.txt", 3, "复制到目标"),
        ("比较差异", "same.txt", 4, "一致"),
        ("比较差异", "old.txt", 7, "移入隔离区"),
    ] {
        assert!(
            rows.contains(&(stage.into(), name.into(), size, action.into())),
            "{rows:?}"
        );
    }
    execute_plan(&plan, 2, &ctrl).unwrap();
    assert_eq!(ctrl.preview_rows(), rows);
}

#[test]
fn backup_copies_new_files_and_skips_identical_metadata() {
    let base = TestDir::new("backup");
    let source = base.path().join("source");
    let target = base.path().join("target");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&target).unwrap();
    put(&source, "nested/hello.txt", b"hello");
    let first = build_plan(&source, &target, JobMode::Backup).unwrap();
    assert_eq!(first.operations.len(), 1);
    execute_for_test(&source, &target, &first);
    let second = build_plan(&source, &target, JobMode::Backup).unwrap();
    assert!(second.operations.is_empty());
    assert_eq!(second.skipped_files, 1);
}

#[test]
fn retry_plan_rechecks_selected_files_and_skips_missing_sources() {
    let base = TestDir::new("retry-selected");
    let source = base.path().join("source");
    let target = base.path().join("target");
    put(&source, "failed.bin", b"failed");
    put(&source, "untouched.bin", b"untouched");
    put(&target, "untouched.bin", b"old-target");

    let ctrl = Control::default();
    let plan = build_retry_plan(
        &source,
        &target,
        JobMode::Backup,
        &FilterRules::default(),
        false,
        &["failed.bin".into()],
        &ctrl,
    )
    .unwrap();
    assert!(plan.retry);
    assert_eq!(plan.operations.len(), 1);
    assert_eq!(plan.operations[0].relative(), Path::new("failed.bin"));
    execute_plan(&plan, 1, &ctrl).unwrap();
    assert_eq!(fs::read(target.join("failed.bin")).unwrap(), b"failed");
    assert_eq!(
        fs::read(target.join("untouched.bin")).unwrap(),
        b"old-target"
    );

    fs::remove_file(source.join("failed.bin")).unwrap();
    put(&source, "next.bin", b"next");
    let remaining = build_retry_plan(
        &source,
        &target,
        JobMode::Backup,
        &FilterRules::default(),
        false,
        &["failed.bin".into(), "next.bin".into(), "absent.bin".into()],
        &Control::default(),
    )
    .unwrap();
    assert_eq!(remaining.operations.len(), 1);
    assert_eq!(remaining.operations[0].relative(), Path::new("next.bin"));

    let retry_two_way = || {
        build_retry_plan(
            &source,
            &target,
            JobMode::TwoWay,
            &FilterRules::default(),
            false,
            &["failed.bin".into()],
            &Control::default(),
        )
    };
    let reverse = retry_two_way().unwrap();
    assert!(matches!(
        reverse.operations.as_slice(),
        [Operation::CopyBack(_)]
    ));
    fs::remove_file(target.join("failed.bin")).unwrap();
    assert!(retry_two_way().unwrap().operations.is_empty());
}

#[test]
fn backup_copies_when_same_size_target_timestamp_is_newer() {
    let base = TestDir::new("newer-target");
    let source = base.path().join("source");
    let target = base.path().join("target");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&target).unwrap();
    put(&source, "item", b"left");
    put(&target, "item", b"xxxx");
    let file = OpenOptions::new()
        .write(true)
        .open(target.join("item"))
        .unwrap();
    file.set_times(fs::FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(60)))
        .unwrap();
    let plan = build_plan(&source, &target, JobMode::Backup).unwrap();
    assert_eq!(
        plan.operations.len(),
        1,
        "source is authoritative in one-way backup"
    );
    execute_for_test(&source, &target, &plan);
    assert_eq!(fs::read(target.join("item")).unwrap(), b"left");
}

#[test]
fn changed_file_replaces_existing_file_without_partial_output() {
    let base = TestDir::new("replace");
    let source = base.path().join("source");
    let target = base.path().join("target");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&target).unwrap();
    put(&source, "item.bin", b"new-content");
    put(&target, "item.bin", b"old");
    let plan = build_plan(&source, &target, JobMode::Backup).unwrap();
    execute_for_test(&source, &target, &plan);
    assert_eq!(fs::read(target.join("item.bin")).unwrap(), b"new-content");
    assert!(!target.join(PARTS).exists());
    assert_eq!(
        fs::read(generation(&target).join("item.bin")).unwrap(),
        b"old"
    );
}

#[test]
fn mirror_deletes_only_extra_files_and_rejects_overlapping_roots() {
    let base = TestDir::new("mirror");
    let source = base.path().join("source");
    let target = base.path().join("target");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&target).unwrap();
    put(&source, "keep", b"same");
    put(&target, "keep", b"same");
    put(&target, "remove", b"extra");
    let plan = build_plan(&source, &target, JobMode::Mirror).unwrap();
    assert!(plan
        .operations
        .iter()
        .any(|operation| matches!(operation, Operation::Delete(_))));
    execute_for_test(&source, &target, &plan);
    assert!(target.join("keep").exists());
    assert!(!target.join("remove").exists());
    let trash_generation = fs::read_dir(target.join(".FileFlowTrash"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let trash_file = trash_generation.join("remove");
    assert_eq!(fs::read(&trash_file).unwrap(), b"extra");
    let second = build_plan(&source, &target, JobMode::Mirror).unwrap();
    assert!(
        second.operations.is_empty(),
        "quarantined files must not be reprocessed"
    );
    assert_eq!(fs::read(&trash_file).unwrap(), b"extra");
    assert!(build_plan(&source, &source.join("inside"), JobMode::Backup).is_err());
    assert!(build_plan(&source, base.path(), JobMode::Backup).is_err());
}

#[test]
fn copy_preserves_source_timestamp_for_repeatable_incremental_runs() {
    let base = TestDir::new("timestamp");
    let source = base.path().join("source");
    let target = base.path().join("target");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&target).unwrap();
    put(&source, "item", b"payload");
    let plan = build_plan(&source, &target, JobMode::Backup).unwrap();
    execute_for_test(&source, &target, &plan);
    let next = build_plan(&source, &target, JobMode::Backup).unwrap();
    assert!(next.operations.is_empty());
}

#[test]
fn two_way_skips_matching_times_unless_deep_verification_finds_conflicts() {
    let base = TestDir::new("twoway");
    let source = base.path().join("source");
    let target = base.path().join("target");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&target).unwrap();
    put(&source, "from-source", b"left");
    put(&target, "from-target", b"right");
    put(&source, "conflict", b"aaaa");
    put(&target, "conflict", b"bbbb");
    put(&source, "different-size", b"longer");
    put(&target, "different-size", b"x");
    for name in ["conflict", "different-size"] {
        align_mtime(&target.join(name), &source.join(name));
    }
    let plan = build_plan(&source, &target, JobMode::TwoWay).unwrap();
    assert_eq!(plan.operations.len(), 2);
    assert_eq!(plan.skipped_files, 2);
    assert!(plan.conflicts.is_empty());
    assert!(plan
        .operations
        .iter()
        .any(|op| matches!(op, Operation::CopyBack(_))));
    let mut plan = build_plan_cancelable(
        &source,
        &target,
        JobMode::TwoWay,
        &FilterRules::default(),
        true,
        &Control::default(),
    )
    .unwrap();
    assert_eq!(
        plan.conflicts,
        vec![PathBuf::from("conflict"), PathBuf::from("different-size")]
    );
    assert!(execute_plan(&plan, 2, &Control::default()).is_err());
    assert!(!target.join("from-source").exists());
    plan.resolve(0, true);
    assert!(execute_plan(&plan, 2, &Control::default()).is_err());
    plan.resolve(0, false);
    execute_for_test(&source, &target, &plan);
    assert_eq!(fs::read(target.join("from-source")).unwrap(), b"left");
    assert_eq!(fs::read(source.join("from-target")).unwrap(), b"right");
    assert_eq!(fs::read(source.join("conflict")).unwrap(), b"aaaa");
    assert_eq!(fs::read(target.join("conflict")).unwrap(), b"aaaa");
    assert_eq!(fs::read(source.join("different-size")).unwrap(), b"x");
    assert_eq!(
        fs::read(generation(&source).join("different-size")).unwrap(),
        b"longer"
    );
    assert_eq!(
        fs::read(generation(&target).join("conflict")).unwrap(),
        b"bbbb"
    );
}

#[cfg(unix)]
#[test]
fn scan_ignores_symlinks() {
    use std::os::unix::fs::symlink;
    let base = TestDir::new("symlink");
    let source = base.path().join("source");
    fs::create_dir_all(&source).unwrap();
    put(&source, "file", b"data");
    symlink(base.path(), source.join("loop")).unwrap();
    assert_eq!(
        build_plan(&source, &base.path().join("dest"), JobMode::Backup)
            .unwrap()
            .operations
            .len(),
        1
    );
}

#[cfg(unix)]
#[test]
fn copy_refuses_symlinked_destination_parent() {
    use std::os::unix::fs::symlink;
    let base = TestDir::new("destination-link");
    let source = base.path().join("source");
    let target = base.path().join("target");
    let outside = base.path().join("outside");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&outside).unwrap();
    put(&source, "nested/file", b"must-stay-inside");
    symlink(&outside, target.join("nested")).unwrap();
    let plan = build_plan(&source, &target, JobMode::Backup).unwrap();
    assert!(execute_plan(&plan, 2, &Control::default()).is_err());
    assert!(!outside.join("file").exists());
}

#[test]
fn transient_errors_retry_but_permanent_errors_do_not() {
    let attempts = AtomicU64::new(0);
    let result = retry_operation(&Control::default(), || {
        let attempt = attempts.fetch_add(1, Ordering::Relaxed);
        if attempt < 2 {
            Err(io::Error::new(io::ErrorKind::TimedOut, "temporary"))
        } else {
            Ok(())
        }
    });
    assert!(result.is_ok());
    assert_eq!(attempts.load(Ordering::Relaxed), 3);

    let attempts = AtomicU64::new(0);
    let result = retry_operation(&Control::default(), || {
        attempts.fetch_add(1, Ordering::Relaxed);
        Err::<(), _>(io::Error::new(io::ErrorKind::PermissionDenied, "permanent"))
    });
    assert!(result.is_err());
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
}

#[test]
fn filters_apply_to_both_sides_and_prevent_mirror_deleting_ignored_files() {
    let base = TestDir::new("filters");
    let source = base.path().join("source");
    let target = base.path().join("target");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&target).unwrap();
    put(&source, "keep/report.txt", b"report");
    put(&source, "keep/cache.bin", b"cache");
    put(&source, "ignore/report.txt", b"ignored source");
    put(&target, "ignore/keep.txt", b"preserve target");
    put(&target, "keep/report.txt", b"report");
    let filters = FilterRules::from_text("*.txt", "ignore/**\n# comment\n");
    let plan = build_plan_cancelable(
        &source,
        &target,
        JobMode::Mirror,
        &filters,
        false,
        &Control::default(),
    )
    .unwrap();
    assert_eq!(plan.source_files, 1);
    assert_eq!(plan.target_files, 1);
    assert!(plan
        .operations
        .iter()
        .all(|op| !op.relative().starts_with("ignore")));
    assert!(plan
        .operations
        .iter()
        .all(|op| !op.relative().ends_with("cache.bin")));
}

#[test]
fn full_backup_single_file_nested_destination_and_restore() {
    let base = TestDir::new("版本 恢复");
    let source = base.path().join("源");
    let target = base.path().join("可移动 设备").join("目标");
    let filename = "项目 a.txt";
    put(&source, filename, b"data");
    put(&source, "ignored", b"ignored");
    let file = source.join(filename);
    let first = build_plan(&file, &target, JobMode::Backup).unwrap();
    assert_eq!(first.source_files, 1);
    assert!(!target.exists());
    execute_for_test(&file, &target, &first);
    assert!(!target.join("ignored").exists());
    let incremental = build_plan(&file, &target, JobMode::Backup).unwrap();
    assert_eq!(incremental.skipped_files, 1);
    let full = build_plan(&file, &target, JobMode::Full).unwrap();
    assert_eq!(full.overwrite_count(), 1);
    execute_for_test(&file, &target, &full);
    assert!(build_plan(&file, &target, JobMode::Mirror).is_err());
    assert!(build_plan(&file, &target, JobMode::TwoWay).is_err());
    let restore = base.path().join("恢复 位置");
    let old = generation(&target);
    let restore_plan = build_plan(&old, &restore, JobMode::Backup).unwrap();
    execute_for_test(&old, &restore, &restore_plan);
    assert_eq!(fs::read(restore.join(filename)).unwrap(), b"data");
}

#[test]
fn version_directory_groups_replacements_and_isolation() {
    let base = TestDir::new("group");
    let source = base.path().join("source");
    let target = base.path().join("target");
    put(&source, "a/b/x", b"left");
    put(&target, "a/b/x", b"right");
    put(&target, "a/b/y", b"extra");
    put(&target, "a/b/z", b"extra2");
    let plan = build_plan(&source, &target, JobMode::Mirror).unwrap();
    assert_eq!(plan.overwrite_count(), 1);
    assert_eq!(plan.quarantine_count(), 2);
    execute_for_test(&source, &target, &plan);
    let old = generation(&target);
    assert_eq!(fs::read(old.join("a/b/x")).unwrap(), b"right");
    assert_eq!(fs::read(old.join("a/b/y")).unwrap(), b"extra");
    assert_eq!(fs::read(old.join("a/b/z")).unwrap(), b"extra2");
    assert_eq!(fs::read(target.join("a/b/x")).unwrap(), b"left");
}

#[test]
fn mirror_disallows_empty_source_and_preserves_every_extra_on_copy_failure() {
    let base = TestDir::new("safety");
    let source = base.path().join("source");
    let target = base.path().join("target");
    fs::create_dir(&source).unwrap();
    put(&target, "extra", b"keep");
    assert!(build_plan(&source, &target, JobMode::Mirror).is_err());
    put(&source, "new", b"data");
    let plan = build_plan(&source, &target, JobMode::Mirror).unwrap();
    fs::remove_file(source.join("new")).unwrap();
    assert!(execute_plan(&plan, 4, &Control::default()).is_err());
    assert_eq!(fs::read(target.join("extra")).unwrap(), b"keep");
    assert!(!target.join(TRASH).exists());
}

#[test]
fn mirror_rechecks_new_source_before_moving_extra_and_blocks_disconnected_source() {
    let base = TestDir::new("missing");
    let source = base.path().join("source");
    let target = base.path().join("target");
    put(&source, "base", b"base");
    put(&target, "extra", b"keep");
    let plan = build_plan(&source, &target, JobMode::Mirror).unwrap();
    put(&source, "extra", b"never seen in preview");
    assert!(execute_plan(&plan, 2, &Control::default()).is_err());
    assert_eq!(fs::read(target.join("extra")).unwrap(), b"keep");
    fs::remove_file(source.join("extra")).unwrap();
    let plan = build_plan(&source, &target, JobMode::Mirror).unwrap();
    fs::rename(&source, base.path().join("detached")).unwrap();
    assert!(execute_plan(&plan, 2, &Control::default()).is_err());
    assert_eq!(fs::read(target.join("extra")).unwrap(), b"keep");
}

#[test]
fn two_way_newer_mtime_wins_in_both_directions_even_with_identical_content() {
    let base = TestDir::new("choice");
    let source = base.path().join("source");
    let target = base.path().join("target");
    put(&source, "x", b"first");
    put(&target, "x", b"second");
    put(&source, "y", b"old");
    put(&target, "y", b"new");
    put(&source, "z", b"same");
    put(&target, "z", b"same");
    for path in [source.join("x"), target.join("y"), target.join("z")] {
        let f = OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
    }
    let plan = build_plan(&source, &target, JobMode::TwoWay).unwrap();
    assert_eq!(plan.skipped_files, 0);
    assert!(plan.conflicts.is_empty());
    assert_eq!(plan.total_bytes, 12);
    assert_eq!(plan.overwrite_count(), 3);
    let verified = build_plan_cancelable(
        &source,
        &target,
        JobMode::TwoWay,
        &FilterRules::default(),
        true,
        &Control::default(),
    )
    .unwrap();
    for p in [&plan, &verified] {
        assert!(p.conflicts.is_empty());
        assert!(matches!(
            p.operations.as_slice(),
            [
                Operation::Copy(_),
                Operation::CopyBack(_),
                Operation::CopyBack(_)
            ]
        ));
    }
    execute_for_test(&source, &target, &plan);
    assert_eq!(fs::read(target.join("x")).unwrap(), b"first");
    assert_eq!(fs::read(source.join("y")).unwrap(), b"new");
    assert_eq!(fs::read(generation(&target).join("x")).unwrap(), b"second");
    assert_eq!(fs::read(generation(&source).join("y")).unwrap(), b"old");
    let next = build_plan(&source, &target, JobMode::TwoWay).unwrap();
    assert_eq!(next.skipped_files, 3);
    assert!(next.operations.is_empty());
}

#[cfg(windows)]
#[test]
fn two_way_preview_skips_locked_content_and_reverse_copy_rejects_a_stale_target() {
    use std::os::windows::fs::OpenOptionsExt;
    let base = TestDir::new("two-way-lock");
    let source = base.path().join("source");
    let target = base.path().join("target");
    put(&source, "item", b"old");
    put(&target, "item", b"new");
    OpenOptions::new()
        .write(true)
        .open(target.join("item"))
        .unwrap()
        .set_modified(SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    let lock = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(source.join("item"))
        .unwrap();
    let plan = build_plan(&source, &target, JobMode::TwoWay).unwrap();
    assert!(matches!(
        plan.operations.as_slice(),
        [Operation::CopyBack(_)]
    ));
    drop(lock);
    put(&source, "item", b"edited after preview");
    assert!(execute_plan(&plan, 1, &Control::default()).is_err());
    assert_eq!(
        fs::read(source.join("item")).unwrap(),
        b"edited after preview"
    );
    assert_eq!(fs::read(target.join("item")).unwrap(), b"new");
}

#[test]
fn verified_copy_detects_preserved_timestamp_changes_and_rejects_stale_preview() {
    let base = TestDir::new("verified");
    let source = base.path().join("source");
    let target = base.path().join("target");
    put(&source, "item", b"data");
    put(&target, "item", b"xxxx");
    let stamp = fs::metadata(source.join("item"))
        .unwrap()
        .modified()
        .unwrap();
    let same_time = || {
        OpenOptions::new()
            .write(true)
            .open(target.join("item"))
            .unwrap()
            .set_modified(stamp)
            .unwrap()
    };
    same_time();
    assert!(build_plan(&source, &target, JobMode::Backup)
        .unwrap()
        .operations
        .is_empty());
    let verified = || {
        build_plan_cancelable(
            &source,
            &target,
            JobMode::Backup,
            &FilterRules::default(),
            true,
            &Control::default(),
        )
        .unwrap()
    };
    let plan = verified();
    assert_eq!(plan.operations.len(), 1);
    put(&target, "item", b"yyyy");
    same_time();
    let ctrl = Control::default();
    assert!(execute_plan(&plan, 2, &ctrl).is_err());
    assert_eq!(ctrl.progress().1, 0);
    assert_eq!(fs::read(target.join("item")).unwrap(), b"yyyy");
    execute_for_test(&source, &target, &verified());
    assert_eq!(fs::read(target.join("item")).unwrap(), b"data");
}

#[test]
fn refuses_files_created_after_preview_and_never_renames_over_existing_file() {
    let base = TestDir::new("race");
    let source = base.path().join("source");
    let target = base.path().join("target");
    put(&source, "file", b"new");
    let plan = build_plan(&source, &target, JobMode::Backup).unwrap();
    put(&target, "file", b"unexpected");
    assert!(execute_plan(&plan, 2, &Control::default()).is_err());
    assert!(publish(&source.join("file"), &target.join("file")).is_err());
    assert_eq!(fs::read(target.join("file")).unwrap(), b"unexpected");
    assert_eq!(fs::read(source.join("file")).unwrap(), b"new");
}

#[test]
fn case_collision_reserved_and_unsafe_names() {
    let base = TestDir::new("names");
    let source = base.path().join("source");
    let target = base.path().join("target");
    put(&source, "ASSET", b"new");
    put(&target, "asset", b"old");
    assert!(build_plan(&source, &target, JobMode::Mirror).is_err());
    for name in [
        "../escape",
        "a/file:stream",
        "./CON",
        "device.txt ",
        "NUL.txt",
        "a/COM3.bin",
        "",
    ] {
        assert!(
            checked_path(&source, Path::new(name), false).is_err(),
            "{name}"
        );
    }
    assert!(build_plan(&source, &target.join(TRASH), JobMode::Backup).is_err());
    assert!(build_plan(&source, &target.join(PARTS), JobMode::Backup).is_err());
}

#[test]
fn resumed_copy_validates_prefix_before_appending() {
    let base = TestDir::new("resume");
    let source = base.path().join("source");
    let target = base.path().join("target");
    let data = vec![42u8; 9 * BUFFER + 13];
    put(&source, "file", &data);
    fs::create_dir_all(target.join(PARTS)).unwrap();
    let part = transfer::part_path(&target, Path::new("file"), true);
    let mut partial = data[..3 * BUFFER].to_vec();
    partial[BUFFER] = 0;
    fs::write(&part, &partial).unwrap();
    {
        let mut f = File::open(source.join("file")).unwrap();
        let mut out = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part)
            .unwrap();
        let resumed = transfer::resume(
            &mut f,
            &mut out,
            data.len() as u64,
            &mut None,
            &mut vec![0u8; BUFFER],
            &Control::default(),
        )
        .unwrap();
        assert_eq!(resumed, BUFFER as u64);
        assert_eq!(out.metadata().unwrap().len(), BUFFER as u64);
    }
    fs::write(&part, &partial).unwrap();
    let plan = build_plan_cancelable(
        &source,
        &target,
        JobMode::Backup,
        &FilterRules::default(),
        true,
        &Control::default(),
    )
    .unwrap();
    assert_eq!(plan.target_files, 0);
    execute_for_test(&source, &target, &plan);
    assert!(!part.exists());
    assert!(fs::read(target.join("file")).unwrap() == data);
}

#[test]
fn resume_refuses_partial_hard_link() {
    let base = TestDir::new("hard_link");
    let source = base.path().join("source");
    let target = base.path().join("target");
    put(&source, "file", &vec![0u8; 8 * BUFFER]);
    put(base.path(), "external", b"keep");
    fs::create_dir_all(target.join(PARTS)).unwrap();
    let part = transfer::part_path(&target, Path::new("file"), true);
    fs::hard_link(base.path().join("external"), part).unwrap();
    let plan = build_plan(&source, &target, JobMode::Backup).unwrap();
    assert!(execute_plan(&plan, 2, &Control::default()).is_err());
    assert_eq!(fs::read(base.path().join("external")).unwrap(), b"keep");
    assert!(!target.join("file").exists());
}

#[test]
fn parallel_walk_matches_one_lane_for_nested_trees_and_mirror_signature() {
    let dir = TestDir::new("parallel-tree");
    let source = dir.path().join("源");
    let target = dir.path().join("目标");
    for i in 0..8 {
        put(&source, &format!("资料 {i}/深层/上传.bin"), b"new");
        put(
            &source,
            &format!("资料 {i}/.FileFlowParts/ignore.bin"),
            b"ignore",
        );
        put(&source, &format!("资料 {i}/忽略.tmp"), b"skip");
        put(&target, &format!("资料 {i}/归档.bin"), b"old-file");
    }
    let run = |lanes: usize| {
        let ctrl = Control::default();
        ctrl.configure(
            &Default::default(),
            &crate::store::Job {
                workers: lanes,
                ..Default::default()
            },
        );
        ctrl.enable_preview();
        let p = build_plan_cancelable(
            &source,
            &target,
            JobMode::Mirror,
            &FilterRules::from_text("", "*.tmp"),
            false,
            &ctrl,
        )
        .unwrap();
        assert_eq!(
            (p.source_files, p.target_files, p.quarantine_count()),
            (8, 8, 8)
        );
        assert_eq!(p.operations.len(), 16);
        (
            p.mirror_source.unwrap().1,
            p.operations
                .iter()
                .map(|op| (op.relative().to_owned(), op.label()))
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(run(1), run(4));
}

#[test]
fn parallel_walk_releases_blocked_readers_after_cancel_or_error() {
    let dir = TestDir::new("parallel-stop");
    for i in 0..6 {
        for j in 0..145 {
            put(dir.path(), &format!("{i}/{j}"), b"x");
        }
    }
    for cancel in [true, false] {
        let ctrl = Control::default();
        let mut count = 0;
        let error = walk::tree(
            dir.path(),
            &ctrl,
            None,
            |e| e,
            |_, meta| {
                if meta.is_file() {
                    count += 1;
                    if cancel {
                        ctrl.cancel();
                    } else {
                        return Err(invalid("stop"));
                    }
                }
                Ok(meta.is_dir())
            },
        )
        .unwrap_err();
        assert_eq!(
            error.kind(),
            if cancel {
                io::ErrorKind::Interrupted
            } else {
                io::ErrorKind::InvalidInput
            }
        );
        assert_eq!(count, 1);
    }
}

#[test]
fn pause_cancel_scan_and_cancel_while_paused() {
    let base = TestDir::new("stop");
    let source = base.path().join("source");
    let target = base.path().join("target");
    put(&source, "item", b"test");
    let plan = build_plan(&source, &target, JobMode::Backup).unwrap();
    let ctrl = Control::default();
    ctrl.pause(true);
    thread::scope(|s| {
        let pending = s.spawn(|| execute_plan(&plan, 1, &ctrl));
        thread::sleep(Duration::from_millis(100));
        assert!(!pending.is_finished());
        ctrl.cancel();
        assert!(pending.join().unwrap().is_err());
    });
    let err = build_plan_cancelable(
        &source,
        &target,
        JobMode::Backup,
        &FilterRules::default(),
        false,
        &ctrl,
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert!(!target.exists());
}

#[test]
#[ignore = "synthetic disk benchmark; run alone with --release --ignored --nocapture"]
fn throughput_smoke() {
    use std::time::Instant;
    let base = TestDir::new("speed");
    for (count, len, workers) in [(4096, 4096, 8), (1, 256 * BUFFER, 1)] {
        let source = base.path().join(format!("source{count}"));
        let target = base.path().join(format!("target{count}"));
        let seed = vec![0x4bu8; len.min(BUFFER)];
        for i in 0..count {
            let path = source
                .join(format!("第 {} 组", i / 64))
                .join(format!("资源 {i}.bin"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut f = File::create(path).unwrap();
            for _ in 0..len / seed.len() {
                f.write_all(&seed).unwrap();
            }
        }
        let started = Instant::now();
        let plan = build_plan(&source, &target, JobMode::Backup).unwrap();
        let scan = started.elapsed();
        assert_eq!(plan.operations.len(), count);
        let ctrl = Control::default();
        let started = Instant::now();
        execute_plan(&plan, workers, &ctrl).unwrap();
        let elapsed = started.elapsed();
        let started = Instant::now();
        let second = build_plan(&source, &target, JobMode::Backup).unwrap();
        assert_eq!(second.skipped_files, count);
        println!("{} x {} bytes; workers={}; scan={:?}; copy={:?} ({:.1} files/s, {:.1} MiB/s); skipped {} in {:?}",count,len,workers,scan,elapsed,count as f64/elapsed.as_secs_f64(),plan.total_bytes as f64/BUFFER as f64/elapsed.as_secs_f64(),count,started.elapsed());
        if count == 1 {
            let started = Instant::now();
            let reference = base.path().join("reference.bin");
            fs::copy(source.join(plan.operations[0].relative()), &reference).unwrap();
            println!(
                "std::fs::copy reference: {:?}, {:.1} MiB/s",
                started.elapsed(),
                len as f64 / BUFFER as f64 / started.elapsed().as_secs_f64()
            );
            OpenOptions::new()
                .write(true)
                .open(&reference)
                .unwrap()
                .sync_all()
                .unwrap();
            println!(
                "std::fs::copy + sync_all reference: {:?}, {:.1} MiB/s",
                started.elapsed(),
                len as f64 / BUFFER as f64 / started.elapsed().as_secs_f64()
            );
            assert_eq!(fs::metadata(reference).unwrap().len(), len as u64);
        }
    }
}

#[test]
fn mirror_rechecks_unchanged_files_before_isolation() {
    let base = TestDir::new("source-changed");
    let source = base.path().join("source");
    let target = base.path().join("target");
    put(&source, "kept", b"same");
    execute_for_test(
        &source,
        &target,
        &build_plan(&source, &target, JobMode::Backup).unwrap(),
    );
    put(&target, "extra", b"preserve");
    let plan = build_plan(&source, &target, JobMode::Mirror).unwrap();
    assert_eq!(plan.skipped_files, 1);
    fs::remove_file(source.join("kept")).unwrap();
    assert!(execute_plan(&plan, 4, &Control::default()).is_err());
    assert_eq!(fs::read(target.join("extra")).unwrap(), b"preserve");
    assert!(!target.join(TRASH).exists());
}

#[test]
fn retry_budget_counts_only_additional_attempts_and_can_be_disabled() {
    let ctrl = Control::default();
    assert_eq!(ctrl.retries(), 3);
    ctrl.set_retries(usize::MAX);
    assert_eq!(ctrl.retries(), 8);
    for budget in [0, 1] {
        ctrl.set_retries(budget);
        let mut calls = 0;
        let err = retry_operation(&ctrl, || {
            calls += 1;
            Err::<(), _>(io::Error::new(io::ErrorKind::TimedOut, "temporary"))
        })
        .unwrap_err();
        assert_eq!(calls, budget + 1);
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }
    ctrl.set_retries(8);
    let mut calls = 0;
    let err = retry_operation(&ctrl, || {
        calls += 1;
        ctrl.cancel();
        Err::<(), _>(io::Error::new(io::ErrorKind::ConnectionReset, "temporary"))
    })
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert_eq!(calls, 1);
}

#[test]
fn root_only_excludes_subdirectories_and_respects_nested_private_stores() {
    let base = TestDir::new("root-only");
    let source = base.path().join("source");
    let target = base.path().join("target");
    put(&source, "data.txt", b"visible");
    put(&source, "a/b/keep.txt", b"deep");
    put(&source, "a/.fileflowtrash/1000/quarantine.txt", b"private");
    put(&source, "a/b/.FILEFLOWPARTS/cache.txt", b"private");
    put(&target, "a/.FileFlowTrash/2000/rescue.txt", b"restore");
    put(&target, "a/.FileFlowParts/part.txt", b"continue");
    put(&target, "a/b/other.txt", b"untouched");
    let recursive = build_plan(&source, &target, JobMode::Mirror).unwrap();
    assert_eq!(recursive.source_files, 2);
    assert_eq!(recursive.target_files, 1);
    assert_eq!(recursive.quarantine_count(), 1);
    assert!(recursive
        .operations
        .iter()
        .all(|op| !reserved(op.relative())));
    let filter = FilterRules::from_text("*.txt", "**/*");
    assert!(filter.allows(Path::new("data.txt")));
    assert!(!filter.allows(Path::new("a/file.txt")));
    assert!(!filter.allows(Path::new("a/b/deep.txt")));
    let plan = build_plan_cancelable(
        &source,
        &target,
        JobMode::Mirror,
        &filter,
        false,
        &Control::default(),
    )
    .unwrap();
    assert_eq!(plan.source_files, 1);
    assert_eq!(plan.target_files, 0);
    assert_eq!(plan.operations.len(), 1);
    execute_for_test(&source, &target, &plan);
    assert_eq!(fs::read(target.join("data.txt")).unwrap(), b"visible");
    assert_eq!(
        fs::read(target.join("a/b/other.txt")).unwrap(),
        b"untouched"
    );
    assert!(!target.join("a/b/keep.txt").exists());
}

#[test]
fn compiled_patterns_keep_root_segment_unicode_and_public_edit_semantics() {
    let mut filter = FilterRules::from_text(
        "./根.txt\n./资料/**\n*/a?.PNG\n源\\**\\b*.x\n*.txt2\n./*.raw\n# skipped",
        "缓存/**\n*.tmp\n忽略\n资料/私?/**",
    );
    for (name, allowed) in [
        ("根.TXT", true),
        ("子/根.txt", false),
        ("资料/嵌套/文件", true),
        ("资料/忽略/文件", false),
        ("资料/私密/文件", false),
        ("资料/秘密/文件.TMP", false),
        ("缓存/a3.png", false),
        ("单级/A简.png", true),
        ("单级/子/A简.png", false),
        ("单级/A简图.png", false),
        ("源/内/深/b.x", true),
        ("源/内/b.X", true),
        ("main.raw", true),
        ("path/main.raw", false),
        ("data.txt2/sub/file", true),
        ("data.tmp/sub/image.txt2", false),
    ] {
        assert_eq!(filter.allows(Path::new(name)), allowed, "{name}");
    }
    filter.include[0] = "*.xyz".into();
    assert!(filter.allows(Path::new("x.xyz")));
    assert!(!filter.allows(Path::new("dir/a3.png")));
    filter.exclude.push("x.???".into());
    assert!(!filter.allows(Path::new("x.xyz")));
    filter.exclude.clear();
    assert!(filter.allows(Path::new("x.xyz")));
    let matcher = filter.matcher();
    let mut normalized = String::new();
    let mut row = Vec::new();
    for (path, expected) in [("x.xyz", true), ("dir/a3.png", false), ("image.png", false)] {
        assert_eq!(
            matcher.allows_with(Path::new(path), &mut normalized, &mut row),
            expected,
            "{path}"
        );
    }
}

#[test]
fn changed_plans_copy_only_selected_files_and_recheck_contents() {
    let base = TestDir::new("changed-check");
    let a = base.path().join("源");
    let b = base.path().join("目标");
    put(&a, "子/旧.txt", b"new");
    put(&a, "子/新.txt", b"add");
    put(&a, "子/忽略.tmp", b"ignore");
    put(&b, "子/旧.txt", b"old");
    put(&b, "另存.txt", b"keep");
    let stamp = fs::metadata(a.join("子/旧.txt"))
        .unwrap()
        .modified()
        .unwrap();
    let reset_time = || {
        OpenOptions::new()
            .write(true)
            .open(b.join("子/旧.txt"))
            .unwrap()
            .set_modified(stamp)
            .unwrap()
    };
    reset_time();
    let changed = ["子/新.txt", "子/旧.txt", "子/忽略.tmp", "子/新.txt"].map(PathBuf::from);
    let filter = FilterRules::from_text("", "*.tmp");
    let partial = |mode| {
        build_changed_plan(&a, &b, mode, &filter, true, &Control::default(), &changed)
            .unwrap()
            .unwrap()
    };
    for mode in [JobMode::Backup, JobMode::Mirror] {
        let plan = partial(mode);
        assert_eq!((plan.source_files, plan.target_files), (2, 1));
        assert_eq!(plan.operations.len(), 2);
        assert_eq!(plan.overwrite_count(), 1);
        assert!(plan
            .operations
            .iter()
            .all(|op| matches!(op, Operation::Copy(_))));
        assert!(plan.mirror_source.is_none());
    }
    let previous = partial(JobMode::Mirror);
    put(&b, "子/旧.txt", b"zzz");
    reset_time();
    assert!(execute_plan(&previous, 1, &Control::default()).is_err());
    assert_eq!(fs::read(b.join("子/旧.txt")).unwrap(), b"zzz");
    execute_for_test(&a, &b, &partial(JobMode::Mirror));
    assert_eq!(fs::read(b.join("子/旧.txt")).unwrap(), b"new");
    assert_eq!(fs::read(b.join("子/新.txt")).unwrap(), b"add");
    assert_eq!(fs::read(b.join("另存.txt")).unwrap(), b"keep");
    assert!(!b.join("子/忽略.tmp").exists());
    assert!(partial(JobMode::Mirror).operations.is_empty());
}

#[test]
fn changed_plans_fall_back_on_ambiguous_names_deletions_roots_and_links() {
    let base = TestDir::new("changed-fallback");
    let a = base.path().join("source");
    let b = base.path().join("target");
    put(&a, "dir/a.txt", b"yes");
    put(&a, "dir/Case.txt", b"new");
    put(&b, "dir/case.txt", b"old");
    put(&a, "dir/type", b"file");
    put(&b, "dir/type/sub", b"folder");
    put(&a, "newdir/item", b"new");
    put(&a, "Mixed/item", b"new");
    put(&b, "mixed/item", b"old");
    put(&a, ".FileFlowTrash/entry", b"private");
    put(&b, "dir/deleted", b"keep");
    fs::hard_link(a.join("dir/a.txt"), a.join("dir/alias.txt")).unwrap();
    let filter = FilterRules::default();
    let ctrl = Control::default();
    let run = |src: &Path, dst: &Path, mode, paths: &[&str]| {
        let changed = paths.iter().map(PathBuf::from).collect::<Vec<_>>();
        build_changed_plan(src, dst, mode, &filter, false, &ctrl, &changed)
    };
    for path in [
        "",
        "dir",
        "dir/deleted",
        "dir/Case.txt",
        "dir/type",
        "dir/alias.txt",
        "newdir/item",
        "Mixed/item",
        "mixed/item",
        ".FileFlowTrash/entry",
        "../outside",
        "dir/./Case.txt",
        "x:stream",
    ] {
        assert!(
            run(&a, &b, JobMode::Mirror, &[path]).unwrap().is_none(),
            "{path}"
        );
    }
    put(&a, "dir/item", b"ready");
    let valid = &["dir/item"];
    assert!(run(&a, &b, JobMode::Backup, valid).unwrap().is_some());
    assert!(run(&a, &b, JobMode::Backup, &["dir/item", "dir/deleted"])
        .unwrap()
        .is_none());
    assert!(run(&a, &b, JobMode::TwoWay, valid).unwrap().is_none());
    assert!(run(&a, &b, JobMode::Full, valid).unwrap().is_none());
    assert!(run(&a, &a.join("dir"), JobMode::Backup, valid)
        .unwrap()
        .is_none());
    assert!(
        run(&a, &base.path().join("missing"), JobMode::Backup, valid)
            .unwrap()
            .is_none()
    );
    ctrl.cancel();
    assert_eq!(
        run(&a, &b, JobMode::Backup, valid).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
}

#[test]
#[ignore = "10k local mirror planning benchmark; run alone with --release --ignored --nocapture"]
fn changed_plan_smoke() {
    use std::time::Instant;
    let base = TestDir::new("changed-perf");
    let a = base.path().join("A");
    let b = base.path().join("B");
    for i in 0..10_000 {
        let dir = a.join(format!("子目录-{}", i / 100));
        if i % 100 == 0 {
            fs::create_dir_all(&dir).unwrap();
        }
        fs::write(dir.join(format!("素材图稿-{i}.txt")), [1u8; 4096]).unwrap();
    }
    let first = build_plan(&a, &b, JobMode::Mirror).unwrap();
    let started = Instant::now();
    execute_plan(&first, 8, &Control::default()).unwrap();
    println!("copy {:?}", started.elapsed());
    let changed = [PathBuf::from("子目录-0/素材图稿-0.txt")];
    fs::write(a.join(&changed[0]), b"changed").unwrap();
    for round in 1..=3 {
        for (desc, verify, exclude) in [
            ("default", false, ""),
            ("filter", false, "*.tmp\n*.bak\n缓存/**\n*.log\n*.cache"),
            ("deep", true, ""),
        ] {
            for partial in [false, true] {
                let t = Instant::now();
                let rules = FilterRules::from_text("", exclude);
                let ctrl = Control::default();
                let plan = if partial {
                    build_changed_plan(&a, &b, JobMode::Mirror, &rules, verify, &ctrl, &changed)
                        .unwrap()
                        .expect("expected a precise change batch")
                } else {
                    build_plan_cancelable(&a, &b, JobMode::Mirror, &rules, verify, &ctrl).unwrap()
                };
                let elapsed = t.elapsed();
                assert_eq!(plan.source_files, if partial { 1 } else { 10_000 });
                assert_eq!(plan.skipped_files + 1, plan.source_files);
                assert_eq!(plan.operations.len(), 1);
                assert_eq!(plan.overwrite_count(), 1);
                assert_eq!(plan.operations[0].relative(), changed[0]);
                assert_eq!(plan.total_bytes, 7);
                println!(
                    "round={round} {desc} partial={partial} {elapsed:?} files={} skipped={}",
                    plan.source_files, plan.skipped_files
                );
            }
        }
    }
}

fn align_mtime(path: &Path, original: &Path) {
    let stamp = fs::metadata(original).unwrap().modified().unwrap();
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(stamp)
        .unwrap();
}

#[test]
fn mirror_pairs_moves_preserving_approval_quarantine_and_independent_versions() {
    let dir = TestDir::new("rename-independent");
    for (verify, size) in [(false, 31), (true, BUFFER * 2 + 57)] {
        let a = dir.path().join(format!("A-{size}"));
        let b = dir.path().join(format!("B-{size}"));
        let old = "目录/旧名字.png";
        let new = "移动/新名字.png";
        let contents = vec![3; size];
        put(&a, new, &contents);
        put(&b, old, &contents);
        align_mtime(&b.join(old), &a.join(new));
        let plan = build_plan_cancelable(
            &a,
            &b,
            JobMode::Mirror,
            &FilterRules::default(),
            verify,
            &Control::default(),
        )
        .unwrap();
        assert_eq!(plan.rename_count(), 1);
        assert_eq!(plan.quarantine_count(), 1);
        assert_eq!(plan.operations.len(), 2);
        assert_eq!(plan.total_bytes, size as u64);
        for (i, op) in plan.operations.iter().enumerate() {
            assert_eq!(
                plan.operation_label(i),
                match op {
                    Operation::Copy(_) => "改名或移动",
                    Operation::Delete(_) => "隔离旧路径",
                    _ => panic!("reverse transfer in mirror"),
                }
            );
        }
        execute_for_test(&a, &b, &plan);
        let archived = generation(&b).join(old);
        assert!(!b.join(old).exists());
        assert_eq!(fs::read(b.join(new)).unwrap(), contents);
        check_single_link(&File::open(&archived).unwrap()).unwrap();
        fs::write(b.join(new), b"edited").unwrap();
        assert_eq!(fs::read(archived).unwrap(), contents);
    }
}

#[test]
fn mirror_pairs_reject_mismatch_duplicate_hard_link_and_nonmirror() {
    let dir = TestDir::new("rename-fallback");
    let a = dir.path().join("A");
    let b = dir.path().join("B");
    put(&a, "new", b"match");
    put(&b, "old", b"other");
    let mirror = || build_plan(&a, &b, JobMode::Mirror).unwrap();
    align_mtime(&b.join("old"), &a.join("new"));
    assert_eq!(mirror().rename_count(), 0);
    put(&b, "old", b"match");
    align_mtime(&b.join("old"), &a.join("new"));
    put(&a, "duplicate", b"match");
    align_mtime(&a.join("duplicate"), &a.join("new"));
    assert_eq!(mirror().rename_count(), 0);
    fs::remove_file(a.join("duplicate")).unwrap();
    fs::hard_link(b.join("old"), dir.path().join("outside")).unwrap();
    assert_eq!(mirror().rename_count(), 0);
    fs::remove_file(dir.path().join("outside")).unwrap();
    assert_eq!(mirror().rename_count(), 1);
    for mode in [JobMode::Backup, JobMode::Full, JobMode::TwoWay] {
        assert_eq!(build_plan(&a, &b, mode).unwrap().rename_count(), 0);
    }
}

#[test]
fn paired_moves_protect_late_changes_and_cancellation() {
    let dir = TestDir::new("rename-stale");
    let a = dir.path().join("A");
    let b = dir.path().join("B");
    put(&a, "new", b"match");
    put(&b, "old", b"match");
    align_mtime(&b.join("old"), &a.join("new"));
    let plan = build_plan(&a, &b, JobMode::Mirror).unwrap();
    assert_eq!(plan.rename_count(), 1);
    let ctrl = Control::default();
    ctrl.cancel();
    assert!(execute_plan(&plan, 1, &ctrl).is_err());
    assert!(!b.join("new").exists());
    put(&a, "new", b"other");
    align_mtime(&a.join("new"), &b.join("old"));
    assert!(execute_plan(&plan, 1, &Control::default()).is_err());
    assert!(!b.join("new").exists());
    assert_eq!(fs::read(b.join("old")).unwrap(), b"match");
    put(&a, "new", b"match");
    align_mtime(&a.join("new"), &b.join("old"));
    put(&b, "old", b"later");
    align_mtime(&b.join("old"), &a.join("new"));
    assert!(execute_plan(&plan, 1, &Control::default()).is_err());
    assert_eq!(fs::read(b.join("old")).unwrap(), b"later");
    assert!(
        !b.join(TRASH).exists()
            || !b
                .join(TRASH)
                .read_dir()
                .unwrap()
                .any(|d| d.unwrap().path().join("old").is_file())
    );
}

#[test]
#[ignore = "synthetic move and small file benchmark; run alone in Release"]
fn mirror_rename_smoke() {
    use std::time::Instant;
    let base = TestDir::new("move-speed");
    let a = base.path().join("源");
    let b = base.path().join("目标");
    for i in 0..4096 {
        put(&a, &format!("目录{}/文件{i}.bin", i / 64), &[42; 4096]);
    }
    let first = build_plan(&a, &b, JobMode::Mirror).unwrap();
    let t = Instant::now();
    execute_plan(&first, 8, &Control::default()).unwrap();
    println!("4096 x 4 KiB, 8 workers copy {:?}", t.elapsed());
    for i in 0..128 {
        let bytes = vec![i as u8; 8192 + i];
        let old = format!("旧/样例{i}.txt");
        let new = format!("新/改名{i}.txt");
        put(&b, &old, &bytes);
        put(&a, &new, &bytes);
        align_mtime(&b.join(&old), &a.join(&new));
    }
    put(&a, "大文件-新", &vec![7u8; 32 * BUFFER + 3]);
    fs::copy(a.join("大文件-新"), b.join("大文件-旧")).unwrap();
    align_mtime(&b.join("大文件-旧"), &a.join("大文件-新"));
    let t = Instant::now();
    let plan = build_plan(&a, &b, JobMode::Mirror).unwrap();
    println!(
        "mirror plan {:?}, pairs={}",
        t.elapsed(),
        plan.rename_count()
    );
    #[cfg(windows)]
    println!(
        "target supports block cloning: {}",
        renames::block_clone_available(&b)
    );
    assert_eq!(plan.rename_count(), 129);
    assert_eq!(plan.quarantine_count(), 129);
    let t = Instant::now();
    execute_plan(&plan, 8, &Control::default()).unwrap();
    println!("mirror publish and quarantine {:?}", t.elapsed());
    assert!(build_plan(&a, &b, JobMode::Mirror)
        .unwrap()
        .operations
        .is_empty());
    assert_eq!(
        fs::read(generation(&b).join("大文件-旧")).unwrap(),
        vec![7u8; 32 * BUFFER + 3]
    );
}
