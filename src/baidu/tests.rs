use super::*;
use md5::{Digest, Md5};
use std::{
    cell::RefCell,
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    thread::{self, JoinHandle},
    time::Instant,
};

thread_local! {
    static SERVER: RefCell<Option<String>> = const { RefCell::new(None) };
}
pub(super) fn endpoint() -> Option<String> {
    SERVER.with(|v| v.borrow().clone())
}

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "FileFlow 百度测试 {:016x}",
            getrandom::u64().unwrap()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Reply {
    status: u16,
    headers: String,
    body: Vec<u8>,
    advertised: usize,
    until_next: bool,
}
impl Reply {
    fn json(v: Value) -> Self {
        let body = v.to_string().into_bytes();
        Self {
            status: 200,
            headers: "Content-Type: application/json".into(),
            advertised: body.len(),
            body,
            until_next: false,
        }
    }
    fn range(bytes: &[u8], start: usize, size: usize) -> Self {
        Self {
            status: 206,
            headers: format!("Content-Range: bytes {start}-{}/{size}", size - 1),
            advertised: size - start,
            body: bytes.to_vec(),
            until_next: false,
        }
    }
    fn redirect(to: &str) -> Self {
        Self {
            status: 302,
            headers: format!("Location: {to}"),
            advertised: 0,
            body: vec![],
            until_next: false,
        }
    }
}

fn test_client() -> Client {
    Client::new(Credentials {
        app_name: "同步".into(),
        client_id: "app".into(),
        client_secret: "secret-placeholder".into(),
        access_token: "old-placeholder".into(),
        refresh_token: "refresh-placeholder".into(),
        expires_at: 0,
    })
    .unwrap()
}

// 真实 reqwest HTTP 编解码，仅回环监听，绝不访问百度账号。
fn serve(
    count: usize,
    script: impl FnMut(usize, &str, &[u8]) -> Reply + Send + 'static,
) -> (Client, JoinHandle<()>) {
    serve_until(count, Default::default(), script)
}

fn serve_until(
    count: usize,
    stop: Arc<AtomicBool>,
    mut script: impl FnMut(usize, &str, &[u8]) -> Reply + Send + 'static,
) -> (Client, JoinHandle<()>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let mut client = test_client();
    client.local_server = Some(format!("http://{}", server.local_addr().unwrap()));
    client.http = Http::builder()
        .user_agent("pan.baidu.com")
        .timeout(Duration::from_secs(8))
        .no_proxy()
        .redirect(Policy::none())
        .build()
        .unwrap();
    let task = thread::spawn(move || {
        let mut held = None;
        for i in 0..count {
            let start = Instant::now();
            let socket = loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                match server.accept() {
                    Ok((socket, _)) => break socket,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && start.elapsed().as_secs() < 8 =>
                    {
                        thread::sleep(Duration::from_millis(2))
                    }
                    Err(e) => panic!("missing HTTP request {i}: {e}"),
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(8)))
                .unwrap();
            let mut r = BufReader::new(&socket);
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                assert!(r.read_line(&mut head).unwrap() > 0);
            }
            assert!(head.to_lowercase().contains("user-agent: pan.baidu.com"));
            let len = head
                .lines()
                .find_map(|s| {
                    s.to_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse::<usize>()
                        .ok()
                })
                .unwrap_or_default();
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            let reply = script(i, &head, &body);
            if reply.until_next {
                assert!(held.is_none());
                held = Some((socket, reply));
                continue;
            }
            for (mut connection, answer) in std::iter::once((socket, reply)).chain(held.take()) {
                write!(
                    connection,
                    "HTTP/1.1 {} Test\r\nConnection: close\r\nContent-Length: {}\r\n{}\r\n\r\n",
                    answer.status, answer.advertised, answer.headers
                )
                .unwrap();
                let _ = connection.write_all(&answer.body);
            }
        }
        assert!(held.is_none());
    });
    (client, task)
}

#[test]
fn oauth_path_and_size_limits() {
    let u = Url::parse(&authorize_url("中文 id&x").unwrap()).unwrap();
    let pairs = u.query_pairs().collect::<std::collections::HashMap<_, _>>();
    assert_eq!(pairs["client_id"], "中文 id&x");
    assert_eq!(pairs["scope"], "basic,netdisk");
    assert_eq!(pairs["redirect_uri"], "oob");
    assert!(exchange("", "", "").is_err());
    let c = test_client();
    assert!(c.validate_writable("/apps/同步/文件夹").is_ok());
    for path in [
        "/",
        "/apps/同步2",
        "/apps/同步/../越界",
        "/apps/同步//a",
        "/apps/同步/a\\b",
        "apps/同步",
    ] {
        assert!(c.validate_writable(path).is_err());
    }
    assert!(validate_upload_size(0).is_err());
    for size in [
        1,
        (4 << 20) - 1,
        4 << 20,
        (4 << 20) + 1,
        4 << 30,
        (4 << 30) + 1,
        10 << 30,
        (10 << 30) + 1,
        20 << 30,
    ] {
        assert!(validate_upload_size(size).is_ok());
    }
    assert!(validate_upload_size((20 << 30) + 1).is_err());
    let ctrl = Control::default();
    ctrl.cancel();
    assert!(c.list("/", &ctrl).unwrap_err().contains("取消"));
}

#[test]
fn temporary_gateway_error_retries_and_membership_limits_are_checked_before_writes() {
    let (client, server) = serve(4, |i, h, _| {
        assert!(h.contains("method=uinfo"));
        let mut reply = Reply::json(json!({"errno":0,"uk":123,"vip_type":i.saturating_sub(1)}));
        if i == 0 {
            reply.status = 503;
        }
        reply
    });
    assert!(client.validate_size((4 << 30) + 1).is_err());
    for gib in [4u64, 10, 20] {
        assert_eq!(client.account_id(&Control::default()).unwrap(), 123);
        assert!(client.validate_size(gib << 30).is_ok());
        assert!(client
            .clone()
            .validate_size((gib << 30) + 1)
            .unwrap_err()
            .contains(&format!("{gib} GB")));
    }
    server.join().unwrap();
}

#[test]
fn ambiguous_create_failure_is_not_replayed() {
    let (client, server) = serve(2, |i, h, _| {
        assert!(h.contains("method=create"));
        let mut reply = Reply::json(json!({"errno":0,"isdir":1,"path":ROOT}));
        if i == 1 {
            reply.status = 503;
        }
        reply
    });
    let error = client
        .mkdir("/apps/同步/子目录", &Control::default())
        .unwrap_err();
    assert!(error.contains("503"));
    server.join().unwrap();
}

const SAMPLE: &[u8] = b"FileFlow fixture";
const NAME: &str = "文档 测试.txt";
const ROOT: &str = "/apps/同步";

/// 只存一个文件的测试网盘。入口是实际的任务预览、凭据解密、二次扫描和执行。
struct Fixture {
    dir: Scratch,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        SERVER.with(|v| v.replace(None));
        self.stop.store(true, Ordering::Release);
        let joined = self.thread.take().unwrap().join();
        if !thread::panicking() {
            joined.unwrap();
        }
    }
}
impl Fixture {
    fn mocked(script: impl FnMut(usize, &str, &[u8]) -> Reply + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (client, thread) = serve_until(120, stop.clone(), script);
        let dir = Scratch::new();
        let mut vault = crate::store::Vault::default();
        vault.account = 123;
        vault.baidu = Some(client.credentials());
        vault.save(&dir.0).unwrap();
        SERVER.with(|v| v.replace(client.local_server));
        Self {
            dir,
            stop,
            thread: Some(thread),
        }
    }
    fn new(mut exists: bool, broken: bool) -> Self {
        Self::mocked(move |_, h, body| {
            let size = SAMPLE.len();
            let row = json!({"errno":0,"path":format!("{ROOT}/{NAME}"),"fs_id":51,"isdir":0,"size":size,
                "local_mtime":1700000000,"md5":"mock-version","dlink":"https://d.pcs.baidu.com/file/key?sign=mock"});
            if h.contains("method=uinfo") {
                Reply::json(json!({"errno":0,"uk":123,"vip_type":0}))
            } else if h.contains("method=list") {
                Reply::json(json!({"errno":0,"list":if exists {vec![row]} else {vec![]}}))
            } else if h.contains("method=filemetas") {
                assert!(exists);
                Reply::json(json!({"errno":0,"list":[row]}))
            } else if body.starts_with(b"method=filemetas") {
                assert!(exists);
                Reply::json(json!({"errno":0,"info":[row]}))
            } else if h.contains("GET /file/key?") {
                if broken {
                    Reply::range(&SAMPLE[..4], 0, size)
                } else {
                    Reply::range(SAMPLE, 0, size)
                }
            } else if h.contains("method=precreate") {
                assert!(!exists);
                Reply::json(json!({"errno":0,"uploadid":"demo","block_list":[]}))
            } else if h.contains("method=locateupload") {
                Reply::json(json!({"error_code":0,"host":"c.pcs.baidu.com"}))
            } else if h.contains("method=upload") {
                assert!(body.windows(size).any(|s| s == SAMPLE));
                Reply::json(json!({"md5":format!("{:x}",Md5::digest(SAMPLE))}))
            } else if h.contains("method=create") {
                if std::str::from_utf8(body).unwrap().contains("isdir=1") {
                    Reply::json(json!({"errno":0,"path":ROOT,"isdir":1}))
                } else {
                    assert!(!exists);
                    exists = true;
                    Reply::json(row)
                }
            } else {
                panic!("unexpected fixture request")
            }
        })
    }
    fn remote(&self, single: bool) -> crate::store::End {
        crate::store::End {
            kind: crate::store::Kind::Baidu,
            file: single,
            path: if single {
                format!("{ROOT}/{NAME}")
            } else {
                ROOT.into()
            },
        }
    }
}

type MockRows = Arc<Mutex<std::collections::BTreeMap<String, Value>>>;

// 通过真实路径和请求表单维护虚拟目录结构，任一错误父目录、重复创建和越界都使测试失败。
fn directory_fixture() -> (Fixture, MockRows) {
    directory_fixture_with(|_| None)
}

