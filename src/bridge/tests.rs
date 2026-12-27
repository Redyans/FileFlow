use super::*;
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};
#[test]
fn bandwidth_uses_backing_direction_and_verification() {
    let c = Control::default();
    assert!(bandwidth(&c, true, false, false).is_none());
    c.configure(
        &crate::performance::Policy {
            upload_mib: 3,
            download_mib: 7,
            local_mib: 11,
            ..Default::default()
        },
        &crate::store::Job::default(),
    );
    assert_eq!(bandwidth(&c, true, false, false).unwrap(), "--bwlimit=3Mi");
    assert_eq!(bandwidth(&c, false, true, false).unwrap(), "--bwlimit=7Mi");
    assert_eq!(bandwidth(&c, false, false, false).unwrap(), "--bwlimit=3Mi");
    assert_eq!(bandwidth(&c, true, false, true).unwrap(), "--bwlimit=7Mi");
    assert_eq!(bandwidth(&c, true, true, true).unwrap(), "--bwlimit=11Mi");
}
#[test]
fn local_wrappers_round_trip_recursion_and_recreation() {
    let root = Scratch::new("包装");
    let cl = Client::new(&root.0.join("data"), "fileflow-temporary-test-password").unwrap();
    let ctrl = Control::default();
    for (kind, alias, folder) in [
        ("crypt", "密文", "密文 存储"),
        ("compress", "压缩", "压缩 存储"),
    ] {
        let base = root.0.join("仓库").join(folder);
        fs::create_dir_all(&base).unwrap();
        let mut form = Client::sample(kind, alias, base.to_str().unwrap(), "", "fixture-only-123");
        form.local_store = true;
        cl.create(&form, &ctrl).unwrap();
        let mut j = job(&root);
        j.target = format!("{alias}:项目");
        for original in [&base, base.parent().unwrap(), &base.join("嵌套")] {
            let mut bad = j.clone();
            bad.source = original.to_string_lossy().into_owned();
            assert!(cl.preview(&bad, &ctrl).unwrap_err().contains("互相包含"));
            std::mem::swap(&mut bad.source, &mut bad.target);
            assert!(cl.preview(&bad, &ctrl).unwrap_err().contains("互相包含"));
        }
        let p = cl.preview(&j, &ctrl).unwrap();
        cl.execute(&p, &ctrl).unwrap();
        assert!(!base.join("项目/中文 空格/文件.bin").exists());
        assert!(fs::read_dir(&base).unwrap().next().is_some());
        cl.remove(alias, &ctrl).unwrap();
        assert!(cl.create(&form, &ctrl).unwrap_err().contains("空目录"));
        form.existing_store = true;
        cl.create(&form, &ctrl).unwrap();
        j.source = j.target;
        let output = root.0.join(format!("恢复-{alias}"));
        j.target = output.to_string_lossy().into_owned();
        let p = cl.preview(&j, &ctrl).unwrap();
        cl.execute(&p, &ctrl).unwrap();
        assert_eq!(
            fs::read(output.join("中文 空格/文件.bin")).unwrap(),
            b"hello"
        );
    }
    let form = Client::sample("compress", "两层", "密文:项目归档", "", "");
    cl.create(&form, &ctrl).unwrap();
    assert!(cl.remove("密文", &ctrl).is_err());
    let mut j = job(&root);
    j.target = "两层:资料".to_string();
    let ok = cl.preview(&j, &ctrl).unwrap();
    cl.execute(&ok, &ctrl).unwrap();
    let back = root.0.join("两层校验");
    let mut restore = j.clone();
    restore.source = j.target.clone();
    restore.target = back.to_string_lossy().into_owned();
    let p = cl.preview(&restore, &ctrl).unwrap();
    cl.execute(&p, &ctrl).unwrap();
    assert_eq!(fs::read(back.join("中文 空格/文件.bin")).unwrap(), b"hello");
    j.source = root.0.join("仓库").to_string_lossy().into_owned();
    assert!(cl.preview(&j, &ctrl).unwrap_err().contains("互相包含"));
}

