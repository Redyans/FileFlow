//! Keep the standard Windows title bar. Only its Close button has a variable
//! meaning. Its tooltip and MSAA name use the same text as the settings panel.
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    ffi::c_void,
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::{
    core::{IUnknown_Vtbl, GUID, HRESULT, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RPC_E_CHANGED_MODE, WPARAM},
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        },
        UI::{
            Accessibility::{CLSID_AccPropServices, NotifyWinEvent, PROPID_ACC_NAME},
            Controls::{
                InitCommonControlsEx, HOVER_DEFAULT, ICC_WIN95_CLASSES, INITCOMMONCONTROLSEX,
                TOOLTIPS_CLASSW, TTF_TRACK, TTF_TRANSPARENT, TTM_ADDTOOLW, TTM_TRACKACTIVATE,
                TTM_TRACKPOSITION, TTM_UPDATETIPTEXTW, TTS_ALWAYSTIP, TTS_NOPREFIX, TTTOOLINFOW,
            },
            Input::KeyboardAndMouse::{
                TrackMouseEvent, TME_HOVER, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT,
            },
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
};

// OBJID_TITLEBAR children 2, 3, 4, 5 are Minimize, Maximize, Help and Close.
const CLOSE: u32 = 5;

pub(crate) struct Caption {
    hwnd: HWND,
    tip: HWND,
    label: &'static str,
}

impl Caption {
    pub(crate) fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let hwnd = match cc.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => h.hwnd.get() as HWND,
            _ => null_mut(),
        };
        Self {
            hwnd,
            tip: null_mut(),
            label: "",
        }
    }

    pub(crate) fn set_label(&mut self, label: &'static str) {
        if self.hwnd.is_null() || self.label == label {
            return;
        }
        let mut text: Vec<u16> = label.encode_utf16().chain([0]).collect();
        let mut tool = tool_info(self.hwnd);
        tool.lpszText = text.as_mut_ptr();
        // All calls run on the window thread. The common control copies the
        // text synchronously. The subclass carries only an owned HWND, never
        // a pointer into the movable Rust app or a borrowed string.
        unsafe {
            if self.label.is_empty() {
                let tip = make_tip(&tool);
                if SetWindowSubclass(self.hwnd, Some(caption_proc), 1, tip as usize) == 0 {
                    if !tip.is_null() {
                        DestroyWindow(tip);
                    }
                    return;
                }
                self.tip = tip;
            } else if !self.tip.is_null() {
                SendMessageW(self.tip, TTM_UPDATETIPTEXTW, 0, &tool as *const _ as LPARAM);
            }
            set_name(self.hwnd, text.as_ptr());
        }
        self.label = label;
    }
}

impl Drop for Caption {
    fn drop(&mut self) {
        unsafe {
            if !self.label.is_empty() && RemoveWindowSubclass(self.hwnd, Some(caption_proc), 1) != 0
            {
                set_name(self.hwnd, null());
                if !self.tip.is_null() {
                    DestroyWindow(self.tip);
                }
            }
        }
    }
}

fn tool_info(hwnd: HWND) -> TTTOOLINFOW {
    TTTOOLINFOW {
        // TTTOOLINFOW_V2_SIZE works with both v5.82 and v6 common controls.
        cbSize: std::mem::offset_of!(TTTOOLINFOW, lpReserved) as u32,
        hwnd,
        uId: CLOSE as usize,
        uFlags: TTF_TRACK | TTF_TRANSPARENT,
        ..Default::default()
    }
}

unsafe fn make_tip(tool: &TTTOOLINFOW) -> HWND {
    InitCommonControlsEx(&INITCOMMONCONTROLSEX {
        dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_WIN95_CLASSES,
    });
    let tip = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
        TOOLTIPS_CLASSW,
        null(),
        WS_POPUP | TTS_NOPREFIX | TTS_ALWAYSTIP,
        0,
        0,
        0,
        0,
        tool.hwnd,
        null_mut(),
        null_mut(),
        null(),
    );
    if !tip.is_null() && SendMessageW(tip, TTM_ADDTOOLW, 0, tool as *const _ as LPARAM) == 0 {
        DestroyWindow(tip);
        return null_mut();
    }
    tip
}

unsafe extern "system" fn caption_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let tip = data as HWND;
    if msg == WM_NCDESTROY {
        // Windows already destroys owned popups when their owner closes.
        RemoveWindowSubclass(hwnd, Some(caption_proc), id);
        set_name(hwnd, null());
    } else if !tip.is_null() {
        let tool = tool_info(hwnd);
        let info = &tool as *const _ as LPARAM;
        match msg {
            WM_NCMOUSEMOVE if w == HTCLOSE as usize => {
                if IsWindowVisible(tip) == 0 {
                    TrackMouseEvent(&mut TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        hwndTrack: hwnd,
                        dwFlags: TME_NONCLIENT | TME_HOVER | TME_LEAVE,
                        dwHoverTime: HOVER_DEFAULT,
                    });
                }
            }
            WM_NCMOUSEHOVER if w == HTCLOSE as usize => {
                SendMessageW(tip, TTM_TRACKPOSITION, 0, l);
                SendMessageW(tip, TTM_TRACKACTIVATE, 1, info);
                return 0;
            }
            WM_NCMOUSEMOVE | WM_NCMOUSELEAVE | WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN
            | WM_CANCELMODE | WM_ACTIVATE | WM_SIZE | WM_CLOSE | WM_KEYDOWN => {
                if IsWindowVisible(tip) != 0 {
                    SendMessageW(tip, TTM_TRACKACTIVATE, 0, info);
                }
            }
            _ => {}
        }
    }
    // Keep native hit testing, visual feedback, snap layouts and all clicks.
    DefSubclassProc(hwnd, msg, w, l)
}

// windows-sys exposes the CLSID and property ID, but no COM interface.
// The prefix below follows IAccPropServices in oleacc.h through ClearHwndProps.
#[repr(C)]
struct AccPropServices {
    base: IUnknown_Vtbl,
    unused: [usize; 4],
    set_hwnd_prop_str:
        unsafe extern "system" fn(*mut c_void, HWND, u32, u32, GUID, PCWSTR) -> HRESULT,
    set_hwnd_prop_server: usize,
    clear_hwnd_props:
        unsafe extern "system" fn(*mut c_void, HWND, u32, u32, *const GUID, i32) -> HRESULT,
}

unsafe fn set_name(hwnd: HWND, text: PCWSTR) {
    const IID: GUID = GUID::from_u128(0x6e26e776_04f0_495d_80e4_3330352e3169);
    let init = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
    if init < 0 && init != RPC_E_CHANGED_MODE {
        return;
    }
    let mut service = null_mut();
    if CoCreateInstance(
        &CLSID_AccPropServices,
        null_mut(),
        CLSCTX_INPROC_SERVER,
        &IID,
        &mut service,
    ) >= 0
    {
        let vtable = &**service.cast::<*const AccPropServices>();
        let object = OBJID_TITLEBAR as u32;
        if text.is_null() {
            (vtable.clear_hwnd_props)(service, hwnd, object, CLOSE, &PROPID_ACC_NAME, 1);
        } else if (vtable.set_hwnd_prop_str)(service, hwnd, object, CLOSE, PROPID_ACC_NAME, text)
            >= 0
        {
            NotifyWinEvent(EVENT_OBJECT_NAMECHANGE, hwnd, OBJID_TITLEBAR, CLOSE as i32);
        }
        (vtable.base.Release)(service);
    }
    if init >= 0 {
        CoUninitialize();
    }
}