fn directory_fixture_with(
    mut intercept: impl FnMut(&std::collections::HashMap<String, String>) -> Option<Reply>
        + Send
        + 'static,
) -> (Fixture, MockRows) {
    let state = MockRows::default();
    state
        .lock()
        .unwrap()
        .insert(ROOT.into(), json!({"path":ROOT,"isdir":1,"fs_id":1}));
    let rows = state.clone();
    let fixture = Fixture::mocked(move |i, head, body| {
        let address = Url::parse(&format!(
            "http://localhost{}",
            head.split_whitespace().nth(1).unwrap()
        ))
        .unwrap();
        let mut params = address
            .query_pairs()
            .into_owned()
            .collect::<std::collections::HashMap<_, _>>();
        if let Some(id) = address.path().strip_prefix("/fixture/") {
            let id: u64 = id.parse().unwrap();
            let rows = rows.lock().unwrap();
            let row = rows.values().find(|row| row["fs_id"] == id).unwrap();
            let len = row["size"].as_u64().unwrap() as usize;
            return Reply::range(&SAMPLE[..len], 0, len);
        }
        if params.get("method").is_none_or(|s| s != "upload") {
            let form = Url::parse(&format!(
                "http://localhost/?{}",
                std::str::from_utf8(body).unwrap()
            ))
            .unwrap();
            params.extend(form.query_pairs().into_owned());
        }
        if let Some(reply) = intercept(&params) {
            return reply;
        }
        let mut rows = rows.lock().unwrap();
        match params["method"].as_str() {
            "uinfo" => Reply::json(json!({"errno":0,"uk":123,"vip_type":0})),
            "list" => {
                let dir = &params["dir"];
                if !rows.contains_key(dir) {
                    return Reply::json(json!({"errno":-9}));
                }
                let mut list = vec![];
                for (name, row) in rows.iter() {
                    if path_parts(name).unwrap().0 == dir {
                        list.push(row);
                    }
                }
                Reply::json(json!({"errno":0,"list":list}))
            }
            "filemetas" if params.contains_key("fsids") => {
                let ids: Vec<u64> = serde_json::from_str(&params["fsids"]).unwrap();
                let list = ids
                    .into_iter()
                    .map(|id| {
                        let mut row = rows
                            .values()
                            .find(|row| row["fs_id"] == id)
                            .unwrap()
                            .clone();
                        if params.get("dlink").is_some_and(|v| v == "1") {
                            row["dlink"] =
                                json!(format!("https://d.pcs.baidu.com/fixture/{id}?sign=mock"));
                        }
                        row
                    })
                    .collect::<Vec<_>>();
                Reply::json(json!({"errno":0,"list":list}))
            }
            "filemetas" => {
                let names: Vec<String> = serde_json::from_str(&params["target"]).unwrap();
                Reply::json(json!({"errno":0,"info":[rows[&names[0]]]}))
            }
            "create" => {
                let path = &params["path"];
                assert!(path.starts_with(&format!("{ROOT}/")) || path == ROOT);
                assert_eq!(params["rtype"], "0");
                if rows.contains_key(path) {
                    return Reply::json(json!({"errno":-8}));
                }
                assert_eq!(rows[path_parts(path).unwrap().0]["isdir"], 1);
                let isdir = params["isdir"].parse::<u32>().unwrap();
                let mut row = json!({"errno":0,"path":path,"fs_id":i+2,"isdir":isdir});
                if isdir == 0 {
                    row["size"] = json!(params["size"].parse::<u64>().unwrap());
                    row["local_mtime"] = json!(params["local_mtime"].parse::<u64>().unwrap());
                    row["md5"] = json!("version");
                }
                rows.insert(path.clone(), row.clone());
                Reply::json(row)
            }
            "precreate" => {
                assert_eq!(rows[path_parts(&params["path"]).unwrap().0]["isdir"], 1);
                assert!(!rows.contains_key(&params["path"]));
                Reply::json(json!({"errno":0,"uploadid":i.to_string(),"block_list":[0]}))
            }
            "locateupload" => Reply::json(json!({"error_code":0,"host":"c.pcs.baidu.com"})),
            "upload" => {
                assert!(body.windows(SAMPLE.len()).any(|p| p == SAMPLE));
                Reply::json(json!({"md5":format!("{:x}",Md5::digest(SAMPLE))}))
            }
            "filemanager" => {
                assert_eq!(params["opera"], "move");
                assert_eq!(params["ondup"], "fail");
                let items: Vec<Value> = serde_json::from_str(&params["filelist"]).unwrap();
                let from = items[0]["path"].as_str().unwrap();
                let dest = items[0]["dest"].as_str().unwrap();
                let name = items[0]["newname"].as_str().unwrap();
                let to = format!("{dest}/{name}");
                assert_eq!(rows[dest]["isdir"], 1);
                assert!(!rows.contains_key(&to));
                let mut row = rows.remove(from).unwrap();
                row["path"] = json!(to);
                rows.insert(to, row);
                Reply::json(json!({"errno":0,"info":[{"errno":0,"path":from}]}))
            }
            _ => panic!("unexpected fixture method"),
        }
    });
    (fixture, state)
}

#[test]
fn http_400_retry_rechecks_only_failed_paths_and_their_parent() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    let retrying = Arc::new(AtomicBool::new(false));
    let second = retrying.clone();
    let listings = Arc::new(Mutex::new(Vec::new()));
    let visited = listings.clone();
    let failed = "资源/失败.bin";
    let (f, rows) = directory_fixture_with(move |params| {
        let second = second.load(Ordering::Acquire);
        match params["method"].as_str() {
            "list" if second => visited.lock().unwrap().push(params["dir"].clone()),
            "precreate" if !second && params["path"] == format!("{ROOT}/{failed}") => {
                let mut reply = Reply::json(json!({
                    "error_code":"31023",
                    "error_msg":"private.invalid?access_token=old-placeholder"
                }));
                reply.status = 400;
                return Some(reply);
            }
            "precreate" if second => assert_eq!(params["path"], format!("{ROOT}/{failed}")),
            _ => (),
        }
        None
    });
    let root = f.dir.path("纹理");
    fs::create_dir_all(root.join("资源")).unwrap();
    for name in [failed, "资源/已完成.bin", "另一个目录.bin"] {
        fs::write(root.join(name), SAMPLE).unwrap();
    }
    let job = Job {
        source: End::local(root.display().to_string()),
        target: f.remote(false),
        mode: JobMode::TwoWay,
        workers: 2,
        ..Default::default()
    };
    let ctrl = Control::default();
    let plan = cloud::preview(&f.dir.0, &job, &ctrl).unwrap();
    assert_eq!(plan.len(), 3);
    assert!(plan.execute(&f.dir.0, &job, &ctrl).is_err());
    let errors = ctrl.errors().join("\n");
    assert!(
        errors.contains("HTTP 400")
            && errors.contains("31023")
            && errors.contains("预创建上传")
            && errors.contains(failed),
        "{errors}"
    );
    assert!(!errors.contains("private.invalid") && !errors.contains("old-placeholder"));
    let names = ctrl.take_failed_paths().unwrap();
    assert_eq!(names, [failed]);
    assert_eq!(ctrl.progress().0, 2);
    assert_eq!(ctrl.progress().3, 1);
    retrying.store(true, Ordering::Release);
    fs::write(root.join("资源/稍后新增.bin"), SAMPLE).unwrap();
    let ctrl = Control::default();
    let plan = cloud::preview_retry(&f.dir.0, &job, &names, &ctrl).unwrap();
    assert_eq!(plan.len(), 1);
    assert!(plan.is_retry());
    plan.execute(&f.dir.0, &job, &ctrl).unwrap();
    assert_eq!(ctrl.progress().0, 1);
    assert_eq!(ctrl.progress().3, 0);
    assert!(ctrl.take_failed_paths().unwrap().is_empty());
    // Preview visits the failed parent once. Execution does not relist it.
    assert_eq!(*listings.lock().unwrap(), vec![format!("{ROOT}/资源")]);
    let rows = rows.lock().unwrap();
    assert!(rows.contains_key(&format!("{ROOT}/{failed}")));
    assert!(!rows.contains_key(&format!("{ROOT}/资源/稍后新增.bin")));
}

