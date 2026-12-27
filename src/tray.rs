//! 托盘线程独占隐藏的顶层窗口。任务执行和打开盘符都由应用层处理。
use std::{
    cell::Cell,
    mem::size_of,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
        Arc, Mutex, Weak,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use windows_sys::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD,
                NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NINF_KEY, NIN_SELECT, NOTIFYICONDATAW,
                NOTIFYICON_VERSION_4,
            },
            WindowsAndMessaging::*,
        },
    },
};

const CLASS: PCWSTR = w!("WinTool.FileFlow.Tray.v1");
const ACTIVATE: u32 = WM_APP + 71;
const NOTIFY: u32 = WM_APP + 72;
const UPDATE: u32 = WM_APP + 73;
const STOP: u32 = WM_APP + 74;
const SHOW: usize = 1;
const PAUSE: usize = 2;
const RESUME: usize = 3;
const SYNC: usize = 4;
const EXIT: usize = 5;
const DRIVE: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Show,
    Pause,
    Resume,
    Sync,
    Open(char),
    Exit,
    Wake,
}

pub fn activate() -> bool {
    unsafe {
        let hwnd = FindWindowW(CLASS, null());
        if hwnd.is_null() {
            return false;
        }
        let mut pid = 0;
        if GetWindowThreadProcessId(hwnd, &mut pid) != 0 {
            AllowSetForegroundWindow(pid);
        }
        PostMessageW(hwnd, ACTIVATE, 0, 0) != 0
    }
}

#[derive(Default, Clone)]
struct View {
    paused: bool,
    letters: Vec<char>,
    status: String,
}
impl View {
    fn command(&self, id: usize) -> Option<Action> {
        match id {
            SHOW => Some(Action::Show),
            PAUSE if !self.paused => Some(Action::Pause),
            RESUME if self.paused => Some(Action::Resume),
            SYNC if !self.paused => Some(Action::Sync),
            EXIT => Some(Action::Exit),
            _ => self
                .letters
                .iter()
                .copied()
                .find(|&c| DRIVE + c as usize == id)
                .map(Action::Open),
        }
    }
}

pub struct Tray {
    hwnd: isize,
    worker: Option<JoinHandle<()>>,
    events: Receiver<Action>,
    sender: Weak<SyncSender<Action>>,
    pending: Arc<AtomicBool>,
    view: Arc<Mutex<View>>,
}

impl Tray {
    pub fn new() -> Result<Self, String> {
        let (ready, opened) = mpsc::sync_channel(1);
        let (tx, events) = mpsc::sync_channel(64);
        let tx = Arc::new(tx);
        let sender = Arc::downgrade(&tx);
        let view = Arc::new(Mutex::new(View::default()));
        let shared = view.clone();
        let worker = thread::Builder::new()
            .name("FileFlow-Tray".into())
            .spawn(move || run(ready, tx, shared))
            .map_err(|_| "无法创建托盘线程，请检查系统资源")?;
        let hwnd = match opened.recv() {
            Ok(hwnd) => hwnd,
            Err(_) => {
                let _ = worker.join();
                return Err("无法创建托盘图标，请确认 Windows 资源管理器正在运行".into());
            }
        };
        Ok(Self {
            hwnd,
            worker: Some(worker),
            events,
            sender,
            pending: Arc::default(),
            view,
        })
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<Action> {
        match self.events.recv_timeout(timeout) {
            Ok(action) => {
                if action == Action::Wake {
                    self.pending.store(false, Ordering::Release);
                }
                Some(action)
            }
            Err(RecvTimeoutError::Disconnected) => Some(Action::Show),
            Err(RecvTimeoutError::Timeout) => None,
        }
    }

    pub fn waker(&self) -> Arc<dyn Fn() + Send + Sync> {
        let sender = self.sender.clone();
        let pending = self.pending.clone();
        Arc::new(move || {
            if !pending.swap(true, Ordering::AcqRel)
                && !sender
                    .upgrade()
                    .is_some_and(|s| s.try_send(Action::Wake).is_ok())
            {
                pending.store(false, Ordering::Release);
            }
        })
    }

    pub fn update(&self, paused: bool, mut letters: Vec<char>, status: &str) {
        letters.retain(|&c| matches!(c, 'D'..='Z'));
        letters.sort_unstable();
        letters.dedup();
        let mut view = self.view.lock().unwrap_or_else(|e| e.into_inner());
        if view.paused == paused && view.letters == letters && view.status == status {
            return;
        }
        view.paused = paused;
        view.letters = letters;
        view.status.clear();
        view.status.push_str(status);
        drop(view);
        unsafe { PostMessageW(self.hwnd as HWND, UPDATE, 0, 0) };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            if !worker.is_finished() {
                // 菜单打开时 Windows 正在运行嵌套消息循环，通知窗口先结束菜单。
                unsafe { SendNotifyMessageW(self.hwnd as HWND, STOP, 0, 0) };
            }
            let _ = worker.join();
        }
    }
}

