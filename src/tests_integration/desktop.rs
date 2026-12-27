//! 显式运行的便携版验收。只操作复制出的 EXE、当前测试 PID 和两个临时盘符。
use super::{archived, until, Case};
use crate::{
    core::JobMode,
    engine, platform,
    queue::Queue,
    store::{self, End, Job, Record, Settings, Trigger},
    virtual_drive::{free, Mapping},
    Control,
};
use std::{
    fs,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HWND, LPARAM, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        CreateProcessW, GetExitCodeProcess, WaitForSingleObject, CREATE_NO_WINDOW,
        PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW,
    },
    UI::WindowsAndMessaging::{
        EnumWindows, FindWindowW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, PostMessageW,
        ShowWindowAsync, SW_HIDE, SW_MINIMIZE, WM_CLOSE, WM_COMMAND,
    },
};

fn approve(data: &Path, job: &mut Job) {
    let mut queue = Queue::default();
    let plan = engine::preview(data, job, &Control::default()).unwrap();
    queue.push(job.clone(), Some(plan)).unwrap();
    until(|| {
        for done in queue.tick(data, std::slice::from_ref(job)) {
            done.result.unwrap();
            *job = done.approved.expect("首次手动运行应激活此计划");
        }
        queue.empty()
    });
    assert!(job.armed());
}

fn window(pid: u32) -> HWND {
    unsafe extern "system" fn find(hwnd: HWND, param: LPARAM) -> i32 {
        // SAFETY: EnumWindows 同步执行，参数在回调结束前有效。
        let search = unsafe { &mut *(param as *mut (u32, HWND)) };
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut owner) };
        if owner == search.0 {
            let mut text = [0u16; 128];
            let len = unsafe { GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32) };
            if len > 0 && String::from_utf16_lossy(&text[..len as usize]).contains("文件同步与备份")
            {
                search.1 = hwnd;
                return 0;
            }
        }
        1
    }
    let mut search: (u32, HWND) = (pid, null_mut());
    unsafe { EnumWindows(Some(find), (&mut search as *mut (u32, HWND)) as LPARAM) };
    search.1
}

fn tray_window(pid: u32) -> HWND {
    let mut owner = 0;
    unsafe {
        let hwnd = FindWindowW(windows_sys::core::w!("WinTool.FileFlow.Tray.v1"), null());
        if !hwnd.is_null() && GetWindowThreadProcessId(hwnd, &mut owner) != 0 && owner == pid {
            return hwnd;
        }
    }
    null_mut()
}

struct Desktop {
    process: PROCESS_INFORMATION,
    case: Option<Case>,
    letters: [char; 2],
    started: Instant,
    closed: Option<bool>,
}