#[test]
fn directory_upload_creates_nested_paths_and_filters_multiple_files() {
    use crate::{
        cloud,
        store::{End, Job},
    };
    let (f, rows) = directory_fixture();
    let root = f.dir.path("目录源");
    let sub = root.join("新目录").join("资源 1");
    fs::create_dir_all(&sub).unwrap();
    fs::write(root.join("顶层.txt"), SAMPLE).unwrap();
    fs::write(sub.join("图片.bin"), SAMPLE).unwrap();
    fs::write(sub.join("文件.txt"), SAMPLE).unwrap();
    fs::write(sub.join("不传.tmp"), b"ignored").unwrap();
    let job = Job {
        source: End::local(root.display().to_string()),
        target: f.remote(false).child("全新目标"),
        include: "顶层.txt\n图片.bin\n文件.txt".into(),
        workers: 3,
        ..Default::default()
    };
    let ctrl = Control::default();
    let plan = cloud::preview(&f.dir.0, &job, &ctrl).unwrap();
    assert_eq!(plan.len(), 3);
    assert_eq!(plan.bytes, 3 * SAMPLE.len() as u64);
    assert_eq!(rows.lock().unwrap().len(), 1);
    let run = plan.execute(&f.dir.0, &job, &ctrl);
    assert!(run.is_ok(), "{run:?} {:?}", ctrl.errors());
    assert_eq!(ctrl.progress().0, 3);
    let activity = ctrl.recent(16);
    assert!(activity.iter().any(|row| {
        row.name == "顶层.txt" && row.action == "上传" && row.status == "已完成"
    }));
    {
        let map = rows.lock().unwrap();
        for file in [
            "顶层.txt",
            "新目录/资源 1/图片.bin",
            "新目录/资源 1/文件.txt",
        ] {
            assert_eq!(
                map[&format!("{ROOT}/全新目标/{file}")]["size"],
                SAMPLE.len()
            );
        }
        assert!(!map.keys().any(|s| s.ends_with(".tmp")));
    }
    assert_eq!(
        cloud::preview(&f.dir.0, &job, &Control::default())
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn directory_mirror_preserves_extra_remote_subtree_in_version_area() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    let (f, rows) = directory_fixture();
    let root = f.dir.path("镜像源");
    fs::create_dir(&root).unwrap();
    let folder = format!("{ROOT}/旧目录");
    let original = format!("{folder}/旧资料.txt");
    {
        let mut map = rows.lock().unwrap();
        map.insert(folder.clone(), json!({"path":folder,"isdir":1,"fs_id":500}));
        map.insert(
            original.clone(),
            json!({"path":original,"isdir":0,"size":9,"fs_id":501,"local_mtime":1720000000}),
        );
    }
    let job = Job {
        source: End::local(root.display().to_string()),
        target: f.remote(false),
        mode: JobMode::Mirror,
        ..Default::default()
    };
    assert!(cloud::preview(&f.dir.0, &job, &Control::default())
        .err()
        .unwrap()
        .contains("拒绝镜像"));
    fs::write(root.join(NAME), SAMPLE).unwrap();
    let ctrl = Control::default();
    let plan = cloud::preview(&f.dir.0, &job, &ctrl).unwrap();
    assert_eq!(plan.len(), 2);
    assert_eq!(plan.isolates, 1);
    assert!(rows.lock().unwrap().contains_key(&original));
    let run = plan.execute(&f.dir.0, &job, &ctrl);
    assert!(run.is_ok(), "{run:?} {:?}", ctrl.errors());
    assert_eq!(ctrl.progress().0, 2);
    {
        let map = rows.lock().unwrap();
        assert!(!map.contains_key(&original));
        assert!(map.contains_key(&format!("{ROOT}/{NAME}")));
        assert!(map.iter().any(
            |(path, row)| path.starts_with(&format!("{ROOT}/.FileFlowTrash/"))
                && path.ends_with("/旧目录/旧资料.txt")
                && row["fs_id"] == 501
        ));
    }
    assert!(!root.join("旧目录").exists());
    assert_eq!(
        cloud::preview(&f.dir.0, &job, &Control::default())
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn plan_single_upload_download_and_incremental_skip() {
    use crate::{
        cloud,
        store::{End, Job},
    };
    let f = Fixture::new(false, false);
    let path = f.dir.path(NAME);
    fs::write(&path, SAMPLE).unwrap();
    let up = Job {
        source: End::local(path.display().to_string()),
        target: f.remote(false),
        verify: true,
        ..Default::default()
    };
    let c = Control::default();
    let plan = cloud::preview(&f.dir.0, &up, &c).unwrap();
    assert_eq!(plan.len(), 1);
    assert_eq!(plan.bytes, SAMPLE.len() as u64);
    plan.execute(&f.dir.0, &up, &c).unwrap();
    assert_eq!(c.progress().0, 1);
    assert_eq!(
        cloud::preview(&f.dir.0, &up, &Control::default())
            .unwrap()
            .len(),
        0
    );
    let destination = f.dir.path("下载目录");
    let down = Job {
        source: f.remote(true),
        target: End::local(destination.display().to_string()),
        ..Default::default()
    };
    let c = Control::default();
    let plan = cloud::preview(&f.dir.0, &down, &c).unwrap();
    assert!(!destination.exists());
    plan.execute(&f.dir.0, &down, &c).unwrap();
    assert_eq!(fs::read(destination.join(NAME)).unwrap(), SAMPLE);
    assert_eq!(
        cloud::preview(&f.dir.0, &down, &Control::default())
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn download_rechecks_original_after_transfer_and_preserves_a_concurrent_edit() {
    let dir = Scratch::new();
    let path = dir.path("正在编辑.tga");
    let archive = crate::core::paths::root(&dir.path("归档.tga")).unwrap();
    fs::write(&path, b"old").unwrap();
    let stamp = fs::metadata(&path).unwrap().modified().unwrap();
    let edited = path.clone();
    let (client, server) = serve(2, move |i, head, _| {
        if i == 0 {
            assert!(head.contains("method=filemetas"));
            metadata(SAMPLE.len())
        } else {
            assert_eq!(fs::read(&edited).unwrap(), b"old");
            fs::write(&edited, b"edited-during-download").unwrap();
            Reply::range(SAMPLE, 0, SAMPLE.len())
        }
    });
    let err = client
        .download_to(
            &entry(SAMPLE.len() as u64),
            &path,
            &Control::default(),
            Some((&archive, 3, stamp)),
        )
        .unwrap_err();
    server.join().unwrap();
    assert!(err.contains("变化"), "{err}");
    assert_eq!(fs::read(path).unwrap(), b"edited-during-download");
    assert!(!archive.exists());
}

#[test]
fn download_replacement_checks_fsid_once_and_skips_rejected_path_stat() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    const STAMP: u64 = 1_700_000_000;
    for changed in [false, true] {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let f = Fixture::mocked(move |_, head, body| {
            let mut row = json!({
                "path": format!("{ROOT}/{NAME}"), "fs_id":51, "isdir":0, "size": SAMPLE.len(),
                "local_mtime":STAMP, "md5":"mock-version"
            });
            let mut calls = seen.lock().unwrap();
            if head.contains("method=uinfo") {
                Reply::json(json!({"errno":0,"uk":123}))
            } else if head.contains("method=list") {
                calls.push("list");
                Reply::json(json!({"errno":0,"list":[row]}))
            } else if body.starts_with(b"method=filemetas") {
                calls.push("legacy-post");
                let mut reply = Reply::json(json!({"errno":3}));
                reply.status = 400;
                reply
            } else if head.starts_with("GET /rest/2.0/xpan/multimedia?") {
                calls.push("metadata");
                let url = Url::parse(&format!(
                    "http://localhost{}",
                    head.split_whitespace().nth(1).unwrap()
                ))
                .unwrap();
                let params = url
                    .query_pairs()
                    .collect::<std::collections::HashMap<_, _>>();
                assert_eq!(params["method"], "filemetas");
                assert_eq!(params["fsids"], "[51]");
                assert_eq!(params["dlink"], "1");
                row["dlink"] = json!("https://d.pcs.baidu.com/file/key?sign=mock");
                if changed {
                    // Same path, id, size and digest. A newer timestamp alone invalidates the plan.
                    row["local_mtime"] = json!(STAMP + 1);
                }
                Reply::json(json!({"errno":0,"list":[row]}))
            } else {
                calls.push("download");
                assert!(head.starts_with("GET /file/key?"));
                Reply::range(SAMPLE, 0, SAMPLE.len())
            }
        });
        let root = f.dir.path("纹理目录");
        fs::create_dir(&root).unwrap();
        let file = root.join(NAME);
        fs::write(&file, b"old-local").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(STAMP - 1))
            .unwrap();
        let job = Job {
            source: End::local(root.display().to_string()),
            target: f.remote(false),
            mode: JobMode::TwoWay,
            ..Default::default()
        };
        let ctrl = Control::default();
        let plan = cloud::preview(&f.dir.0, &job, &ctrl).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan.row(0).0, "下载并替换");
        let result = plan.execute(&f.dir.0, &job, &ctrl);
        let mut expected = vec!["list", "metadata"];
        if changed {
            assert!(result.is_err());
            assert_eq!(ctrl.take_failed_paths().unwrap(), [NAME]);
            assert_eq!(fs::read(&file).unwrap(), b"old-local");
        } else {
            assert!(result.is_ok(), "{result:?} {:?}", ctrl.errors());
            assert_eq!(fs::read(&file).unwrap(), SAMPLE);
            assert_eq!(
                fs::metadata(&file).unwrap().modified().unwrap(),
                UNIX_EPOCH + Duration::from_secs(STAMP)
            );
            expected.push("download");
        }
        assert_eq!(*calls.lock().unwrap(), expected);
    }
}

#[test]
fn plan_conflict_cannot_execute_and_failed_download_restores_old_file() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    let f = Fixture::new(true, true);
    let target = f.dir.path("已有目录");
    fs::create_dir(&target).unwrap();
    fs::write(target.join(NAME), b"original").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(target.join(NAME))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    let j = Job {
        source: f.remote(false),
        target: End::local(target.display().to_string()),
        mode: JobMode::TwoWay,
        verify: true,
        ..Default::default()
    };
    let c = Control::default();
    let mut plan = cloud::preview(&f.dir.0, &j, &c).unwrap();
    assert_eq!(plan.conflicts, vec![NAME]);
    assert!(plan.execute(&f.dir.0, &j, &c).is_err());
    plan.resolve(0, true);
    assert_eq!(plan.overwrites, 1);
    assert!(plan.execute(&f.dir.0, &j, &c).is_err());
    assert_eq!(c.progress().3, 1);
    assert_eq!(fs::read(target.join(NAME)).unwrap(), b"original");
}

#[test]
fn plan_skips_single_empty_upload_and_still_refuses_account_change() {
    use crate::{
        cloud,
        store::{End, Job, Vault},
    };
    let f = Fixture::new(false, false);
    let path = f.dir.path(NAME);
    fs::write(&path, []).unwrap();
    let j = Job {
        source: End::local(path.display().to_string()),
        target: f.remote(false),
        ..Default::default()
    };
    let c = Control::default();
    let empty = cloud::preview(&f.dir.0, &j, &c).unwrap();
    assert_eq!((empty.len(), empty.empty_skipped, empty.bytes), (0, 1, 0));
    empty.execute(&f.dir.0, &j, &c).unwrap();
    assert_eq!(c.progress().0, 0);
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    fs::write(&path, SAMPLE).unwrap();
    let c = Control::default();
    let plan = cloud::preview(&f.dir.0, &j, &c).unwrap();
    assert_eq!((plan.len(), plan.empty_skipped), (1, 0));
    let mut vault = Vault::load(&f.dir.0).unwrap();
    vault.account = 456;
    vault.save(&f.dir.0).unwrap();
    assert!(plan.execute(&f.dir.0, &j, &c).unwrap_err().contains("账号"));
}

#[test]
fn two_way_lists_independent_baidu_subdirectories_concurrently() {
    assert_parallel_directory_listing(crate::core::JobMode::TwoWay);
}

#[test]
fn one_way_lists_independent_baidu_subdirectories_concurrently() {
    assert_parallel_directory_listing(crate::core::JobMode::Backup);
}

fn assert_parallel_directory_listing(mode: crate::core::JobMode) {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    let visited = Arc::new(Mutex::new(Vec::new()));
    let seen = visited.clone();
    let (f, _) = directory_fixture_with(move |params| {
        if params["method"] != "list" {
            return None;
        }
        let dir = &params["dir"];
        let mut calls = seen.lock().unwrap();
        assert!(!calls.contains(dir));
        calls.push(dir.clone());
        if dir == ROOT {
            assert_eq!(calls.len(), 1);
            return Some(Reply::json(json!({"errno":0,"list":[
                {"path":format!("{ROOT}/甲"),"isdir":1,"fs_id":51},
                {"path":format!("{ROOT}/乙"),"isdir":1,"fs_id":52}
            ]})));
        }
        assert!(dir == &format!("{ROOT}/甲") || dir == &format!("{ROOT}/乙"));
        let mut page = Reply::json(json!({"errno":0,"list":[{
            "path":format!("{dir}/a.bin"), "isdir":0, "fs_id":100+calls.len(),
            "local_mtime":1700000000, "size":1
        }]}));
        // The loopback server holds the first child response until another
        // request arrives, with its bounded 8-second accept timeout.
        page.until_next = calls.len() == 2;
        Some(page)
    });
    let local = f.dir.path("并行枚举");
    fs::create_dir(&local).unwrap();
    let local = End::local(local.display().to_string());
    let remote = f.remote(false);
    let (source, target) = if mode == JobMode::TwoWay {
        (local, remote)
    } else {
        (remote, local)
    };
    let job = Job {
        source,
        target,
        mode,
        workers: 4,
        retries: 0,
        ..Default::default()
    };
    let ctrl = Control::default();
    ctrl.set_retries(0);
    let plan = cloud::preview(&f.dir.0, &job, &ctrl).unwrap();
    assert_eq!(visited.lock().unwrap().len(), 3);
    assert_eq!(plan.len(), 2);
    for path in ["甲/a.bin", "乙/a.bin"] {
        assert!((0..plan.len()).any(|i| plan.row(i) == ("下载", path, 1)));
    }
}

#[test]
fn pure_ref_session_files_are_optional_but_normal_documents_remain_visible() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    const ID: &str = "0123456789ABCDEF0123456789abcdef";
    let (f, rows) = directory_fixture();
    let local = f.dir.path("参考图");
    fs::create_dir(&local).unwrap();
    let lock = format!("{ID}.lock");
    let save = format!("{ID}_AutoSave.pur");
    for name in [&*lock, "普通.pur", "普通_AutoSave.pur", "普通.lock"] {
        fs::write(local.join(name), SAMPLE).unwrap();
    }
    let path = format!("{ROOT}/{save}");
    rows.lock().unwrap().insert(
        path.clone(),
        json!({
            "path":path, "fs_id":500, "isdir":0, "size":1, "local_mtime":1700000000
        }),
    );
    let mut job = Job {
        source: End::local(local.display().to_string()),
        target: f.remote(false),
        mode: JobMode::TwoWay,
        ..Default::default()
    };
    assert!(job.ignore_locks);
    for enabled in [true, false] {
        job.ignore_locks = enabled;
        let plan = cloud::preview(&f.dir.0, &job, &Control::default()).unwrap();
        let names = (0..plan.len())
            .map(|i| plan.row(i).1)
            .collect::<HashSet<_>>();
        for name in ["普通.pur", "普通_AutoSave.pur", "普通.lock"] {
            assert!(names.contains(name));
        }
        assert_eq!(plan.locks_skipped, if enabled { 2 } else { 0 });
        assert_eq!(names.contains(lock.as_str()), !enabled);
        assert_eq!(names.contains(save.as_str()), !enabled);
    }
}

#[test]
fn plan_skips_empty_and_lock_pairs_in_all_modes_and_executes_reverse_two_way_upload() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    let (f, rows) = directory_fixture();
    let source = f.dir.path("源");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("空文件.txt"), []).unwrap();
    fs::write(source.join(NAME), SAMPLE).unwrap();
    fs::write(source.join(".LoCK_本地"), SAMPLE).unwrap();
    let placeholder = format!("{ROOT}/空文件.txt");
    let remote_lock = format!("{ROOT}/.lock_云端");
    {
        let mut map = rows.lock().unwrap();
        map.insert(
            placeholder.clone(),
            json!({"path":placeholder,"fs_id":501,"isdir":0,"size":9}),
        );
        map.insert(
            remote_lock.clone(),
            json!({"path":remote_lock,"fs_id":502,"isdir":0,"size":2}),
        );
    }
    let mut j = Job {
        source: End::local(source.display().to_string()),
        target: f.remote(false),
        ..Default::default()
    };
    assert!(j.ignore_locks);
    for skip in [false, true] {
        j.skip_empty = skip;
        for mode in [
            JobMode::Backup,
            JobMode::Full,
            JobMode::Mirror,
            JobMode::TwoWay,
        ] {
            j.mode = mode;
            let plan = cloud::preview(&f.dir.0, &j, &Control::default()).unwrap();
            assert_eq!(
                (plan.empty_skipped, plan.locks_skipped, plan.protected),
                (1, 2, 0)
            );
            assert_eq!((plan.len(), plan.overwrites, plan.isolates), (1, 0, 0));
            assert!(plan.conflicts.is_empty());
            assert_eq!(plan.row(0), ("上传", NAME, SAMPLE.len() as u64));
            assert_eq!(plan.bytes, SAMPLE.len() as u64);
        }
    }
    j.mode = JobMode::TwoWay;
    j.skip_empty = false;
    j.ignore_locks = false;
    let all = cloud::preview(&f.dir.0, &j, &Control::default()).unwrap();
    assert_eq!((all.len(), all.empty_skipped, all.locks_skipped), (3, 1, 0));
    assert!((0..all.len()).any(|i| all.row(i) == ("上传", ".LoCK_本地", SAMPLE.len() as u64)));
    assert!((0..all.len()).any(|i| all.row(i) == ("下载", ".lock_云端", 2)));

    j.ignore_locks = true;
    std::mem::swap(&mut j.source, &mut j.target);
    let c = Control::default();
    let plan = cloud::preview(&f.dir.0, &j, &c).unwrap();
    assert_eq!((plan.empty_skipped, plan.locks_skipped), (1, 2));
    assert_eq!((plan.len(), plan.overwrites), (1, 0));
    assert!(plan.conflicts.is_empty());
    assert_eq!(plan.row(0), ("上传", NAME, SAMPLE.len() as u64));
    // 执行复查时旧锁已释放、新锁出现，普通文件仍应上传。
    fs::remove_file(source.join(".LoCK_本地")).unwrap();
    fs::write(source.join(".lock_新建"), SAMPLE).unwrap();
    plan.execute(&f.dir.0, &j, &c).unwrap();
    assert_eq!(c.progress().0, 1);
    assert_eq!(fs::metadata(source.join("空文件.txt")).unwrap().len(), 0);
    assert!(!source.join(".lock_云端").exists());
    assert_eq!(fs::read(source.join(".lock_新建")).unwrap(), SAMPLE);
    let map = rows.lock().unwrap();
    assert_eq!(map[&placeholder]["fs_id"], 501);
    assert_eq!(map[&remote_lock]["fs_id"], 502);
    assert_eq!(map[&format!("{ROOT}/{NAME}")]["size"], SAMPLE.len());
    assert!(!map.contains_key(&format!("{ROOT}/.lock_新建")));
    assert!(!map.contains_key(&format!("{ROOT}/.LoCK_本地")));
}