#[test]
fn local_backing_refuses_options_and_app_data() {
    let root = Scratch::new("路径");
    let data = root.0.join("data");
    let cl = Client::new(&data, "fileflow-temporary-test-password").unwrap();
    for name in [
        ":local:/",
        r"C:\",
        r"\\.\C:\fake",
        r"\\?\C:\fake",
        r"D:relative",
        "--config=cmd",
        "remote:folder",
        data.to_str().unwrap(),
        root.0.to_str().unwrap(),
    ] {
        let mut form = Client::sample("compress", "本地压缩", name, "", "");
        form.local_store = true;
        assert!(cl.create(&form, &Control::default()).is_err(), "{name}");
    }
}
struct Scratch(PathBuf);
impl Scratch {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "FileFlow 连接测试 {name}-{}-{}",
            std::process::id(),
            now_stamp()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn fixture(name: &str) -> (Server, Scratch, Client) {
    let dir = Scratch::new(name);
    let client = Client::new(&dir.0, "fileflow-temporary-test-password").unwrap();
    let server = serve(&dir.0, &client);
    (server, dir, client)
}
pub(crate) fn engine_fixture(dir: &Path) -> impl Drop {
    fs::create_dir_all(dir.join("data")).unwrap();
    let cl = crate::store::Vault::bridge(&dir.join("data")).unwrap();
    serve(dir, &cl)
}
fn serve(root: &Path, client: &Client) -> Server {
    let server_dir = root.join("网盘");
    fs::create_dir_all(server_dir.join("数据")).unwrap();
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut server = Server(
        client
            .command()
            .args(["serve", "webdav", "--dir-cache-time=0s"])
            .arg(&server_dir)
            .arg("--addr")
            .arg(addr.to_string())
            .arg("--user=demo")
            .env("RCLONE_PASS", "example-webdav-password")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let start = Instant::now();
    while TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_err() {
        assert!(server.0.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(8));
        std::thread::sleep(Duration::from_millis(50));
    }
    let ctrl = Control::default();
    let form = Client::sample(
        "webdav",
        "演示云",
        &format!("http://{addr}/"),
        "demo",
        "example-webdav-password",
    );
    client.create(&form, &ctrl).unwrap();
    let config = fs::read_to_string(&client.config).unwrap();
    assert!(config.contains("RCLONE_ENCRYPT_V0:"));
    assert!(!config.contains("example-webdav-password"));
    assert!(!config.contains("演示云"));
    assert_eq!(client.list_remotes(&ctrl).unwrap(), vec!["演示云"]);
    assert_eq!(client.list_dirs("演示云:", &ctrl).unwrap(), vec!["数据"]);
    server
}

fn job(root: &Scratch) -> Job {
    let local = root.0.join("来源");
    fs::create_dir_all(local.join("中文 空格")).unwrap();
    fs::write(local.join("中文 空格/文件.bin"), b"hello").unwrap();
    Job {
        source: local.to_str().unwrap().to_string(),
        target: "演示云:数据".into(),
        mode: JobMode::Backup,
        workers: 4,
        verify: true,
        include: "".into(),
        exclude: "*.tmp".into(),
        file: false,
    }
}

fn set_time(path: &Path, seconds: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

#[test]
fn mtime_orders_local_and_remote_at_shared_precision_or_rejects_unknown() {
    let local = "1700000000123456700";
    let remote = "2023-11-15T06:13:20.123+08:00";
    assert_eq!(
        mtime_order(local, remote, [true, false]),
        Some(Ordering::Equal)
    );
    assert_eq!(
        mtime_order("2023-11-14T22:13:20Z", local, [false, true]),
        Some(Ordering::Equal)
    );
    assert_eq!(
        mtime_order("2023-11-14T22:13:20.124Z", remote, [false; 2]),
        Some(Ordering::Greater)
    );
    for unknown in [
        "",
        "not a time",
        "1970-01-01T00:00:00Z",
        "0001-01-01T00:00:00Z",
    ] {
        assert_eq!(mtime_order(local, unknown, [true, false]), None);
        assert_eq!(mtime_order(unknown, remote, [false; 2]), None);
    }
    assert_eq!(mtime_order("0", remote, [true, false]), None);
}

#[test]
fn webdav_two_way_only_uses_mtime_and_archives_both_directions() {
    let (_server, root, cl) = fixture("dav-mtime");
    let mut j = job(&root);
    j.mode = JobMode::TwoWay;
    j.verify = false;
    let local = Path::new(&j.source);
    let remote = root.0.join("网盘/数据");
    let ctrl = Control::default();
    ctrl.enable_preview();
    let old = 1_700_000_000;
    let new = old + 10;
    let same = "中文 空格/文件.bin";
    fs::create_dir_all(remote.join("中文 空格")).unwrap();
    for (name, a, b, ta, tb) in [
        (same, "same", "different-size", old, old),
        ("equal-size", "abcd", "wxyz", old, old),
        ("from-source", "x", "longer", new, old),
        ("from-target", "old", "latest", old, new),
        ("same-content", "ok", "ok", old, new),
    ] {
        fs::write(local.join(name), a).unwrap();
        fs::write(remote.join(name), b).unwrap();
        set_time(&local.join(name), ta);
        set_time(&remote.join(name), tb);
    }
    let plan = cl.preview(&j, &ctrl).unwrap();
    assert_eq!(plan.overwrites, 3);
    assert_eq!(plan.total_bytes, 9);
    assert_eq!(plan.items.len(), 3);
    assert!(plan.conflicts.is_empty());
    for (op, name, size) in [
        (FWD, "from-source", 1),
        (BACK, "from-target", 6),
        (BACK, "same-content", 2),
    ] {
        assert!(plan.items.contains(&(op.into(), name.into(), size)));
        assert!(ctrl
            .preview_rows()
            .contains(&(COMPARE.into(), name.into(), size, op.into())));
    }
    cl.execute(&plan, &ctrl).unwrap();
    assert_eq!(fs::read(local.join("from-target")).unwrap(), b"latest");
    assert_eq!(fs::read(remote.join("from-source")).unwrap(), b"x");
    assert_eq!(fs::read(local.join(same)).unwrap(), b"same");
    assert_eq!(fs::read(remote.join(same)).unwrap(), b"different-size");
    let archived = |dir: &Path, name| {
        let generation = fs::read_dir(dir.join(".FileFlowTrash"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        fs::read(generation.path().join(name)).unwrap()
    };
    assert_eq!(archived(local, "from-target"), b"old");
    assert_eq!(archived(&remote, "from-source"), b"longer");
    j.include = "equal-size".into();
    let unchanged = cl.preview(&j, &ctrl).unwrap();
    assert!(unchanged.items.is_empty() && unchanged.conflicts.is_empty());
    assert!(!fs::read_dir(&root.0).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("pairs-")));
    j.verify = true;
    assert_eq!(cl.preview(&j, &ctrl).unwrap().conflicts, ["equal-size"]);
}

#[test]
fn webdav_preview_reports_each_checked_file_once_and_suppresses_execution_rechecks() {
    let (_server, root, client) = fixture("preview-events");
    let j = job(&root);
    let remote = root.0.join("网盘/数据");
    let name = "中文 空格/文件.bin";
    fs::create_dir_all(remote.join("中文 空格")).unwrap();
    fs::write(remote.join(name), b"hello").unwrap();
    fs::write(remote.join("skip.tmp"), b"skip").unwrap();
    fs::write(Path::new(&j.source).join("new.txt"), b"new").unwrap();
    let ctrl = Control::default();
    ctrl.enable_preview();
    let plan = client.preview(&j, &ctrl).unwrap();
    assert_eq!(ctrl.progress().2, 3);
    let rows = ctrl.preview_rows();
    assert_eq!(rows.len(), 6, "{rows:?}");
    for (stage, file, size, action) in [
        (SCAN[0], name, 5, "已扫描"),
        (SCAN[0], "new.txt", 3, "已扫描"),
        (SCAN[1], name, 5, "已扫描"),
        (SCAN[1], "skip.tmp", 4, "跳过"),
        (COMPARE, name, 5, "一致"),
        (COMPARE, "new.txt", 3, FWD),
    ] {
        assert!(
            rows.contains(&(stage.into(), file.into(), size, action.into())),
            "{rows:?}"
        );
    }
    client.execute(&plan, &ctrl).unwrap();
    assert_eq!(ctrl.preview_rows(), rows);
}

#[test]
fn webdav_encrypted_account_upload_download_mirror_and_conflict() {
    let (_server, root, cl) = fixture("dav");
    let ctrl = Control::default();
    ctrl.configure(
        &crate::performance::Policy {
            preset: crate::performance::Preset::Game,
            upload_mib: 4,
            download_mib: 8,
            ..Default::default()
        },
        &crate::store::Job::default(),
    );
    let mut j = job(&root);
    let remote = root.0.join("网盘/数据");
    let file = remote.join("中文 空格/文件.bin");
    let plan = cl.preview(&j, &ctrl).unwrap();
    assert_eq!(plan.total_bytes, 5);
    assert!(!file.exists());
    cl.execute(&plan, &ctrl).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"hello");
    assert_eq!(ctrl.progress().0, 1);
    let mut quick = j.clone();
    quick.verify = false;
    let (tree, _, _) = cl.inventory(&quick, &ctrl, None, false).unwrap();
    let cache = index::Cache::new(&cl, &quick);
    assert!(tree.values().any(|pair| !pair.dir && cache.matches(pair)));
    assert!(cl.preview(&j, &ctrl).unwrap().items.is_empty());
    assert!(cl.execute(&plan, &ctrl).is_err());
    let mut download = j.clone();
    download.source = j.target.clone();
    download.target = root.0.join("还原").to_str().unwrap().into();
    let plan = cl.preview(&download, &ctrl).unwrap();
    cl.execute(&plan, &ctrl).unwrap();
    assert_eq!(
        fs::read(root.0.join("还原/中文 空格/文件.bin")).unwrap(),
        b"hello"
    );
    fs::write(&file, b"world").unwrap();
    set_time(&file, 1_700_000_000);
    set_time(
        &Path::new(&j.source).join("中文 空格/文件.bin"),
        1_700_000_000,
    );
    j.mode = JobMode::TwoWay;
    let mut plan = cl.preview(&j, &ctrl).unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    assert!(cl.execute(&plan, &ctrl).is_err());
    plan.resolve(0, true);
    cl.execute(&plan, &ctrl).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"hello");
    let generations = || {
        fs::read_dir(remote.join(".FileFlowTrash"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(
        fs::read(generations()[0].path().join("中文 空格/文件.bin")).unwrap(),
        b"world"
    );
    fs::write(remote.join("extra.txt"), b"old").unwrap();
    fs::write(remote.join("keep.tmp"), b"ignore").unwrap();
    j.mode = JobMode::Mirror;
    let plan = cl.preview(&j, &ctrl).unwrap();
    assert_eq!(plan.quarantines, 1);
    // Simulate a change between transfer completion and mirror isolation.
    let (before, _, _) = cl.inventory(&j, &ctrl, None, false).unwrap();
    let appeared = Path::new(&j.source).join("extra.txt");
    fs::write(&appeared, b"arrived").unwrap();
    assert!(cl.recheck(&plan, &before, &BTreeSet::new(), &ctrl).is_err());
    assert_eq!(fs::read(remote.join("extra.txt")).unwrap(), b"old");
    fs::remove_file(appeared).unwrap();
    cl.execute(&plan, &ctrl).unwrap();
    assert!(generations()
        .iter()
        .any(|d| fs::read(d.path().join("extra.txt")).is_ok_and(|b| b == b"old")));
    assert!(!remote.join("extra.txt").exists());
    assert!(remote.join("keep.tmp").exists());
    assert!(cl.preview(&j, &ctrl).unwrap().items.is_empty());
    cl.remove("演示云", &ctrl).unwrap();
    assert!(cl.list_remotes(&ctrl).unwrap().is_empty());
}

#[test]
fn bridge_refuses_injection_and_unresolved_locations() {
    let remotes = vec!["云端".to_string()];
    for invalid in [
        ":local:/",
        "--help",
        "C:",
        "--config=cmd:dir",
        "云端:folder/../root",
        "云端:/test\nfile",
        "云端:/a\\b",
        "云端:PRN.txt",
        "云端:alt:stream",
        "unknown:dir",
    ] {
        assert!(parse_remote(invalid, &remotes).is_err(), "{invalid}");
    }
    assert!(parse_remote("云端:/中文 目录", &remotes).is_ok());
}

fn other_service(protocol: &str) {
    let root = Scratch::new(protocol);
    let server_dir = root.0.join("service");
    fs::create_dir_all(server_dir.join("bucket")).unwrap();
    let client = Client::new(&root.0, "fileflow-temporary-test-password").unwrap();
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut cmd = client.command();
    cmd.args(["serve", protocol, "--dir-cache-time=0s"])
        .arg(&server_dir)
        .arg("--addr")
        .arg(addr.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if protocol == "s3" {
        cmd.env("RCLONE_AUTH_KEY", "\"demo,example-only-password\"");
    } else {
        cmd.arg("--user=demo")
            .env("RCLONE_PASS", "example-only-password");
        if protocol == "sftp" {
            let authorized_keys = root.0.join("empty");
            fs::write(&authorized_keys, b"").unwrap();
            cmd.arg("--authorized-keys").arg(authorized_keys);
        }
    }
    let mut server = Server(cmd.spawn().unwrap());
    let start = Instant::now();
    while TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_err() {
        assert!(
            server.0.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(30)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let ctrl = Control::default();
    let host = if protocol == "s3" {
        format!("http://{addr}/")
    } else {
        "127.0.0.1".into()
    };
    let mut form = Client::sample(protocol, "example", &host, "demo", "example-only-password");
    form.port = addr.port().to_string();
    if protocol == "sftp" {
        let keys = root.0.join("rclone-cache/serve-sftp");
        form.host_keys = ["id_rsa.pub", "id_ecdsa.pub", "id_ed25519.pub"]
            .map(|f| fs::read_to_string(keys.join(f)).unwrap().trim().to_string())
            .join(",");
    }
    client.create(&form, &ctrl).unwrap();
    let mut j = job(&root);
    j.target = "example:bucket".into();
    let p = client.preview(&j, &ctrl).unwrap();
    client.execute(&p, &ctrl).unwrap();
    j.source = j.target;
    let local = root.0.join("download");
    j.target = local.to_str().unwrap().into();
    let p = client.preview(&j, &ctrl).unwrap();
    client.execute(&p, &ctrl).unwrap();
    assert_eq!(
        fs::read(local.join("中文 空格/文件.bin")).unwrap(),
        b"hello"
    );
}

#[test]
fn sftp_loopback() {
    other_service("sftp");
}
#[test]
fn fxp_opt_in_is_independent_and_removed_with_plain_ftp_account() {
    let root = Scratch::new("FXP");
    let client = Client::new(&root.0, "fileflow-temporary-test-password").unwrap();
    let ctrl = Control::default();
    let mut profile = Client::sample("ftp", "送端", "127.0.0.1", "fixture", "fixture-only");
    profile.allow_fxp = true;
    profile.port = "34254".into();
    client.create(&profile, &ctrl).unwrap();
    let profiles = client.connections(&ctrl).unwrap();
    let id = profiles.fxp("送端").unwrap();
    let vault = root.0.join(format!("ftp-{id}.dpapi"));
    assert!(vault.exists());
    let mut destination = Client::sample("ftpes", "收端", "127.0.0.1", "fixture", "fixture-only");
    destination.port = "34255".into();
    client.create(&destination, &ctrl).unwrap();
    let mut j = job(&root);
    j.source = "送端:a".into();
    j.target = "收端:b".into();
    assert!(fxp::Pair::load(&client, &client.connections(&ctrl).unwrap(), &j).is_err());
    client.remove("收端", &ctrl).unwrap();
    profile.port = "34255".into();
    profile.name = "收端".into();
    client.create(&profile, &ctrl).unwrap();
    fxp::Pair::load(&client, &client.connections(&ctrl).unwrap(), &j).unwrap();
    client.remove("送端", &ctrl).unwrap();
    assert!(!vault.exists());
}

#[test]
fn ftp_loopback() {
    other_service("ftp");
}
#[test]
fn s3_loopback() {
    other_service("s3");
}
#[test]
#[cfg(windows)]
fn pause_resume_cancel_only_our_transfer() {
    use std::{sync::mpsc, thread};
    let root = Scratch::new("pause");
    let cl = Client::new(&root.0, "fileflow-temporary-test-password").unwrap();
    let source = root.0.join("src");
    fs::create_dir(&source).unwrap();
    let size = 3 * 1024 * 1024;
    fs::write(source.join("item"), vec![42u8; size]).unwrap();
    for cancel in [false, true] {
        let target = root.0.join(if cancel { "cancel" } else { "completed" });
        let ctrl = Control::default();
        ctrl.pause(!cancel);
        let (tx, rx) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                let result = cl.run(
                    &ctrl,
                    &[
                        "copy",
                        source.to_str().unwrap(),
                        target.to_str().unwrap(),
                        "--bwlimit=1Mi",
                    ],
                    &[],
                    Some(process::Batch {
                        action: FWD,
                        files: 0,
                        bytes: 0,
                        count: 1,
                        size: size as u64,
                    }),
                    |_| Ok(()),
                );
                let _ = tx.send(result);
            });
            if cancel {
                let start = Instant::now();
                while ctrl.progress().1 == 0 && start.elapsed() < Duration::from_secs(25) {
                    thread::sleep(Duration::from_millis(50));
                }
                ctrl.cancel();
                assert!(ctrl.progress().1 > 0);
            } else {
                thread::sleep(Duration::from_millis(400));
                let before = ctrl.progress();
                let started_while_paused = target.exists();
                ctrl.pause(false);
                assert_eq!(before.1, 0);
                assert!(!started_while_paused);
            }
            // Parallel loopback tests also start connector processes. Allow
            // startup contention, but do not relax the cancellation deadline.
            let timeout = Duration::from_secs(if cancel { 10 } else { 30 });
            let result = rx.recv_timeout(timeout).unwrap_or_else(|e| {
                let progress = ctrl.progress();
                ctrl.cancel();
                panic!("transfer timeout (cancel={cancel}, progress={progress:?}): {e}");
            });
            assert_eq!(result.is_err(), cancel);
        });
        assert_eq!(target.join("item").exists(), !cancel);
    }
}

#[test]
fn webdav_single_file_and_local_versions() {
    let (_server, root, cl) = fixture("one");
    let ctrl = Control::default();
    let mut j = job(&root);
    let extra = Path::new(&j.source).join("文件.bin");
    fs::write(&extra, b"picked").unwrap();
    j.source = extra.to_str().unwrap().into();
    let p = cl.preview(&j, &ctrl).unwrap();
    assert_eq!(p.items.len(), 1);
    cl.execute(&p, &ctrl).unwrap();
    assert!(ctrl
        .recent(16)
        .iter()
        .any(|row| { row.name == "文件.bin" && row.action == FWD && row.status == "已完成" }));
    assert_eq!(
        cl.list("演示云:数据", &ctrl).unwrap(),
        vec![("文件.bin".into(), false, 6)]
    );
    let restored = root.0.join("恢复");
    fs::create_dir(&restored).unwrap();
    j.source = "演示云:数据/文件.bin".into();
    j.target = restored.to_str().unwrap().into();
    j.file = true;
    let p = cl.preview(&j, &ctrl).unwrap();
    assert_eq!(p.items.len(), 1);
    cl.execute(&p, &ctrl).unwrap();
    assert_eq!(fs::read(restored.join("文件.bin")).unwrap(), b"picked");
    j.source = "演示云:数据".into();
    j.file = false;
    j.mode = JobMode::Mirror;
    j.verify = false;
    fs::write(restored.join("文件.bin"), b"old").unwrap();
    fs::write(restored.join("extra.txt"), b"extra").unwrap();
    let p = cl.preview(&j, &ctrl).unwrap();
    assert_eq!((p.overwrites, p.quarantines), (1, 1));
    cl.execute(&p, &ctrl).unwrap();
    let generation = fs::read_dir(restored.join(".FileFlowTrash"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(fs::read(generation.join("文件.bin")).unwrap(), b"old");
    assert_eq!(fs::read(generation.join("extra.txt")).unwrap(), b"extra");
    assert_eq!(fs::read(restored.join("文件.bin")).unwrap(), b"picked");
}

#[test]
fn webdav_compressed_and_encrypted_folders_round_trip() {
    let (_server, root, cl) = fixture("crypt");
    let ctrl = Control::default();
    for (kind, name, folder) in [("crypt", "保险箱", "安全"), ("compress", "压缩盘", "归档")]
    {
        let form = Client::sample(
            kind,
            name,
            &format!("演示云:{folder}"),
            "",
            "fixture-only-123",
        );
        cl.create(&form, &ctrl).unwrap();
        let mut j = job(&root);
        j.target = format!("{name}:子目录");
        let p = cl.preview(&j, &ctrl).unwrap();
        cl.execute(&p, &ctrl).unwrap();
        assert!(!root
            .0
            .join(format!("网盘/{folder}/子目录/中文 空格/文件.bin"))
            .exists());
        j.source = j.target;
        let local = root.0.join(name);
        j.target = local.to_str().unwrap().into();
        let p = cl.preview(&j, &ctrl).unwrap();
        cl.execute(&p, &ctrl).unwrap();
        assert_eq!(
            fs::read(local.join("中文 空格/文件.bin")).unwrap(),
            b"hello"
        );
    }
}

#[test]
fn saved_profiles_use_persisted_labels_and_keep_previous_accounts() {
    let root = Scratch::new("连接列表");
    let cl = Client::new(&root.0, "fixture-key").unwrap();
    let c = Control::default();
    for (alias, kind) in [("测试文档", "jianguoyun"), ("测试数据", "s3")] {
        let form = Client::sample(kind, alias, "", "example@example.invalid", "fixture-only");
        cl.create(&form, &c).unwrap();
        let before = fs::read(&cl.config).unwrap();
        assert!(cl.create(&form, &c).is_err());
        assert_eq!(before, fs::read(&cl.config).unwrap());
    }
    let profiles = cl.profiles(&c).unwrap();
    assert_eq!(profiles.len(), 2);
    assert!(profiles
        .iter()
        .any(|(n, k)| n == "测试数据" && *k == Form::label("s3")));
    assert!(profiles
        .iter()
        .any(|(n, k)| n == "测试文档" && *k == Form::label("jianguoyun")));
    assert!(!fs::read_dir(&root.0)
        .unwrap()
        .flatten()
        .any(|f| f.file_name().to_string_lossy().starts_with("authorize-")));
}
