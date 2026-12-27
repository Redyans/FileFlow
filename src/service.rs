//! Optional service host. Only SCM starts this path; the GUI never installs a service.
use crate::Control;
use std::{
    ffi::c_void,
    io,
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::{mpsc, Arc, OnceLock},
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR},
    System::Services::*,
};

type Outcome = Result<(), String>;
type Runner = fn(Arc<Control>) -> Outcome;
static RUN: OnceLock<Runner> = OnceLock::new();
static FINISHED: OnceLock<Outcome> = OnceLock::new();
static SIGNAL: OnceLock<mpsc::Sender<Signal>> = OnceLock::new();
const NAME: &str = "FileFlow\0";

enum Signal {
    Stop,
    Done(Outcome),
}

/// Enter once on the main thread of the dedicated service process.
pub fn dispatch(run: Runner) -> Outcome {
    RUN.set(run).map_err(|_| "服务调度器重复启动")?;
    let mut name = NAME.encode_utf16().collect::<Vec<_>>();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: name and the sentinel-terminated service table live until SCM returns.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(format!(
            "无法连接 Windows 服务管理器，请用服务管理器启动 FileFlow（{}）",
            io::Error::last_os_error()
        ));
    }
    FINISHED
        .get()
        .cloned()
        .unwrap_or_else(|| Err("服务入口未正常结束".into()))
}

fn handle(code: u32, tx: &mpsc::Sender<Signal>) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            let _ = tx.send(Signal::Stop);
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn handler(
    code: u32,
    _kind: u32,
    _data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    // All status updates are serialized on the service thread. Never wait here.
    SIGNAL
        .get()
        .map_or(ERROR_CALL_NOT_IMPLEMENTED, |tx| handle(code, tx))
}

fn status(state: u32, checkpoint: u32, failed: bool) -> SERVICE_STATUS {
    let pending = matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING);
    SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: if failed {
            ERROR_SERVICE_SPECIFIC_ERROR
        } else {
            NO_ERROR
        },
        dwServiceSpecificExitCode: u32::from(failed),
        dwCheckPoint: if pending { checkpoint } else { 0 },
        dwWaitHint: if pending { 10000 } else { 0 },
    }
}

fn report(handle: SERVICE_STATUS_HANDLE, value: SERVICE_STATUS) -> Outcome {
    // SAFETY: handle was obtained from RegisterServiceCtrlHandlerExW and
    // remains valid until SERVICE_STOPPED is reported.
    if unsafe { SetServiceStatus(handle, &value) } == 0 {
        Err(format!(
            "无法报告服务状态（{}）",
            io::Error::last_os_error()
        ))
    } else {
        Ok(())
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let (tx, rx) = mpsc::channel();
    if SIGNAL.set(tx.clone()).is_err() {
        return;
    }
    let name = NAME.encode_utf16().collect::<Vec<_>>();
    // SAFETY: name is NUL terminated. Callback state is process-wide and
    // never refers to memory on the stack of this service thread.
    let handle =
        unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(handler), ptr::null()) };
    if handle.is_null() {
        let _ = FINISHED.set(Err(format!(
            "无法注册服务控制处理器（{}）",
            io::Error::last_os_error()
        )));
        return;
    }
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let run = *RUN.get().ok_or("调度器尚未就绪")?;
        supervise(run, tx, rx, |s| report(handle, s))
    }))
    .unwrap_or_else(|_| Err("服务入口异常结束".into()));
    let stopped = status(SERVICE_STOPPED, 0, outcome.is_err());
    let _ = FINISHED.set(outcome);
    // SCM owns the status handle. Announce STOPPED exactly once, after all work ends.
    let _ = report(handle, stopped);
}

fn supervise(
    run: Runner,
    tx: mpsc::Sender<Signal>,
    rx: mpsc::Receiver<Signal>,
    mut report: impl FnMut(SERVICE_STATUS) -> Outcome,
) -> Outcome {
    report(status(SERVICE_START_PENDING, 1, false))?;
    let ctrl = Arc::new(Control::default());
    let worker_ctrl = Arc::clone(&ctrl);
    let worker = thread::Builder::new()
        .name("FileFlow-scheduler".into())
        .spawn(move || {
            let outcome = catch_unwind(AssertUnwindSafe(|| run(worker_ctrl)))
                .unwrap_or_else(|_| Err("服务调度器异常退出".into()));
            let _ = tx.send(Signal::Done(outcome));
        })
        .map_err(|e| e.to_string())?;
    let mut reported = report(status(SERVICE_RUNNING, 0, false));
    if reported.is_err() {
        ctrl.cancel();
    }
    let mut checkpoint = 0;
    let result = loop {
        let event = if !ctrl.cancelled() {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        } else {
            checkpoint += 1;
            if reported.is_ok() {
                reported = report(status(SERVICE_STOP_PENDING, checkpoint, false));
            }
            rx.recv_timeout(Duration::from_secs(2))
        };
        match event {
            Ok(Signal::Stop) => ctrl.cancel(),
            Ok(Signal::Done(outcome)) => break outcome,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                ctrl.cancel();
                break Err("服务调度器失去连接".into());
            }
        }
    };
    worker.join().map_err(|_| "服务调度器未正常结束")?;
    reported.and(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scm_stop_and_shutdown_cancel_scheduler_without_registering_service() {
        for code in [SERVICE_CONTROL_STOP, SERVICE_CONTROL_SHUTDOWN] {
            let (tx, rx) = mpsc::channel();
            assert_eq!(handle(SERVICE_CONTROL_INTERROGATE, &tx), NO_ERROR);
            assert_eq!(handle(12345, &tx), ERROR_CALL_NOT_IMPLEMENTED);
            assert!(rx.try_recv().is_err());
            assert_eq!(handle(code, &tx), NO_ERROR);
            let mut states = Vec::new();
            supervise(
                |ctrl| {
                    while !ctrl.cancelled() {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Ok(())
                },
                tx,
                rx,
                |value| {
                    states.push(value);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(states[0].dwCurrentState, SERVICE_START_PENDING);
            assert_eq!(states[0].dwControlsAccepted, 0);
            assert_eq!(states[1].dwCurrentState, SERVICE_RUNNING);
            assert_eq!(
                states[1].dwControlsAccepted,
                SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
            );
            assert_eq!(states[2].dwCurrentState, SERVICE_STOP_PENDING);
            assert_eq!(states[2].dwCheckPoint, 1);
        }
    }

    #[test]
    fn scheduler_error_is_not_a_clean_stop() {
        let (tx, rx) = mpsc::channel();
        let outcome = supervise(|_| Err("设置文件无效".into()), tx, rx, |_| Ok(()));
        assert_eq!(outcome.unwrap_err(), "设置文件无效");
        let stopped = status(SERVICE_STOPPED, 0, true);
        assert_eq!(stopped.dwWin32ExitCode, ERROR_SERVICE_SPECIFIC_ERROR);
        assert_eq!(stopped.dwServiceSpecificExitCode, 1);
        assert_eq!(stopped.dwWaitHint, 0);
    }
}