#[test]
fn mirror_protects_remote_files_when_only_empty_or_locked_sources_remain() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    let (f, rows) = directory_fixture();
    let root = f.dir.path("空镜像源");
    fs::create_dir(&root).unwrap();
    let job = Job {
        source: End::local(root.display().to_string()),
        target: f.remote(false),
        mode: JobMode::Mirror,
        ..Default::default()
    };
    for (id, name) in [(501, "资料.txt"), (502, "占位.txt"), (503, ".lock_共享")] {
        let path = format!("{ROOT}/{name}");
        rows.lock().unwrap().insert(
            path.clone(),
            json!({"path":path,"fs_id":id,"isdir":0,"size":9}),
        );
    }
    let before = rows.lock().unwrap().clone();
    // 仅目标有锁文件时，源仍然是真正的空目录。
    assert!(cloud::preview(&f.dir.0, &job, &Control::default())
        .err()
        .unwrap()
        .contains("拒绝镜像"));
    let lock = root.join(".lock_共享");
    fs::write(&lock, SAMPLE).unwrap();
    for (empty, protected) in [(0, 2), (1, 1)] {
        if empty == 1 {
            fs::remove_file(&lock).unwrap();
            fs::write(root.join("占位.txt"), []).unwrap();
        }
        let c = Control::default();
        let plan = cloud::preview(&f.dir.0, &job, &c).unwrap();
        assert_eq!(
            (plan.empty_skipped, plan.locks_skipped, plan.protected),
            (empty, 1, protected)
        );
        assert_eq!((plan.len(), plan.isolates, plan.overwrites), (0, 0, 0));
        assert!(plan.conflicts.is_empty());
        plan.execute(&f.dir.0, &job, &c).unwrap();
        assert_eq!(*rows.lock().unwrap(), before);
    }
}

#[test]
fn reverse_mirror_with_only_remote_lock_preserves_local_files() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    let (f, rows) = directory_fixture();
    let path = format!("{ROOT}/.lock_同步中");
    rows.lock().unwrap().insert(
        path.clone(),
        json!({"path":path,"fs_id":501,"isdir":0,"size":9}),
    );
    let local = f.dir.path("本地已有文件");
    fs::create_dir(&local).unwrap();
    fs::write(local.join(NAME), SAMPLE).unwrap();
    let job = Job {
        source: f.remote(false),
        target: End::local(local.display().to_string()),
        mode: JobMode::Mirror,
        ..Default::default()
    };
    let c = Control::default();
    let plan = cloud::preview(&f.dir.0, &job, &c).unwrap();
    assert_eq!(
        (
            plan.locks_skipped,
            plan.protected,
            plan.isolates,
            plan.len()
        ),
        (1, 1, 0, 0)
    );
    plan.execute(&f.dir.0, &job, &c).unwrap();
    assert_eq!(fs::read(local.join(NAME)).unwrap(), SAMPLE);
    assert!(!local.join(".lock_同步中").exists());
    assert!(!local.join(".FileFlowTrash").exists());
}

#[test]
fn one_way_download_can_still_replace_empty_local_file() {
    use crate::{
        cloud,
        store::{End, Job},
    };
    let f = Fixture::new(true, false);
    let local = f.dir.path("单向下载");
    fs::create_dir(&local).unwrap();
    fs::write(local.join(NAME), []).unwrap();
    let job = Job {
        source: f.remote(false),
        target: End::local(local.display().to_string()),
        skip_empty: true,
        ..Default::default()
    };
    let c = Control::default();
    let plan = cloud::preview(&f.dir.0, &job, &c).unwrap();
    assert_eq!((plan.len(), plan.empty_skipped, plan.overwrites), (1, 0, 1));
    assert_eq!(plan.row(0), ("下载并替换", NAME, SAMPLE.len() as u64));
    plan.execute(&f.dir.0, &job, &c).unwrap();
    assert_eq!(fs::read(local.join(NAME)).unwrap(), SAMPLE);
}

#[test]
fn slow_stream_total_duration_can_exceed_blocking_read_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(&socket);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(reader.read_line(&mut head).unwrap() > 0);
        }
        write!(socket,"HTTP/1.1 206 OK\r\nContent-Range: bytes 0-3/4\r\nContent-Length: 4\r\nConnection: close\r\n\r\n").unwrap();
        for byte in b"test" {
            thread::sleep(Duration::from_millis(300));
            socket.write_all(&[*byte]).unwrap();
        }
    });
    // 与下载路径一致，使用阻塞客户端的默认超时设置，再通过 Read 逐段读取。
    let limit = Duration::from_millis(900);
    let http = Http::builder().no_proxy().timeout(limit).build().unwrap();
    let start = Instant::now();
    let mut bytes = Vec::new();
    http.get(base)
        .send()
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(bytes, b"test");
    assert!(start.elapsed() > limit);
    server.join().unwrap();
}

#[test]
fn refresh_paginate_and_query_metadata() {
    let (client, task) = serve(6, |i, head, body| {
        let row = |n: usize| {
            json!({"path":format!("/目录/{n}"),"fs_id":n,"size":12,"isdir":0,"local_mtime":37,
            "server_mtime":45,"md5":"version","errno":0})
        };
        match i {
            0 => {
                assert!(head.contains("method=uinfo"));
                Reply::json(json!({"errno":20016}))
            }
            1 => {
                assert!(head.contains("grant_type=refresh_token"));
                Reply::json(json!({"access_token":"new-placeholder","expires_in":86400}))
            }
            2 => {
                assert!(head.contains("access_token=new-placeholder"));
                Reply::json(json!({"uk":"123","errno":0}))
            }
            3 => {
                assert!(head.contains("start=0&limit=1000"));
                Reply::json(json!({"errno":0,"list":(1..=1000).map(row).collect::<Vec<_>>()}))
            }
            4 => {
                assert!(head.contains("start=1000"));
                Reply::json(json!({"errno":0,"list":[row(1001)]}))
            }
            _ => {
                assert!(std::str::from_utf8(body)
                    .unwrap()
                    .contains("method=filemetas"));
                Reply::json(json!({"errno":0,"info":[row(1001)]}))
            }
        }
    });
    let ctrl = Control::default();
    assert_eq!(client.account_id(&ctrl).unwrap(), 123);
    assert_eq!(client.credentials().access_token, "new-placeholder");
    let rows = client.list("/目录", &ctrl).unwrap();
    assert_eq!(rows.len(), 1001);
    assert_eq!(rows[0].modified, 37);
    assert_eq!(rows[1000], client.stat("/目录/1001", &ctrl).unwrap());
    task.join().unwrap();
}

#[test]
fn mkdir_and_move_report_per_item_failure() {
    let (c, task) = serve(6, |i, h, body| match i {
        0 => Reply::json(json!({"errno":-8})),
        1 => Reply::json(json!({"errno":0,"list":[]})),
        2 => Reply::json(json!({"errno":0,"isdir":1,"path":"/apps/同步/.FileFlowTrash"})),
        3 => Reply::json(json!({"errno":0,"isdir":1,"path":"/apps/同步/.FileFlowTrash/123"})),
        _ => {
            assert!(h.contains("opera=move"));
            let form = std::str::from_utf8(body).unwrap();
            assert!(form.contains("async=0&ondup=fail"));
            assert!(form.contains(".FileFlowTrash%2F123"));
            Reply::json(json!({"errno":0,"info":[{"errno":if i==4 {-8} else {0}}]}))
        }
    });
    let ctrl = Control::default();
    let mv = || c.move_file("/apps/同步/a", "/apps/同步/.FileFlowTrash/123/a", &ctrl);
    assert!(mv().unwrap_err().contains("未覆盖"));
    mv().unwrap();
    task.join().unwrap();
}

#[test]
fn stat_form_targets_exact_path_and_reports_individual_error() {
    let (client, server) = serve(2, |i, head, body| {
        assert!(head.starts_with("POST /rest/2.0/xpan/file "));
        let form = Url::parse(&format!(
            "https://localhost/?{}",
            std::str::from_utf8(body).unwrap()
        ))
        .unwrap();
        let pairs = form
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(pairs["method"], "filemetas");
        assert_eq!(
            pairs["target"],
            json!(["/apps/同步/文档 +&.txt"]).to_string()
        );
        if i == 0 {
            Reply::json(json!({"errno":0,"info":[{"errno":-9}]}))
        } else {
            Reply::json(
                json!({"errno":0,"info":[{"errno":0,"path":"/apps/同步/其他文件","isdir":0,"size":1,"fs_id":11}]}),
            )
        }
    });
    let ctrl = Control::default();
    let stat = || client.stat("/apps/同步/文档 +&.txt", &ctrl);
    assert_eq!(stat().unwrap_err(), api_error(-9));
    assert_eq!(stat().unwrap_err(), INVALID);
    server.join().unwrap();
}

#[test]
fn stat_http_400_rechecks_exact_entry_from_parent_listing() {
    check_stat_fallback(json!({"message":"bad request"}));
}

#[test]
fn stat_http_400_errno_3_rechecks_exact_entry_from_parent_listing() {
    check_stat_fallback(json!({"errno":3}));
}

fn check_stat_fallback(error: Value) {
    let (client, server) = serve(2, move |i, head, _| {
        if i == 0 {
            assert!(head.starts_with("POST /rest/2.0/xpan/file "));
            let mut reply = Reply::json(error.clone());
            reply.status = 400;
            reply
        } else {
            assert!(
                head.contains("method=list") && head.contains("dir=%2Fapps%2F%E5%90%8C%E6%AD%A5")
            );
            Reply::json(json!({"errno":0,"list":[{
                "path":"/apps/同步/文件.bin","fs_id":41,"isdir":0,"size":3,
                "local_mtime":1700000000,"md5":"version"
            }]}))
        }
    });
    let entry = client
        .stat("/apps/同步/文件.bin", &Control::default())
        .unwrap();
    assert_eq!(entry.id, 41);
    assert_eq!(entry.size, 3);
    server.join().unwrap();
}

#[test]
fn stat_does_not_fallback_after_explicit_denial_or_failed_token_refresh() {
    let (client, server) = serve(2, |i, head, body| {
        let mut reply = if i == 0 {
            assert!(body.starts_with(b"method=filemetas"));
            Reply::json(json!({"errno":-7}))
        } else {
            assert!(head.contains("grant_type=refresh_token"));
            Reply::json(json!({"error":"invalid_grant"}))
        };
        reply.status = 400;
        reply
    });
    let stat = || {
        client
            .stat("/apps/同步/文件.bin", &Control::default())
            .unwrap_err()
    };
    let denied = stat();
    assert!(
        denied.contains("查询文件信息") && denied.contains("-7") && !denied.contains("目录复核")
    );
    client.auth.lock().unwrap().expires_at = 1;
    let refresh = stat();
    assert!(
        refresh.contains("刷新授权") && refresh.contains("400") && !refresh.contains("目录复核")
    );
    server.join().unwrap();
}

#[test]
fn multipart_retry_reuses_upload_id_and_never_overwrites() {
    multipart_retry(false);
    multipart_retry(true);
}