struct Owner {
    tx: Arc<SyncSender<Action>>,
    view: Arc<Mutex<View>>,
    explorer: u32,
    icon: HICON,
    retry: Cell<u8>,
    menu: Cell<bool>,
}

fn run(ready: SyncSender<isize>, tx: Arc<SyncSender<Action>>, view: Arc<Mutex<View>>) {
    // 隐藏顶层窗口可收到 Explorer 重启广播，消息窗口 HWND_MESSAGE 收不到。
    unsafe {
        let instance = GetModuleHandleW(null());
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: CLASS,
            ..Default::default()
        };
        if instance.is_null() || RegisterClassW(&class) == 0 {
            return;
        }
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS,
            w!("FileFlow"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if !hwnd.is_null() {
            let owner = Owner {
                tx,
                view,
                explorer: RegisterWindowMessageW(w!("TaskbarCreated")),
                icon: LoadImageW(
                    instance,
                    1 as PCWSTR,
                    IMAGE_ICON,
                    GetSystemMetrics(SM_CXSMICON),
                    GetSystemMetrics(SM_CYSMICON),
                    0,
                ),
                retry: Cell::new(0),
                menu: Cell::new(false),
            };
            // 仅本线程的窗口过程读取此借用。退出消息循环后先清空，再析构 owner。
            let state = &owner as *const Owner as isize;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state);
            if !owner.icon.is_null()
                && owner.explorer != 0
                && GetWindowLongPtrW(hwnd, GWLP_USERDATA) == state
                && owner.notify(hwnd, NIM_ADD)
            {
                if ready.send(hwnd as isize).is_ok() {
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                owner.notify(hwnd, NIM_DELETE);
            }
            KillTimer(hwnd, 1);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DestroyWindow(hwnd);
            if !owner.icon.is_null() {
                DestroyIcon(owner.icon);
            }
        }
        UnregisterClassW(CLASS, instance);
    }
}

fn tooltip(status: &str) -> [u16; 128] {
    let mut tip = [0; 128];
    let mut len = 0;
    let prefix = if status.is_empty() {
        "FileFlow"
    } else {
        "FileFlow · "
    };
    for c in prefix.chars().chain(status.chars()) {
        if len + c.len_utf16() >= tip.len() || c == '\0' {
            break;
        }
        len += c.encode_utf16(&mut tip[len..]).len();
    }
    tip
}

impl Owner {
    fn send(&self, action: Action) {
        let _ = self.tx.try_send(action);
    }

    unsafe fn notify(&self, hwnd: HWND, op: u32) -> bool {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            hIcon: self.icon,
            uCallbackMessage: NOTIFY,
            szTip: tooltip(&self.view.lock().unwrap_or_else(|e| e.into_inner()).status),
            ..Default::default()
        };
        if Shell_NotifyIconW(op, &data) == 0 {
            return false;
        }
        if op == NIM_ADD {
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
        true
    }

    unsafe fn recover(&self, hwnd: HWND) {
        if self.notify(hwnd, NIM_ADD) || self.notify(hwnd, NIM_MODIFY) {
            KillTimer(hwnd, 1);
            self.retry.set(0);
        } else if self.retry.get() >= 5 || SetTimer(hwnd, 1, 2000, None) == 0 {
            KillTimer(hwnd, 1);
            self.send(Action::Show);
        } else {
            self.retry.set(self.retry.get() + 1);
        }
    }