impl Desktop {
    fn launch(case: Case, letters: [char; 2]) -> Self {
        let path = case.dir.join("FileFlow.exe");
        let exe_source = std::env::var_os("FILEFLOW_TEST_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("dist/FileFlow.exe"));
        fs::copy(exe_source, &path).unwrap();
        store::writable(&case.data).unwrap();
        let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        let exe = wide(&path);
        let cwd = wide(&case.dir);
        let mut args: Vec<_> = "FileFlow.exe --autostart\0".encode_utf16().collect();
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: SW_HIDE as u16,
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        let started = Instant::now();
        // SAFETY: 绝对应用路径与可写参数缓冲分开传递，子进程不继承句柄。
        let ok = unsafe {
            CreateProcessW(
                exe.as_ptr(),
                args.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_NO_WINDOW,
                null(),
                cwd.as_ptr(),
                &startup,
                &mut process,
            )
        };
        assert_ne!(ok, 0, "启动失败：{}", std::io::Error::last_os_error());
        unsafe { CloseHandle(process.hThread) };
        Self {
            process,
            case: Some(case),
            letters,
            started,
            closed: None,
        }
    }

    fn wait(&self, stage: &str, seconds: u64, mut ready: impl FnMut() -> bool) {
        let stage_start = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(seconds);
        loop {
            assert_eq!(
                unsafe { WaitForSingleObject(self.process.hProcess, 0) },
                WAIT_TIMEOUT,
                "{stage}期间进程已退出，请确认没有其他 FileFlow 实例"
            );
            if ready() {
                eprintln!(
                    "{stage} +{:.2}s, 本步 {:.2}s",
                    self.started.elapsed().as_secs_f32(),
                    stage_start.elapsed().as_secs_f32()
                );
                return;
            }
            assert!(Instant::now() < deadline, "{stage}超时");
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn close(&mut self) -> bool {
        if let Some(ok) = self.closed {
            return ok;
        }
        if unsafe { WaitForSingleObject(self.process.hProcess, 0) } == WAIT_TIMEOUT {
            let hwnd = window(self.process.dwProcessId);
            if !hwnd.is_null() {
                unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
            }
            for _ in 0..50 {
                if unsafe { WaitForSingleObject(self.process.hProcess, 50) } != WAIT_TIMEOUT {
                    break;
                }
                let tray = tray_window(self.process.dwProcessId);
                if !tray.is_null() {
                    unsafe { PostMessageW(tray, WM_COMMAND, 5, 0) };
                    break;
                }
            }
        }
        let stopped =
            unsafe { WaitForSingleObject(self.process.hProcess, 12_000) } == WAIT_OBJECT_0;
        let mut code = 1;
        let ok = stopped
            && unsafe { GetExitCodeProcess(self.process.hProcess, &mut code) } != 0
            && code == 0
            && self.letters.iter().all(|&l| free(platform::drives(), l));
        self.closed = Some(ok);
        ok
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        if !self.close() {
            // 不能强杀进程或删除尚有映射/后台任务在使用的目录。
            if let Some(case) = self.case.take() {
                eprintln!(
                    "未安全退出，保留测试目录 {}，PID {}",
                    case.dir.display(),
                    self.process.dwProcessId
                );
                std::mem::forget(case);
            }
        }
        unsafe { CloseHandle(self.process.hProcess) };
    }
}

#[test]
#[ignore = "仅在隔离副本中验证托盘、暂停、重复启动、窗口切换和盘符释放"]
fn resident_tray_roundtrip() {
    let mut case = Case::new("托盘 静默启动");
    let mask = platform::drives();
    let mut available = ('I'..='Z').rev().filter(|&l| free(mask, l));
    let letters = [available.next().unwrap(), available.next().unwrap()];
    case.job.trigger = Trigger::Watch;
    case.job.mode = JobMode::Mirror;
    case.job.auto_replace = true;
    case.job.virtual_drive = Some(Mapping {
        enabled: true,
        source: true,
        letter: letters[0],
    });
    fs::write(case.src.join("keep"), b"1").unwrap();
    approve(&case.data, &mut case.job);
    let mut settings = Settings {
        jobs: vec![case.job.clone()],
        ..Default::default()
    };
    settings.runtime.quiet_login = true;
    settings.runtime.close_action = store::CloseAction::Tray;
    settings.runtime.policy.local_mib = 1;
    store::save(&case.data, &settings).unwrap();
    fs::write(case.src.join("before"), b"2").unwrap();
    let mut app = Desktop::launch(case, letters);
    let case = app.case.as_ref().unwrap();
    let pid = app.process.dwProcessId;
    let mounted = PathBuf::from(format!("{}:\\", letters[0]));
    let mapped =
        || fs::canonicalize(&mounted).is_ok_and(|p| p == fs::canonicalize(&case.src).unwrap());
    let command = |id: usize| {
        let t = tray_window(pid);
        assert!(!t.is_null());
        assert_ne!(unsafe { PostMessageW(t, WM_COMMAND, id, 0) }, 0);
    };
    app.wait("静默托盘和盘符", 20, || {
        !tray_window(pid).is_null() && mapped()
    });
    assert!(window(pid).is_null());
    app.wait("托盘启动补扫", 8, || case.dst.join("before").exists());
    command(2);
    thread::sleep(Duration::from_millis(300));
    assert!(mapped());
    fs::write(mounted.join("paused"), b"3").unwrap();
    thread::sleep(Duration::from_millis(1500));
    assert!(!case.dst.join("paused").exists());
    command(3);
    app.wait("暂停期间变更恢复", 8, || {
        case.dst.join("paused").exists()
    });
    thread::sleep(Duration::from_millis(350));
    fs::remove_file(case.dst.join("before")).unwrap();
    command(4);
    app.wait("托盘立即执行", 8, || case.dst.join("before").exists());
    for i in 0..2 {
        if i == 0 {
            use std::os::windows::process::CommandExt;
            let result = std::process::Command::new(case.dir.join("FileFlow.exe"))
                .current_dir(&case.dir)
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .unwrap();
            assert!(result.success());
        } else {
            command(1);
        }
        app.wait("托盘恢复主窗口", 20, || {
            !window(pid).is_null() && tray_window(pid).is_null()
        });
        assert!(mapped());
        thread::sleep(Duration::from_millis(650));
        if i == 0 {
            fs::write(mounted.join("transfer"), vec![5u8; 3 * 1024 * 1024]).unwrap();
            thread::sleep(Duration::from_millis(1450));
            assert!(!case.dst.join("transfer").exists());
        }
        let hwnd = window(pid);
        assert_ne!(unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) }, 0);
        app.wait("主窗口关闭到托盘", 12, || {
            !tray_window(pid).is_null() && window(pid).is_null()
        });
        assert!(mapped());
        if i == 0 {
            app.wait("跨窗口切换传输", 12, || {
                case.dst.join("transfer").exists()
            });
            assert_eq!(
                fs::read(case.dst.join("transfer")).unwrap(),
                vec![5u8; 3 * 1024 * 1024]
            );
        }
    }
    fs::write(mounted.join("after"), b"4").unwrap();
    app.wait("恢复后通知", 8, || case.dst.join("after").exists());
    assert!(app.close());
    assert!(tray_window(pid).is_null());
}

#[test]
#[ignore = "仅用于 dist 桌面验收，需两个空闲盘符且没有其他 FileFlow 实例，约 65 秒"]
fn minimized_portable_watch_and_interval() {
    let mut case = Case::new("便携 桌面验收");
    let mask = platform::drives();
    let mut free_letters = ('I'..='Z').rev().filter(|&l| free(mask, l));
    let letters = [free_letters.next().unwrap(), free_letters.next().unwrap()];
    let alias = |letter| {
        Some(Mapping {
            letter,
            enabled: true,
            source: true,
        })
    };
    case.job.name = "实时镜像".into();
    case.job.trigger = Trigger::Watch;
    case.job.mode = JobMode::Mirror;
    case.job.auto_replace = true;
    case.job.virtual_drive = alias(letters[0]);
    fs::write(case.src.join("保留.txt"), b"keep").unwrap();
    approve(&case.data, &mut case.job);

    let timed_src = case.dir.join("定时 源");
    let timed_dst = case.dir.join("定时 目标");
    fs::create_dir(&timed_src).unwrap();
    fs::write(timed_src.join("基线.txt"), b"baseline").unwrap();
    let mut timed = Job {
        name: "定时备份".into(),
        source: End::local(timed_src.display().to_string()),
        target: End::local(timed_dst.display().to_string()),
        trigger: Trigger::Minutes,
        minutes: 1,
        virtual_drive: alias(letters[1]),
        ..Default::default()
    };
    approve(&case.data, &mut timed);
    store::save(
        &case.data,
        &Settings {
            jobs: vec![case.job.clone(), timed.clone()],
            runtime: store::RuntimeOptions {
                close_action: store::CloseAction::Exit,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    fs::write(case.src.join("启动补扫.txt"), b"offline").unwrap();
    let mut app = Desktop::launch(case, letters);
    let case = app.case.as_ref().unwrap();
    let pid = app.process.dwProcessId;
    app.wait("主窗口", 20, || !window(pid).is_null());
    let hwnd = window(pid);
    assert!(!hwnd.is_null());
    unsafe { ShowWindowAsync(hwnd, SW_MINIMIZE) };
    app.wait("最小化", 8, || unsafe { IsIconic(hwnd) != 0 });

    let [live, clock] = letters.map(|l| PathBuf::from(format!("{l}:\\")));
    let verify = |root: &Path, src: &Path| {
        assert_eq!(
            fs::canonicalize(root).unwrap(),
            fs::canonicalize(src).unwrap()
        )
    };
    app.wait("盘符挂载", 15, || live.is_dir() && clock.is_dir());
    verify(&live, &case.src);
    verify(&clock, &timed_src);
    let has = |path: PathBuf, expected: &[u8]| fs::read(path).is_ok_and(|data| data == expected);
    fs::write(clock.join("分钟任务.txt"), b"every minute").unwrap();
    app.wait("启动补扫", 18, || {
        has(case.dst.join("启动补扫.txt"), b"offline")
    });
    let a = "版本 一.txt";
    let b = "改名 二.txt";
    // 让队列和首屏重绘彻底结束，覆盖空闲最小化窗口从通知唤醒的路径。
    thread::sleep(Duration::from_secs(2));
    verify(&live, &case.src);
    fs::write(live.join(a), b"v1").unwrap();
    app.wait("新增", 15, || has(case.dst.join(a), b"v1"));
    verify(&live, &case.src);
    fs::write(live.join(a), b"v2").unwrap();
    app.wait("修改", 15, || has(case.dst.join(a), b"v2"));
    assert!(archived(&case.dst, a, b"v1"));
    verify(&live, &case.src);
    fs::rename(live.join(a), live.join(b)).unwrap();
    app.wait("改名", 15, || {
        !case.dst.join(a).exists() && has(case.dst.join(b), b"v2")
    });
    assert!(archived(&case.dst, a, b"v2"));
    verify(&live, &case.src);
    fs::remove_file(live.join(b)).unwrap();
    app.wait("删除", 15, || {
        !case.dst.join(b).exists() && archived(&case.dst, b, b"v2")
    });
    assert!(has(case.dst.join("保留.txt"), b"keep"));
    assert!(has(case.src.join("保留.txt"), b"keep"));
    app.wait("一分钟定时备份", 75, || {
        if !has(timed_dst.join("分钟任务.txt"), b"every minute") {
            return false;
        }
        assert!(
            app.started.elapsed() >= Duration::from_secs(59),
            "定时任务提前执行"
        );
        Record::recent(&case.data)
            .iter()
            .filter(|r| r.job == timed.approved[..8] && r.level == "INFO")
            .count()
            >= 2
    });
    assert_ne!(unsafe { IsIconic(hwnd) }, 0);
    assert!(app.close(), "复制版未正常退出或盘符未释放");
}