fn multipart_retry(expired: bool) {
    let temp = Scratch::new();
    let path = temp.path("混合 文件.bin");
    let cache = temp.path("进度");
    let mut content = vec![42; 4 << 20];
    let hash0 = format!("{:x}", Md5::digest(&content));
    let hash1 = format!("{:x}", Md5::digest(b"end"));
    content.extend_from_slice(b"end");
    fs::write(&path, &content).unwrap();
    let size = content.len() as u64;
    let remote = "/apps/同步/混合 文件.bin";
    let (c, task) = serve(9 + usize::from(expired), move |i, h, bytes| {
        if expired && i == 5 {
            assert!(h.contains("method=precreate"));
            assert!(std::str::from_utf8(bytes)
                .unwrap()
                .contains("uploadid=resume-id"));
            let mut reply = Reply::json(json!({"errno":31355}));
            reply.status = 400;
            return reply;
        }
        let i = i - usize::from(expired && i > 5);
        match i {
            0 => Reply::json(json!({"errno":0,"path":"/apps/同步","isdir":1})),
            1 | 5 => {
                assert!(h.contains("method=precreate"));
                let body = std::str::from_utf8(bytes).unwrap();
                assert_eq!(body.contains("uploadid=resume-id"), i == 5 && !expired);
                assert!(body.contains("rtype=0") && body.contains(&hash0) && body.contains(&hash1));
                Reply::json(
                    json!({"errno":0,"path":remote,"uploadid":"resume-id","block_list":if i==1 {vec![0,1]} else {vec![1]}}),
                )
            }
            2 | 6 => {
                assert!(h.contains("method=locateupload&appid=250528"));
                Reply::json(
                    json!({"error_code":0,"servers":[{"server":"https://c3.pcs.baidu.com"}]}),
                )
            }
            3 => {
                assert!(h.contains("partseq=0") && bytes.len() > (4 << 20));
                Reply::json(json!({"md5":hash0}))
            }
            4 | 7 => {
                assert!(
                    h.contains("partseq=1")
                        && bytes.len() < 1000
                        && bytes.windows(7).any(|s| s == b"\r\nend\r\n")
                );
                Reply::json(json!({"md5":if i==4 {"bad"} else {&hash1}}))
            }
            _ => {
                assert!(h.contains("method=create"));
                let body = std::str::from_utf8(bytes).unwrap();
                assert!(body.contains("rtype=0") && body.contains("local_mtime="));
                Reply::json(json!({"errno":0,"path":remote,"size":size,"fs_id":12,"isdir":0}))
            }
        }
    });
    let ctrl = Control::default();
    c.set_workers(1);
    assert!(c
        .upload(&path, remote, &cache, &ctrl)
        .unwrap_err()
        .contains("MD5"));
    assert_eq!(ctrl.progress().1, 0);
    c.upload(&path, remote, &cache, &ctrl).unwrap();
    assert_eq!(ctrl.progress().1, size);
    assert_eq!(fs::read_dir(cache).unwrap().count(), 0);
    task.join().unwrap();
}

#[test]
fn shared_source_change_aborts_upload_before_final_create() {
    let temp = Scratch::new();
    let local = temp.path("shared.bin");
    fs::write(&local, b"abc").unwrap();
    let writer = fs::File::options().write(true).open(&local).unwrap();
    let initial = UNIX_EPOCH + Duration::from_secs(1700000000);
    writer.set_modified(initial).unwrap();
    let ctrl = Control::default();
    ctrl.configure(
        &Default::default(),
        &crate::store::Job {
            deny_write: false,
            ..Default::default()
        },
    );
    let remote = "/apps/同步/shared.bin";
    let (client, server) = serve(4, move |i, head, _| match i {
        0 => Reply::json(json!({"errno":0,"path":"/apps/同步","isdir":1})),
        1 => {
            assert!(head.contains("method=precreate"));
            Reply::json(json!({"errno":0,"path":remote,"uploadid":"demo","block_list":[0]}))
        }
        2 => Reply::json(json!({"error_code":0,"host":"c.pcs.baidu.com"})),
        _ => {
            assert!(head.contains("method=upload"));
            writer
                .set_modified(initial + Duration::from_secs(1))
                .unwrap();
            Reply::json(json!({"md5":format!("{:x}",Md5::digest(b"abc"))}))
        }
    });
    let result = client.upload(&local, remote, &temp.path("parts"), &ctrl);
    server.join().unwrap();
    let error = result.unwrap_err();
    assert!(error.contains("变化"), "{error}");
    assert_eq!(ctrl.progress().1, 0);
}

#[test]
fn upload_omits_invalid_epoch_mtime_metadata() {
    let temp = Scratch::new();
    let local = temp.path("epoch.bin");
    fs::write(&local, b"abc").unwrap();
    fs::File::options()
        .write(true)
        .open(&local)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();
    let remote = "/apps/同步/epoch.bin";
    let (client, server) = serve(5, move |i, head, body| match i {
        0 => {
            assert!(head.contains("method=create"));
            Reply::json(json!({"errno":0,"path":"/apps/同步","isdir":1}))
        }
        1 => {
            assert!(head.contains("method=precreate"));
            assert!(!std::str::from_utf8(body).unwrap().contains("local_mtime"));
            Reply::json(json!({"errno":0,"path":remote,"uploadid":"epoch-upload","block_list":[]}))
        }
        2 => Reply::json(json!({"error_code":0,"host":"c.pcs.baidu.com"})),
        3 => Reply::json(json!({"md5":format!("{:x}",Md5::digest(b"abc"))})),
        _ => {
            assert!(head.contains("method=create"));
            assert!(!std::str::from_utf8(body).unwrap().contains("local_mtime"));
            Reply::json(json!({"errno":0,"path":remote,"size":3,"fs_id":19,"isdir":0}))
        }
    });
    client
        .upload(&local, remote, &temp.path("parts"), &Control::default())
        .unwrap();
    server.join().unwrap();
}

#[test]
fn overlapping_parts_use_correct_offsets_and_keep_hashes_ordered() {
    const SLICE: usize = 4 << 20;
    let tmp = Scratch::new();
    let source = tmp.path("并行.bin");
    let mut data = vec![13; SLICE];
    data.extend(vec![27; SLICE]);
    data.extend([71; 43]);
    fs::write(&source, &data).unwrap();
    let len = data.len();
    let hashes = data
        .chunks(SLICE)
        .map(|bytes| format!("{:x}", Md5::digest(bytes)))
        .collect::<Vec<_>>();
    let mut received = HashSet::new();
    let (client, server) = serve(7, move |i, h, body| match i {
        0 => Reply::json(json!({"errno":0,"path":ROOT,"isdir":1})),
        1 => Reply::json(json!({"errno":0,"uploadid":"parallel","block_list":[0,1,2]})),
        2 => Reply::json(json!({"error_code":0,"host":"c.pcs.baidu.com"})),
        3..=5 => {
            let seq = (0..3)
                .find(|n| h.contains(&format!("partseq={n}")))
                .unwrap();
            assert!(received.insert(seq));
            let start = body.windows(4).position(|s| s == b"\r\n\r\n").unwrap() + 4;
            let expected = &data[seq * SLICE..((seq + 1) * SLICE).min(len)];
            assert_eq!(&body[start..start + expected.len()], expected);
            assert!(body[start + expected.len()..].starts_with(b"\r\n--"));
            let mut reply = Reply::json(json!({"md5":hashes[seq]}));
            // 第一片的响应等到第二个请求到达后才发送，串行上传不可能通过此测试。
            reply.until_next = i == 3;
            reply
        }
        _ => {
            assert_eq!(received.len(), 3);
            let body = std::str::from_utf8(body).unwrap();
            let locations = hashes
                .iter()
                .map(|h| body.find(h).unwrap())
                .collect::<Vec<_>>();
            assert!(locations.windows(2).all(|p| p[0] < p[1]));
            assert!(body.contains("rtype=0"));
            Reply::json(
                json!({"errno":0,"path":"/apps/同步/并行.bin","size":len,"isdir":0,"fs_id":19}),
            )
        }
    });
    client.set_workers(2);
    let c = Control::default();
    client
        .upload(&source, "/apps/同步/并行.bin", &tmp.path("parts"), &c)
        .unwrap();
    assert_eq!(c.progress().1, len as u64);
    assert_eq!(*client.upload_active.0.lock().unwrap(), 0);
    server.join().unwrap();
}

#[test]
fn cloned_clients_share_worker_budget_and_cancel_blocked_waiters() {
    let client = test_client();
    client.set_workers(2);
    let ctrl = Control::default();
    let one = client.permit(&ctrl).unwrap();
    let other = client.clone();
    let two = other.permit(&ctrl).unwrap();
    let cancelled = Arc::new(Control::default());
    let ctl = cancelled.clone();
    let waiting = client.clone();
    let worker = thread::spawn(move || waiting.permit(&ctl).is_err());
    thread::sleep(Duration::from_millis(60));
    assert!(!worker.is_finished());
    cancelled.cancel();
    assert!(worker.join().unwrap());
    drop((one, two));
    assert_eq!(*client.upload_active.0.lock().unwrap(), 0);
}

#[test]
fn destination_appears_before_merge_refuses_overwrite_and_rewinds_progress() {
    let tmp = Scratch::new();
    let local = tmp.path("abc.txt");
    fs::write(&local, b"abc").unwrap();
    let (client, server) = serve(5, |i, _, body| match i {
        0 => Reply::json(json!({"errno":0,"path":ROOT,"isdir":1})),
        1 => {
            assert!(std::str::from_utf8(body).unwrap().contains("rtype=0"));
            Reply::json(json!({"errno":0,"uploadid":"new-file","block_list":[0]}))
        }
        2 => Reply::json(json!({"error_code":0,"host":"c.pcs.baidu.com"})),
        3 => Reply::json(json!({"md5":format!("{:x}",Md5::digest(b"abc"))})),
        _ => {
            assert!(std::str::from_utf8(body).unwrap().contains("rtype=0"));
            Reply::json(json!({"errno":-8}))
        }
    });
    let ctrl = Control::default();
    let err = client
        .upload(&local, "/apps/同步/abc.txt", &tmp.path("parts"), &ctrl)
        .unwrap_err();
    assert!(err.contains("未覆盖"));
    assert_eq!(ctrl.progress().1, 0);
    server.join().unwrap();
}

fn entry(size: u64) -> Entry {
    Entry {
        path: "/apps/同步/目录 abc.bin".into(),
        id: 12,
        is_dir: false,
        size,
        modified: 1700000000,
        md5: "version".into(),
    }
}
fn metadata(size: usize) -> Reply {
    Reply::json(
        json!({"errno":0,"list":[{"path":entry(size as u64).path,"fs_id":12,"size":size,"isdir":0,
        "local_mtime":1700000000,"md5":"version","dlink":"https://d.pcs.baidu.com/file/key?sign=a%2Bb"}]}),
    )
}

const STEP: usize = 1 << 20;

fn segment_reply(head: &str, size: usize) -> (usize, Reply) {
    let lower = head.to_ascii_lowercase();
    let (start, end) = lower
        .lines()
        .find_map(|s| s.strip_prefix("range: bytes="))
        .unwrap()
        .split_once('-')
        .unwrap();
    let (start, end) = (
        start.parse::<usize>().unwrap(),
        end.parse::<usize>().unwrap(),
    );
    assert!(start <= end && end < size && start % STEP == 0);
    let mut bytes = vec![0; end - start + 1];
    for (i, chunk) in bytes.chunks_mut(STEP).enumerate() {
        chunk.fill((start / STEP + i + 1) as u8);
    }
    (
        start,
        Reply {
            status: 206,
            headers: format!("Content-Range: bytes {start}-{end}/{size}"),
            advertised: bytes.len(),
            body: bytes,
            until_next: false,
        },
    )
}

fn assert_blocks(path: &Path, size: usize) {
    let data = fs::read(path).unwrap();
    assert_eq!(data.len(), size);
    for (i, chunk) in data.chunks(STEP).enumerate() {
        assert!(chunk.iter().all(|v| *v == (i + 1) as u8));
    }
}