    unsafe fn popup(&self, hwnd: HWND, mut p: POINT) {
        if self.menu.replace(true) {
            return;
        }
        let menu = CreatePopupMenu();
        if menu.is_null() {
            self.menu.set(false);
            self.send(Action::Show);
            return;
        }
        let view = self.view.lock().unwrap_or_else(|e| e.into_inner()).clone();
        AppendMenuW(menu, MF_STRING, SHOW, w!("打开主窗口"));
        SetMenuDefaultItem(menu, SHOW as u32, 0);
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        if view.paused {
            AppendMenuW(menu, MF_STRING, RESUME, w!("继续全部"));
        } else {
            AppendMenuW(menu, MF_STRING, PAUSE, w!("暂停全部"));
        }
        AppendMenuW(
            menu,
            if view.paused { MF_GRAYED } else { MF_STRING },
            SYNC,
            w!("立即运行已批准的任务"),
        );
        if view.letters.is_empty() {
            AppendMenuW(menu, MF_GRAYED, 0, w!("打开虚拟盘"));
        }
        for letter in view.letters {
            let title: Vec<u16> = format!("打开虚拟盘 {letter}:\0").encode_utf16().collect();
            AppendMenuW(menu, MF_STRING, DRIVE + letter as usize, title.as_ptr());
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, EXIT, w!("退出"));
        if p.x == -1 && p.y == -1 {
            GetCursorPos(&mut p);
        }
        SetForegroundWindow(hwnd);
        TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            p.x,
            p.y,
            0,
            hwnd,
            null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        self.menu.set(false);
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some(owner) = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Owner).as_ref() else {
        return DefWindowProcW(hwnd, msg, w, l);
    };
    match msg {
        ACTIVATE => {
            if owner.menu.get() {
                EndMenu();
            }
            owner.send(Action::Show);
        }
        WM_CLOSE | WM_ENDSESSION if msg == WM_CLOSE || w != 0 => owner.send(Action::Exit),
        STOP => {
            if owner.menu.get() {
                EndMenu();
            }
            PostQuitMessage(0);
        }
        UPDATE => {
            if !owner.notify(hwnd, NIM_MODIFY) && owner.retry.get() == 0 {
                owner.recover(hwnd);
            }
        }
        WM_TIMER if w == 1 => owner.recover(hwnd),
        m if m != 0 && m == owner.explorer => owner.recover(hwnd),
        NOTIFY => {
            let v4 = (l as u32 >> 16) == 1;
            if v4 || w == 1 {
                let event = l as u32 & 0xffff;
                if event == WM_LBUTTONDBLCLK || event == (NIN_SELECT | NINF_KEY) {
                    owner.send(Action::Show);
                } else if event == WM_CONTEXTMENU || (!v4 && event == WM_RBUTTONUP) {
                    let p = if v4 {
                        POINT {
                            x: w as i16 as i32,
                            y: (w >> 16) as i16 as i32,
                        }
                    } else {
                        POINT { x: -1, y: -1 }
                    };
                    owner.popup(hwnd, p);
                }
            }
        }
        WM_COMMAND if l == 0 && w <= u16::MAX as usize => {
            let view = owner.view.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(action) = view.command(w) {
                owner.send(action);
            }
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_rechecks_pause_and_active_drives() {
        let mut view = View::default();
        assert_eq!(view.command(PAUSE), Some(Action::Pause));
        assert_eq!(view.command(RESUME), None);
        assert_eq!(view.command(SYNC), Some(Action::Sync));
        view.paused = true;
        assert_eq!(view.command(SYNC), None);
        assert_eq!(view.command(PAUSE), None);
        assert_eq!(view.command(RESUME), Some(Action::Resume));
        view.letters.push('V');
        let v = DRIVE + 'V' as usize;
        assert_eq!(view.command(v), Some(Action::Open('V')));
        view.letters.clear();
        assert_eq!(view.command(v), None);
        assert_eq!(view.command(EXIT), Some(Action::Exit));
    }

    #[test]
    fn long_tooltip_is_nul_terminated_and_whole_utf16() {
        let tip = tooltip(&format!("状态中{}", "💾".repeat(80)));
        let end = tip.iter().position(|&u| u == 0).unwrap();
        assert!(end >= 126);
        assert!(String::from_utf16(&tip[..end])
            .unwrap()
            .starts_with("FileFlow · 状态中"));
    }

    #[test]
    fn wake_is_coalesced_and_does_not_outlive_owner() {
        let (tx, events) = mpsc::sync_channel(4);
        let tx = Arc::new(tx);
        let tray = Tray {
            hwnd: 0,
            worker: None,
            events,
            sender: Arc::downgrade(&tx),
            pending: Arc::default(),
            view: Arc::default(),
        };
        let wake = tray.waker();
        for _ in 0..100 {
            wake();
        }
        assert_eq!(tray.recv_timeout(Duration::ZERO), Some(Action::Wake));
        assert_eq!(tray.recv_timeout(Duration::ZERO), None);
        wake();
        assert_eq!(tray.recv_timeout(Duration::ZERO), Some(Action::Wake));
        drop(tx);
        wake();
        assert_eq!(tray.recv_timeout(Duration::ZERO), Some(Action::Show));
    }
}
