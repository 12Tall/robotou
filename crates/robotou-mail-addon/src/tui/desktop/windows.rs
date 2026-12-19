//! A temporary tray icon. The hidden window and icon live on the worker
//! thread only for the lifetime of one notification.
use super::Delivery;

fn dispatch(
    allowed: Option<bool>,
    valid: &dyn Fn() -> bool,
    send: impl FnOnce() -> Delivery,
) -> Delivery {
    match allowed {
        None => Delivery::Unavailable,
        Some(true) if valid() => {
            let result = send();
            if valid() {
                result
            } else {
                Delivery::Complete
            }
        }
        _ => Delivery::Complete,
    }
}

#[cfg(all(windows, not(test)))]
pub(super) fn show(notice: &super::Notice, valid: &dyn Fn() -> bool) -> Delivery {
    use windows_sys::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_ACCEPTS_NOTIFICATIONS};
    let mut state = 0;
    // SAFETY: state is writable for the entire synchronous call.
    let ok = unsafe { SHQueryUserNotificationState(&mut state) } >= 0;
    dispatch(
        ok.then_some(state == QUNS_ACCEPTS_NOTIFICATIONS),
        valid,
        || native::balloon(notice, valid),
    )
}

#[cfg(all(windows, not(test)))]
mod native {
    use super::super::{Delivery, Notice};
    use std::{
        cell::Cell,
        ptr::{null, null_mut},
        sync::OnceLock,
        time::{Duration, Instant},
    };
    use windows_sys::{
        core::w,
        Win32::{
            Foundation::*,
            System::LibraryLoader::GetModuleHandleW,
            UI::{Shell::*, WindowsAndMessaging::*},
        },
    };

    const CALLBACK: u32 = WM_APP + 1;
    thread_local! { static EVENT: Cell<Option<Delivery>> = const {Cell::new(None)}; }

    unsafe extern "system" fn on_event(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if msg == CALLBACK && wp == 1 {
            // The default tray icon protocol puts the event in lParam.
            match lp as u32 {
                NIN_BALLOONUSERCLICK | WM_LBUTTONUP => EVENT.set(Some(Delivery::Open)),
                NIN_BALLOONHIDE | NIN_BALLOONTIMEOUT if EVENT.get().is_none() => {
                    EVENT.set(Some(Delivery::Complete))
                }
                _ => (),
            }
            return 0;
        }
        // SAFETY: pass through the original arguments from Windows.
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }

    fn wide<const N: usize>(text: &str) -> [u16; N] {
        let mut buf = [0; N];
        for (dst, ch) in buf.iter_mut().take(N - 1).zip(text.encode_utf16()) {
            *dst = ch;
        }
        buf
    }

    pub(super) fn balloon(notice: &Notice, valid: &dyn Fn() -> bool) -> Delivery {
        static REGISTERED: OnceLock<bool> = OnceLock::new();
        let class = w!("RobotouMailAlert");
        // SAFETY: the module, class name and callback have process lifetime.
        // All window operations and cleanup run on this one worker thread.
        unsafe {
            let instance = GetModuleHandleW(null());
            if instance.is_null()
                || !*REGISTERED.get_or_init(|| {
                    RegisterClassW(&WNDCLASSW {
                        hInstance: instance,
                        lpszClassName: class,
                        lpfnWndProc: Some(on_event),
                        ..Default::default()
                    }) != 0
                })
            {
                return Delivery::Unavailable;
            }
            let hwnd = CreateWindowExW(
                0,
                class,
                class,
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                return Delivery::Unavailable;
            }
            let mut data = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                uCallbackMessage: CALLBACK,
                hIcon: LoadIconW(null_mut(), IDI_INFORMATION),
                szTip: wide(&notice.open),
                ..Default::default()
            };
            let mut result = Delivery::Unavailable;
            if valid() && Shell_NotifyIconW(NIM_ADD, &data) != 0 {
                data.uFlags = NIF_INFO | NIF_REALTIME;
                data.dwInfoFlags = NIIF_INFO | NIIF_RESPECT_QUIET_TIME;
                data.szInfo = wide(&notice.body);
                data.szInfoTitle = wide("robotou");
                if valid() && Shell_NotifyIconW(NIM_MODIFY, &data) != 0 {
                    result = wait(hwnd, valid);
                }
                Shell_NotifyIconW(NIM_DELETE, &data);
            }
            DestroyWindow(hwnd);
            result
        }
    }

    fn wait(hwnd: HWND, valid: &dyn Fn() -> bool) -> Delivery {
        let start = Instant::now();
        let mut msg = MSG::default();
        while valid() && start.elapsed() < Duration::from_secs(8) {
            // SAFETY: hwnd belongs to this thread. Dispatch only retrieved messages.
            unsafe {
                if PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&msg);
                } else {
                    std::thread::sleep(Duration::from_millis(40));
                }
            }
            if let Some(event) = EVENT.take() {
                return event;
            }
        }
        Delivery::Complete
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_adapter_obeys_denial_quiet_state_and_revocation() {
        use std::cell::Cell;
        let live = Cell::new(true);
        let valid = || live.get();
        let never = || panic!("must not submit");
        assert_eq!(dispatch(None, &valid, never), Delivery::Unavailable);
        assert_eq!(dispatch(Some(false), &valid, never), Delivery::Complete);
        assert_eq!(
            dispatch(Some(true), &valid, || Delivery::Unavailable),
            Delivery::Unavailable
        );
        assert_eq!(
            dispatch(Some(true), &valid, || Delivery::Open),
            Delivery::Open
        );
        assert_eq!(
            dispatch(Some(true), &valid, || {
                live.set(false);
                Delivery::Open
            }),
            Delivery::Complete
        );
        assert_eq!(dispatch(Some(true), &valid, never), Delivery::Complete);
    }
}