#[test]
fn segmented_download_overlaps_requests_and_reports_to_parent_thread() {
    const SIZE: usize = 8 * STEP + 113;
    let tmp = Scratch::new();
    let path = tmp.path("大文件 并发.bin");
    let mut offsets = HashSet::new();
    let (client, server) = serve(4, move |i, h, _| match i {
        0 | 3 => {
            assert!(h.contains("method=filemetas"));
            if i == 3 {
                assert_eq!(offsets, HashSet::from([0, 5 * STEP]));
            }
            metadata(SIZE)
        }
        _ => {
            let (off, mut reply) = segment_reply(h, SIZE);
            assert!(offsets.insert(off));
            // 串行下载无法通过，第一条响应必须等到第二条请求到达。
            reply.until_next = i == 1;
            reply
        }
    });
    client.set_workers(2);
    let ctrl = Control::default();
    ctrl.begin("任务", SIZE as u64);
    client.download(&entry(SIZE as u64), &path, &ctrl).unwrap();
    server.join().unwrap();
    assert_eq!(ctrl.rows()[0].transferred, SIZE as u64);
    assert_eq!(ctrl.progress().1, SIZE as u64);
    assert_blocks(&path, SIZE);
    assert_eq!(*client.upload_active.0.lock().unwrap(), 0);
    assert_eq!(*client.task_active.0.lock().unwrap(), 0);
}

#[test]
fn cancelling_in_flight_ranges_does_not_publish_and_releases_all_permits() {
    const SIZE: usize = 8 * STEP;
    let tmp = Scratch::new();
    let path = tmp.path("取消下载.bin");
    let ctrl = Arc::new(Control::default());
    let worker = ctrl.clone();
    let (client, server) = serve(3, move |i, h, _| {
        if i == 0 {
            return metadata(SIZE);
        }
        let (_, mut r) = segment_reply(h, SIZE);
        r.until_next = i == 1;
        if i == 2 {
            worker.cancel()
        }
        r
    });
    client.set_workers(2);
    ctrl.begin("取消任务", SIZE as u64);
    assert!(client
        .download(&entry(SIZE as u64), &path, &ctrl)
        .unwrap_err()
        .contains("取消"));
    server.join().unwrap();
    assert!(!path.exists());
    assert_eq!(ctrl.rows()[0].transferred, 0);
    assert_eq!(ctrl.progress().1, 0);
    assert_eq!(*client.upload_active.0.lock().unwrap(), 0);
    assert_eq!(*client.task_active.0.lock().unwrap(), 0);
}

#[test]
fn segmented_download_retries_only_incomplete_tail() {
    const SIZE: usize = 8 * STEP;
    let tmp = Scratch::new();
    let path = tmp.path("短响应.bin");
    let mut offsets = HashSet::new();
    let (client, server) = serve(5, move |i, h, _| match i {
        0 => metadata(SIZE),
        4 => {
            assert!(h.contains("method=filemetas"));
            assert_eq!(offsets, HashSet::from([0, STEP, 4 * STEP]));
            metadata(SIZE)
        }
        _ => {
            let (off, mut reply) = segment_reply(h, SIZE);
            assert!(offsets.insert(off));
            if off == 0 {
                reply.body.truncate(STEP + 3);
            }
            reply
        }
    });
    client.set_workers(2);
    let ctrl = Control::default();
    ctrl.set_retries(1);
    client.download(&entry(SIZE as u64), &path, &ctrl).unwrap();
    server.join().unwrap();
    assert_eq!(ctrl.progress().1, SIZE as u64);
    assert_blocks(&path, SIZE);
}

#[test]
fn segmented_download_resumes_only_missing_or_corrupt_blocks() {
    const SIZE: usize = 8 * STEP;
    let tmp = Scratch::new();
    let path = tmp.path("断点.bin");
    let mut offsets = HashSet::new();
    let (client, server) = serve(8, move |i, h, _| match i {
        0 | 4 => metadata(SIZE),
        3 => Reply::json(json!({"errno":-7})), // 最终版本复查失败，保留所有断点。
        7 => {
            assert!(h.contains("method=filemetas"));
            assert_eq!(offsets, HashSet::from([2 * STEP, 7 * STEP]));
            metadata(SIZE)
        }
        _ => {
            let (off, reply) = segment_reply(h, SIZE);
            if i >= 5 {
                assert_eq!(reply.advertised, STEP);
                assert!(offsets.insert(off));
            }
            reply
        }
    });
    client.set_workers(2);
    let ctrl = Control::default();
    assert!(client.download(&entry(SIZE as u64), &path, &ctrl).is_err());
    assert!(!path.exists());
    assert_eq!(ctrl.progress().1, 0);
    for item in fs::read_dir(tmp.path(".FileFlowParts")).unwrap() {
        let file = item.unwrap().path();
        if file.extension().unwrap() == "baidu-part" {
            let mut bytes = fs::read(&file).unwrap();
            bytes[2 * STEP + 7] ^= 0xff;
            fs::write(file, bytes).unwrap();
        } else {
            fs::OpenOptions::new()
                .write(true)
                .open(file)
                .unwrap()
                .set_len(7 * 32)
                .unwrap();
        }
    }
    client.download(&entry(SIZE as u64), &path, &ctrl).unwrap();
    server.join().unwrap();
    assert_eq!(ctrl.progress().1, SIZE as u64);
    assert_blocks(&path, SIZE);
}

#[test]
fn segmented_download_falls_back_when_ranges_are_ignored() {
    const SIZE: usize = 8 * STEP;
    let tmp = Scratch::new();
    let path = tmp.path("仅支持整段.bin");
    let (client, server) = serve(5, move |i, h, _| match i {
        0 | 4 => metadata(SIZE),
        1 | 2 => {
            let (_, mut reply) = segment_reply(h, SIZE);
            reply.status = 200;
            reply.headers = "Content-Type: application/octet-stream".into();
            reply.advertised = SIZE;
            reply.body.clear();
            reply.until_next = i == 1;
            reply
        }
        _ => {
            assert!(h.to_ascii_lowercase().contains("range: bytes=0-\r\n"));
            Reply {
                status: 200,
                headers: "Content-Type: application/octet-stream".into(),
                body: vec![91; SIZE],
                advertised: SIZE,
                until_next: false,
            }
        }
    });
    client.set_workers(2);
    let ctrl = Control::default();
    client.download(&entry(SIZE as u64), &path, &ctrl).unwrap();
    server.join().unwrap();
    assert_eq!(ctrl.progress().1, SIZE as u64);
    assert_eq!(fs::read(path).unwrap(), vec![91; SIZE]);
}

#[test]
fn segmented_download_rejects_invalid_range_and_version_change_before_publish() {
    const SIZE: usize = 8 * STEP;
    for malformed in [false, true] {
        let tmp = Scratch::new();
        let path = tmp.path("拒绝混合版本.bin");
        let (client, server) = serve(if malformed { 3 } else { 4 }, move |i, h, _| match i {
            0 => metadata(SIZE),
            3 => metadata(SIZE + 1),
            _ => {
                let (_, mut reply) = segment_reply(h, SIZE);
                if malformed {
                    reply.headers = format!("Content-Range: bytes 99-100/{SIZE}");
                    reply.until_next = i == 1;
                    reply.body.clear();
                }
                reply
            }
        });
        client.set_workers(2);
        let ctrl = Control::default();
        let e = client
            .download(&entry(SIZE as u64), &path, &ctrl)
            .unwrap_err();
        server.join().unwrap();
        assert!(e.contains(if malformed { "范围" } else { "变化" }));
        assert!(!path.exists());
        assert_eq!(ctrl.progress().1, 0);
        let ledger = fs::read_dir(tmp.path(".FileFlowParts"))
            .unwrap()
            .map(|item| item.unwrap().path())
            .find(|p| p.extension().unwrap() == "baidu-chunks")
            .unwrap();
        assert_eq!(fs::metadata(ledger).unwrap().len(), 0);
    }
}

#[test]
fn parallel_jobs_share_account_limit_but_have_separate_job_budgets() {
    let client = test_client();
    client.set_workers(8);
    let sibling = client.sibling();
    assert!(Arc::ptr_eq(&client.auth, &sibling.auth));
    assert!(!Arc::ptr_eq(&client.directories, &sibling.directories));
    assert_eq!(sibling.upload_workers.load(Ordering::Relaxed), 4);
    sibling.set_workers(7);
    let ctrl = Control::default();
    let mut permits = vec![];
    for _ in 0..4 {
        permits.push(client.permit(&ctrl).unwrap());
        permits.push(sibling.permit(&ctrl).unwrap());
    }
    assert_eq!(*client.upload_active.0.lock().unwrap(), 8);
    assert_eq!(*client.task_active.0.lock().unwrap(), 4);
    let worker = client.clone();
    let waiter = thread::spawn(move || worker.permit(&Control::default()).is_ok());
    thread::sleep(Duration::from_millis(80));
    assert!(!waiter.is_finished());
    drop(permits.pop());
    assert!(waiter.join().unwrap());
    drop(permits);
    assert_eq!(*client.upload_active.0.lock().unwrap(), 0);
}

#[test]
fn http_and_api_rate_limits_reduce_adaptive_permits() {
    let (client, server) = serve(3, move |i, _, _| {
        let mut r = Reply::json(json!({"errno":([0,9013,31034][i])}));
        if i == 0 {
            r.status = 429;
        }
        r
    });
    for _ in 0..3 {
        let ctrl = Control::default();
        ctrl.set_retries(0);
        ctrl.adaptive.setup(8, 8, true);
        assert!(client.account_id(&ctrl).is_err());
        assert_eq!(ctrl.limit(8), 4);
    }
    server.join().unwrap();
}

#[test]
fn rate_limit_retry_obeys_server_wait_and_does_not_replay_mutations() {
    let (client, server) = serve(4, |i, h, _| {
        let mut r = Reply::json(json!({"errno":0,"uk":111}));
        if i < 3 {
            assert!(h.contains("method=uinfo"));
        } else {
            assert!(h.contains("method=create"));
        }
        match i {
            0 => r.status = 429,
            1 => (),
            2 => {
                r.status = 509;
                r.headers.push_str("\r\nRetry-After: 3600");
            }
            _ => r.status = 429,
        }
        r
    });
    let ctrl = Control::default();
    ctrl.adaptive.setup(8, 8, true);
    assert_eq!(client.account_id(&ctrl).unwrap(), 111);
    assert_eq!(ctrl.limit(8), 4);
    assert!(client.account_id(&ctrl).unwrap_err().contains("509"));
    assert!(client
        .post("create", &[], &ctrl)
        .unwrap_err()
        .contains("429"));
    server.join().unwrap();
}

#[test]
fn download_resumes_verified_prefix_rejects_bad_range_and_compares() {
    const STEP: usize = 1 << 20;
    let temp = Scratch::new();
    let file = temp.path("下载 文件.bin");
    let mut source = vec![7; STEP + 55];
    source[STEP..].fill(42);
    let size = source.len();
    let server_file = source.clone();
    let (c, task) = serve(11, move |i, h, _| match i {
        0 | 2 | 4 | 7 | 9 => metadata(size),
        1 => Reply::range(&server_file[..STEP + 3], 0, size),
        3 => {
            assert!(h.to_lowercase().contains("range: bytes=1048576-"));
            Reply::range(&server_file[STEP..], STEP - 1, size)
        }
        5 => {
            assert!(h.contains("sign=a%2Bb&access_token=old-placeholder"));
            Reply::redirect("https://cdn.baidupcs.com/file/signed")
        }
        6 => {
            assert!(h.to_lowercase().contains("range: bytes=1048576-"));
            assert!(!h.contains("old-placeholder"));
            Reply::range(&server_file[STEP..], STEP, size)
        }
        _ => Reply::range(&server_file, 0, size),
    });
    let ctrl = Control::default();
    let e = entry(size as u64);
    assert!(c.download(&e, &file, &ctrl).is_err());
    assert!(!file.exists());
    assert_eq!(ctrl.progress().1, 0);
    assert!(c.download(&e, &file, &ctrl).unwrap_err().contains("范围"));
    assert!(!file.exists());
    c.download(&e, &file, &ctrl).unwrap();
    assert_eq!(ctrl.progress().1, e.size);
    assert_eq!(fs::read(&file).unwrap(), source);
    assert_eq!(
        fs::metadata(&file)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        e.modified
    );
    assert!(c.download(&e, &file, &ctrl).unwrap_err().contains("未覆盖"));
    assert!(c.compare(&e, &file, &ctrl).unwrap());
    source[size - 1] = 0;
    fs::write(&file, source).unwrap();
    assert!(!c.compare(&e, &file, &ctrl).unwrap());
    task.join().unwrap();
}

#[test]
fn download_json_auth_refresh_and_http_error_preserve_throttle_without_disclosing_reply() {
    let temp = Scratch::new();
    let path = temp.path("模拟下载.bin");
    let (client, server) = serve(4, |i, head, _| match i {
        0 => metadata(10),
        1 => {
            assert!(head.contains("access_token=old-placeholder"));
            Reply::json(json!({"error_code":110}))
        }
        2 => {
            assert!(head.contains("grant_type=refresh_token"));
            Reply::json(json!({"access_token":"new-placeholder","expires_in":86400}))
        }
        _ => {
            assert!(head.contains("access_token=new-placeholder"));
            let mut reply = Reply::json(
                json!({"error_code":31034,"error_msg":"private.invalid new-placeholder"}),
            );
            reply.status = 400;
            reply
        }
    });
    let ctrl = Control::default();
    ctrl.adaptive.setup(8, 8, true);
    let error = client.download(&entry(10), &path, &ctrl).unwrap_err();
    server.join().unwrap();
    assert!(
        error.contains("下载文件") && error.contains("HTTP 400") && error.contains("31034"),
        "{error}"
    );
    assert!(!error.contains("placeholder") && !error.contains("private.invalid"));
    assert_eq!(ctrl.limit(8), 4);
    assert!(!path.exists());
}

#[test]
fn refuse_external_redirect_and_mask_remote_error() {
    let temp = Scratch::new();
    let path = temp.path("secret.bin");
    let (c, task) = serve(3, |i, _, _| match i {
        0 => metadata(10),
        1 => Reply::redirect("https://pcs.baidu.com.attacker.invalid/a?secret"),
        _ => Reply::json(json!({"errno":-7,"errmsg":"old-placeholder https://private.invalid"})),
    });
    let ctrl = Control::default();
    let error = c.download(&entry(10), &path, &ctrl).unwrap_err();
    assert!(error.contains("不受信任") && !error.contains("secret"));
    let error = c.list("/", &ctrl).unwrap_err();
    assert!(!error.contains("placeholder") && !error.contains("private.invalid"));
    assert!(!Path::new(&path).exists());
    task.join().unwrap();
}

#[test]
fn read_retry_budget_controls_the_number_of_gateway_replays() {
    for budget in [0, 1] {
        let (client, server) = serve(1 + budget, |_, _, _| {
            let mut reply = Reply::json(json!({"errno":0,"uk":123}));
            reply.status = 503;
            reply
        });
        let ctrl = Control::default();
        ctrl.set_retries(budget);
        let error = client.account_id(&ctrl).unwrap_err();
        assert!(error.contains("503"), "{error}");
        server.join().unwrap();
        assert_eq!(ctrl.progress().3, 0);
    }
}

#[test]
fn explicit_preview_ignores_unrelated_edits_without_relisting_the_directory() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    let lists = Arc::new(AtomicUsize::new(0));
    let calls = lists.clone();
    let (f, rows) = directory_fixture_with(move |params| {
        if params["method"] == "list" {
            calls.fetch_add(1, Ordering::Relaxed);
        }
        None
    });
    let local = f.dir.path("预览后修改");
    fs::create_dir(&local).unwrap();
    let other = local.join("其他.bin");
    fs::write(&other, SAMPLE).unwrap();
    let stamp = fs::metadata(&other)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    for (name, id) in [("其他.bin", 501), (NAME, 502)] {
        let path = format!("{ROOT}/{name}");
        rows.lock().unwrap().insert(
            path.clone(),
            json!({
                "path":path, "fs_id":id, "isdir":0, "size":SAMPLE.len(), "local_mtime":stamp
            }),
        );
    }
    let job = Job {
        source: End::local(local.display().to_string()),
        target: f.remote(false),
        mode: JobMode::TwoWay,
        ..Default::default()
    };
    let ctrl = Control::default();
    let plan = cloud::preview(&f.dir.0, &job, &ctrl).unwrap();
    assert_eq!(plan.len(), 1);
    assert_eq!(plan.row(0).1, NAME);
    assert_eq!(lists.load(Ordering::Relaxed), 1);
    fs::write(&other, b"edited").unwrap();
    plan.execute(&f.dir.0, &job, &ctrl).unwrap();
    assert_eq!(lists.load(Ordering::Relaxed), 1);
    assert_eq!(fs::read(&other).unwrap(), b"edited");
    assert_eq!(fs::read(local.join(NAME)).unwrap(), SAMPLE);
    assert_eq!(ctrl.progress().0, 1);
}

#[test]
fn cloud_only_preview_does_not_overwrite_a_file_created_before_download() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    let (f, rows) = directory_fixture();
    let local = f.dir.path("预览之后新增");
    fs::create_dir(&local).unwrap();
    let file = local.join(NAME);
    let remote = format!("{ROOT}/{NAME}");
    rows.lock().unwrap().insert(
        remote.clone(),
        json!({
            "path":remote,"fs_id":503,"isdir":0,"size":SAMPLE.len(),"local_mtime":12345
        }),
    );
    let job = Job {
        source: End::local(local.display().to_string()),
        target: f.remote(false),
        mode: JobMode::TwoWay,
        ..Default::default()
    };
    let ctrl = Control::default();
    let plan = cloud::preview(&f.dir.0, &job, &ctrl).unwrap();
    assert_eq!(plan.len(), 1);
    assert!(!file.exists());
    fs::write(&file, b"local edit").unwrap();
    assert!(plan.execute(&f.dir.0, &job, &ctrl).is_err());
    assert_eq!(fs::read(file).unwrap(), b"local edit");
}

#[test]
fn two_way_direct_execution_obeys_seconds_and_streams_replacements() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    let (f, rows) = directory_fixture();
    let local = f.dir.path("直接执行");
    fs::create_dir(&local).unwrap();
    let file = local.join(NAME);
    fs::write(&file, SAMPLE).unwrap();
    let remote = format!("{ROOT}/{NAME}");
    let stamp = 1_700_000_000u64;
    rows.lock().unwrap().insert(
        remote.clone(),
        json!({"path":remote,"fs_id":500,"isdir":0,"size":1,"local_mtime":stamp}),
    );
    let job = Job {
        source: f.remote(false),
        target: End::local(local.display().to_string()),
        mode: JobMode::TwoWay,
        ..Default::default()
    };
    let set_time = |seconds| {
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::new(seconds, 800_000_000))
            .unwrap();
    };
    let direct =
        || cloud::preview_and_stream_new_files(&f.dir.0, &job, &Control::default()).unwrap();
    set_time(stamp);
    let tie = direct();
    assert!(tie.conflicts.is_empty());
    assert_eq!(tie.len(), 0);
    set_time(stamp - 1);
    let download = direct();
    assert_eq!(download.row(0).0, "下载并替换");
    assert_eq!(download.streamed_count(), 1);
    assert_eq!(fs::read(&file).unwrap(), &SAMPLE[..1]);
    fs::write(&file, SAMPLE).unwrap();
    set_time(stamp + 1);
    let upload = direct();
    assert_eq!(upload.row(0).0, "上传并替换");
    assert_eq!(upload.overwrites, 1);
    assert_eq!(upload.streamed_count(), 1);
    assert_eq!(rows.lock().unwrap()[&remote]["size"], SAMPLE.len());
    upload.execute(&f.dir.0, &job, &Control::default()).unwrap();
    assert_eq!(rows.lock().unwrap()[&remote]["local_mtime"], stamp + 1);
    assert_eq!(rows.lock().unwrap()[&remote]["size"], SAMPLE.len());
    let next = direct();
    assert!(next.conflicts.is_empty());
    assert_eq!(next.len(), 0);
}

#[test]
fn two_way_uses_only_mtime_by_default_and_deep_verifies_content() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    let remote_changed = Arc::new(AtomicBool::new(false));
    let downloads = Arc::new(AtomicUsize::new(0));
    let missing_mtime = Arc::new(AtomicBool::new(false));
    let changed = remote_changed.clone();
    let requests = downloads.clone();
    let missing = missing_mtime.clone();
    let fixture = Fixture::mocked(move |_, h, _| {
        let modified = if missing.load(Ordering::Acquire) {
            0
        } else {
            1_700_000_000
        };
        let row = json!({"path":format!("{ROOT}/{NAME}"),"fs_id":51,"isdir":0,"size":SAMPLE.len(),
            "local_mtime":modified,"md5":"mock-version","dlink":"https://d.pcs.baidu.com/file/key?sign=mock"});
        if h.contains("method=uinfo") {
            Reply::json(json!({"errno":0,"uk":123}))
        } else if h.contains("method=list") || h.contains("method=filemetas") {
            Reply::json(json!({"errno":0,"list":[row]}))
        } else {
            assert!(h.contains("GET /file/key?"));
            requests.fetch_add(1, Ordering::Relaxed);
            let mut bytes = SAMPLE.to_vec();
            if changed.load(Ordering::Acquire) {
                bytes[0] ^= 1;
            }
            Reply::range(&bytes, 0, bytes.len())
        }
    });
    let root = fixture.dir.path("校验 本地");
    fs::create_dir(&root).unwrap();
    let file = root.join(NAME);
    fs::write(&file, SAMPLE).unwrap();
    let time = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let mut job = Job {
        source: End::local(root.display().to_string()),
        target: fixture.remote(false),
        mode: JobMode::TwoWay,
        ..Default::default()
    };
    let preview = |job: &Job| cloud::preview(&fixture.dir.0, job, &Control::default()).unwrap();
    assert_eq!(preview(&job).len(), 0);
    assert_eq!(downloads.load(Ordering::Relaxed), 0);
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time + std::time::Duration::from_secs(5))
        .unwrap();
    let local_newer = preview(&job);
    assert_eq!(local_newer.row(0).0, "上传并替换");
    job.verify = true;
    assert_eq!(preview(&job).row(0).0, "上传并替换");
    job.verify = false;
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time - std::time::Duration::from_secs(5))
        .unwrap();
    let cloud_newer = preview(&job);
    assert_eq!(cloud_newer.row(0).0, "下载并替换");
    job.verify = true;
    assert_eq!(preview(&job).row(0).0, "下载并替换");
    job.verify = false;
    assert_eq!(downloads.load(Ordering::Relaxed), 0);
    fs::write(&file, &SAMPLE[1..]).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let same_time = preview(&job);
    assert_eq!(same_time.len(), 0);
    assert!(same_time.conflicts.is_empty());
    assert_eq!(downloads.load(Ordering::Relaxed), 0);
    job.verify = true;
    assert_eq!(preview(&job).conflicts, vec![NAME]);
    assert_eq!(downloads.load(Ordering::Relaxed), 0);
    job.verify = false;
    let mut changed = SAMPLE.to_vec();
    changed[0] ^= 1;
    fs::write(&file, changed).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time)
        .unwrap();
    assert_eq!(fs::metadata(&file).unwrap().len(), SAMPLE.len() as u64);
    assert_ne!(fs::read(&file).unwrap(), SAMPLE);
    // By design, same-size changes with a preserved timestamp are treated as
    // equal in the fast metadata mode. Deep verification catches this case.
    assert_eq!(preview(&job).len(), 0);
    assert_eq!(downloads.load(Ordering::Relaxed), 0);
    fs::write(&file, SAMPLE).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time)
        .unwrap();
    job.verify = true;
    remote_changed.store(true, Ordering::Release);
    let deep = preview(&job);
    assert_eq!(deep.conflicts, vec![NAME]);
    assert_eq!(downloads.load(Ordering::Relaxed), 1);
    remote_changed.store(false, Ordering::Release);
    assert_eq!(preview(&job).len(), 0);
    assert_eq!(downloads.load(Ordering::Relaxed), 2);
    job.verify = false;
    let mut newer_content = SAMPLE.to_vec();
    newer_content[0] ^= 1;
    fs::write(&file, newer_content).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time + std::time::Duration::from_secs(5))
        .unwrap();
    let local_newer = preview(&job);
    assert_eq!(local_newer.row(0).0, "上传并替换");
    assert_eq!(downloads.load(Ordering::Relaxed), 2);
    missing_mtime.store(true, Ordering::Release);
    assert_eq!(preview(&job).conflicts, vec![NAME]);
    job.verify = true;
    assert_eq!(preview(&job).conflicts, vec![NAME]);
    assert_eq!(downloads.load(Ordering::Relaxed), 2);
}

#[test]
fn verified_content_rejects_version_drift_and_missing_evidence() {
    let tmp = Scratch::new();
    let local = tmp.path(NAME);
    fs::write(&local, SAMPLE).unwrap();
    let e = entry(SAMPLE.len() as u64);
    let (client, thread) = serve(7, |i, _, _| match i {
        // 缺失时间戳时仍可逐字节比对，但不能写入校验缓存。
        0 => Reply::json(json!({"errno":0,"list":[{
            "path":entry(0).path,"fs_id":12,"isdir":0,"size":SAMPLE.len(),
            "md5":"version","dlink":"https://d.pcs.baidu.com/file/key?sign=mock"}]})),
        1 | 3 | 6 => Reply::range(SAMPLE, 0, SAMPLE.len()),
        2 | 4 => Reply::json(json!({"errno":0,"list":[{
            "path":entry(0).path, "fs_id":12, "isdir":0, "size":SAMPLE.len(),
            "local_mtime":1700000000,"md5":if i==2 {"version"} else {"later"},
            "dlink":"https://d.pcs.baidu.com/file/key?sign=mock"}]})),
        _ => Reply::json(json!({"errno":0,"list":[{
            "path":entry(0).path,"fs_id":12,"isdir":0,"size":SAMPLE.len(),
            "local_mtime":1700000000,"dlink":"https://d.pcs.baidu.com/file/key?sign=mock"}]})),
    });
    let compare = || client.compare_content(&e, &local, &Control::default(), true);
    assert_eq!(compare().unwrap(), (true, None));
    assert!(compare().unwrap_err().contains("变化"));
    assert_eq!(compare().unwrap(), (true, None));
    thread.join().unwrap();
}

#[test]
fn two_way_timestamp_comparison_skips_same_size_content_downloads() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    const FILES: usize = 32;
    const SIZE: usize = 128 * 1024;
    let rows: Vec<_> = (1..=FILES)
        .map(|id| {
            json!({
                "path":format!("{ROOT}/{id}.bin"),"fs_id":id,"isdir":0,"size":SIZE,
                "local_mtime":1700000000,"md5":format!("token-{id}"),
                "dlink":"https://d.pcs.baidu.com/file/key?sign=mock"
            })
        })
        .collect();
    let downloads = Arc::new(AtomicUsize::new(0));
    let requests = downloads.clone();
    let fixture = Fixture::mocked(move |_, h, _| {
        if h.contains("method=uinfo") {
            Reply::json(json!({"errno":0,"uk":123}))
        } else if h.contains("method=list") {
            Reply::json(json!({"errno":0,"list":rows}))
        } else if h.contains("method=filemetas") {
            let url = Url::parse(&format!(
                "http://localhost{}",
                h.split_whitespace().nth(1).unwrap()
            ))
            .unwrap();
            let ids = url.query_pairs().find(|(k, _)| k == "fsids").unwrap().1;
            let [id]: [usize; 1] = serde_json::from_str(&ids).unwrap();
            Reply::json(json!({"errno":0,"list":[rows[id-1]]}))
        } else {
            assert!(h.contains("GET /file/key?"));
            requests.fetch_add(1, Ordering::Relaxed);
            Reply::range(&vec![23; SIZE], 0, SIZE)
        }
    });
    let root = fixture.dir.path("回环 性能");
    fs::create_dir(&root).unwrap();
    for id in 1..=FILES {
        let path = root.join(format!("{id}.bin"));
        fs::write(&path, vec![23; SIZE]).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .unwrap();
    }
    let job = Job {
        source: End::local(root.display().to_string()),
        target: fixture.remote(false),
        mode: JobMode::TwoWay,
        verify: false,
        ..Default::default()
    };
    for _ in 0..2 {
        let before = downloads.load(Ordering::Relaxed);
        let start = Instant::now();
        let plan = cloud::preview(&fixture.dir.0, &job, &Control::default()).unwrap();
        let elapsed = start.elapsed();
        let reads = downloads.load(Ordering::Relaxed) - before;
        assert_eq!(plan.len(), 0);
        assert!(plan.conflicts.is_empty());
        assert_eq!(plan.cache_hits, 0);
        assert_eq!(reads, 0);
        eprintln!("Baidu loopback: {FILES} x {SIZE} B, metadata-equal, content GET={reads}, elapsed={elapsed:?}");
    }
}

#[test]
fn preview_compares_first_baidu_page_before_the_directory_finishes() {
    use crate::{
        cloud,
        core::JobMode,
        store::{End, Job},
    };
    const FILES: usize = 1_001;
    let second_page_waiting = Arc::new(AtomicBool::new(false));
    let release_second_page = Arc::new(AtomicBool::new(false));
    let waiting = second_page_waiting.clone();
    let release = release_second_page.clone();
    let rows: Vec<_> = (0..FILES)
        .map(|i| {
            json!({
                "path":format!("{ROOT}/资源-{i:04}.dat"),
                "fs_id":i+10,"isdir":0,"size":0,"local_mtime":1,"md5":"v"
            })
        })
        .collect();
    let fixture = Fixture::mocked(move |_, request, _| {
        if request.contains("method=uinfo") {
            return Reply::json(json!({"errno":0,"uk":123,"vip_type":0}));
        }
        assert!(request.contains("method=list"), "{request}");
        let url = Url::parse(&format!(
            "http://localhost{}",
            request.split_whitespace().nth(1).unwrap()
        ))
        .unwrap();
        let start = url
            .query_pairs()
            .find(|(key, _)| key == "start")
            .unwrap()
            .1
            .parse::<usize>()
            .unwrap();
        if start > 0 {
            waiting.store(true, Ordering::Release);
            let began = Instant::now();
            while !release.load(Ordering::Acquire) {
                assert!(began.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(2));
            }
        }
        let end = (start + 1_000).min(rows.len());
        Reply::json(json!({"errno":0,"list":rows[start..end]}))
    });
    let root = fixture.dir.path("流式预览本地");
    fs::create_dir(&root).unwrap();
    for i in 0..FILES {
        fs::write(root.join(format!("资源-{i:04}.dat")), []).unwrap();
    }
    let job = Job {
        source: End::local(root.display().to_string()),
        target: fixture.remote(false),
        mode: JobMode::Backup,
        ..Default::default()
    };
    let ctrl = Arc::new(Control::default());
    ctrl.enable_preview();
    let observed = Arc::new(AtomicBool::new(false));
    let observer_ctrl = ctrl.clone();
    let observer_waiting = second_page_waiting.clone();
    let observer_release = release_second_page.clone();
    let observer_observed = observed.clone();
    let observer = thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if observer_waiting.load(Ordering::Acquire)
                && observer_ctrl
                    .preview
                    .get()
                    .is_some_and(|feed| feed.lock().unwrap().details.counts.empty == 1_000)
            {
                observer_observed.store(true, Ordering::Release);
                observer_release.store(true, Ordering::Release);
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        observer_release.store(true, Ordering::Release);
    });
    let plan = cloud::preview(&fixture.dir.0, &job, &ctrl).unwrap();
    observer.join().unwrap();
    assert!(observed.load(Ordering::Acquire));
    assert!(!ctrl
        .preview_rows()
        .iter()
        .any(|(_, _, _, action)| action == "初步·正在核验"));
    assert_eq!(plan.empty_skipped, FILES);
    assert_eq!(plan.len(), 0);
}

#[test]
fn streaming_upload_starts_while_next_remote_directory_is_listed_and_defers_replacement() {
    use crate::{
        cloud,
        store::{End, Job},
    };
    const READY: &str = "/apps/同步/a-ready";
    const WAITING: &str = "/apps/同步/z-wait";
    const NEW: &str = "new.dat";
    const REPLACE: &str = "replace.dat";
    let second_directory_listing = Arc::new(AtomicBool::new(false));
    let precreate_during_listing = Arc::new(AtomicBool::new(false));
    let listing = second_directory_listing.clone();
    let observed = precreate_during_listing.clone();
    let new_path = format!("{READY}/{NEW}");
    let old_path = format!("{READY}/{REPLACE}");
    let fixture = Fixture::mocked(move |_, head, body| {
        let url = Url::parse(&format!(
            "http://localhost{}",
            head.split_whitespace().nth(1).unwrap()
        ))
        .unwrap();
        let mut params = url
            .query_pairs()
            .into_owned()
            .collect::<std::collections::HashMap<_, _>>();
        if params.get("method").is_none_or(|method| method != "upload") {
            if let Ok(form) = std::str::from_utf8(body) {
                if let Ok(form_url) = Url::parse(&format!("http://localhost/?{form}")) {
                    params.extend(form_url.query_pairs().into_owned());
                }
            }
        }
        match params.get("method").map(String::as_str).unwrap_or_default() {
            "uinfo" => Reply::json(json!({"errno":0,"uk":123,"vip_type":0})),
            "list" => match params["dir"].as_str() {
                ROOT => Reply::json(json!({"errno":0,"list":[
                    {"path":WAITING,"fs_id":3,"isdir":1},
                    {"path":READY,"fs_id":2,"isdir":1}
                ]})),
                READY => Reply::json(json!({"errno":0,"list":[{
                    "path":old_path,"fs_id":51,"isdir":0,"size":1,
                    "local_mtime":1700000000,"md5":"old-version"
                }]})),
                WAITING => {
                    listing.store(true, Ordering::Release);
                    let mut reply = Reply::json(json!({"errno":0,"list":[]}));
                    reply.until_next = true;
                    reply
                }
                other => panic!("unexpected directory listing {other}"),
            },
            "precreate" => {
                let path = &params["path"];
                assert_eq!(
                    path, &new_path,
                    "only a target-missing file may stream before approval"
                );
                assert!(
                    listing.load(Ordering::Acquire),
                    "upload began before the later directory list"
                );
                observed.store(true, Ordering::Release);
                Reply::json(
                    json!({"errno":0,"path":new_path,"uploadid":"stream-new","block_list":[]}),
                )
            }
            "locateupload" => Reply::json(json!({"error_code":0,"host":"c.pcs.baidu.com"})),
            "upload" => {
                assert!(body.windows(SAMPLE.len()).any(|part| part == SAMPLE));
                Reply::json(json!({"md5":format!("{:x}", Md5::digest(SAMPLE))}))
            }
            "create" => {
                assert_eq!(params["path"], new_path);
                Reply::json(
                    json!({"errno":0,"path":new_path,"fs_id":99,"isdir":0,"size":SAMPLE.len()}),
                )
            }
            "filemetas" => Reply::json(json!({"errno":0,"info":[{
                "path":new_path,"fs_id":99,"isdir":0,"size":SAMPLE.len(),
                "local_mtime":1700000000,"md5":format!("{:x}", Md5::digest(SAMPLE))
            }]})),
            "filemanager" => panic!("replacement must wait for explicit task approval"),
            other => panic!("unexpected request method {other}"),
        }
    });
    let root = fixture.dir.path("边扫边传");
    fs::create_dir_all(root.join("a-ready")).unwrap();
    fs::create_dir_all(root.join("z-wait")).unwrap();
    fs::write(root.join("a-ready").join(NEW), SAMPLE).unwrap();
    fs::write(root.join("a-ready").join(REPLACE), b"newer local bytes").unwrap();
    let job = Job {
        source: End::local(root.display().to_string()),
        target: fixture.remote(false),
        workers: 2,
        ..Default::default()
    };
    let plan =
        cloud::preview_and_stream_new_files(&fixture.dir.0, &job, &Control::default()).unwrap();
    assert!(precreate_during_listing.load(Ordering::Acquire));
    assert_eq!(plan.len(), 2);
    assert_eq!(plan.row(0).1, "a-ready/new.dat");
    assert_eq!(plan.row(1).1, "a-ready/replace.dat");
    assert!(plan.row(1).0.contains("替换"));
}
