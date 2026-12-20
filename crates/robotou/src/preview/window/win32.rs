//! A Win32 window on a private WebView2 controller. Only the STA touches COM.
//! The input worker can wake the UI, but cannot hand it a path or browsing URL.
use std::{cell::RefCell, io, rc::Rc, sync::mpsc};

use anyhow::{ensure, Context, Result};
use robotou_core::i18n::{self, tr};
use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    core::{w, Interface, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Foundation::{E_OUTOFMEMORY, E_POINTER, HWND, LPARAM, LRESULT, RECT, WPARAM},
        System::{Com::*, LibraryLoader::GetModuleHandleW},
        UI::{
            HiDpi::*,
            Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU},
            Shell::SHCreateMemStream,
            WindowsAndMessaging::*,
        },
    },
};

use super::document::Document;

const ARRIVED: u32 = WM_APP + 1;
const FIT: u32 = WM_APP + 2;
const FOCUS: u32 = WM_APP + 3;
const ZOOM: u32 = WM_APP + 4;
type Current = Rc<RefCell<Option<Document>>>;

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, key: WPARAM, data: LPARAM) -> LRESULT {
    // Keep COM calls out of reentrant window callbacks.
    unsafe {
        match msg {
            WM_DESTROY => PostQuitMessage(0),
            WM_SIZE | WM_MOVE => {
                let _ = PostMessageW(Some(hwnd), FIT, WPARAM(0), LPARAM(0));
            }
            WM_SETFOCUS => {
                let _ = PostMessageW(Some(hwnd), FOCUS, WPARAM(0), LPARAM(0));
            }
            WM_KEYDOWN if key.0 == 27 => {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            _ => return DefWindowProcW(hwnd, msg, key, data),
        }
        LRESULT(0)
    }
}

fn create_window() -> Result<HWND> {
    // The class and procedure remain valid for the lifetime of this helper process.
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            hInstance: instance,
            lpfnWndProc: Some(window_proc),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("RobotouPreviewWindow"),
            ..Default::default()
        };
        ensure!(RegisterClassW(&class) != 0, "preview window class");
        let dpi = GetDpiForSystem() as i32;
        Ok(CreateWindowExW(
            WS_EX_APPWINDOW,
            class.lpszClassName,
            w!("Robotou"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            920 * dpi / 96,
            680 * dpi / 96,
            None,
            None,
            Some(instance),
            None,
        )?)
    }
}

fn create_controller(
    hwnd: HWND,
    language: &str,
) -> Result<(ICoreWebView2Environment, ICoreWebView2Controller)> {
    let local = directories::BaseDirs::new().context("no local profile")?;
    let folder = HSTRING::from(local.data_local_dir().join("Robotou/Preview").as_os_str());
    let options = CoreWebView2EnvironmentOptions::default();
    // The options have not yet been shared with WebView2.
    unsafe {
        options.set_language(language.to_owned());
    }
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let (tx, rx) = mpsc::channel();
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &folder, &options, &handler)
                .map_err(Into::into)
        }),
        Box::new(move |result, env| {
            result?;
            let _ = tx.send(env.ok_or_else(|| windows::core::Error::from(E_POINTER))?);
            Ok(())
        }),
    )?;
    let env = rx.recv()?;
    let private = env.cast::<ICoreWebView2Environment10>()?;
    let (tx, rx) = mpsc::channel();
    CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| unsafe {
            let options = private.CreateCoreWebView2ControllerOptions()?;
            options.SetIsInPrivateModeEnabled(true)?;
            private
                .CreateCoreWebView2ControllerWithOptions(hwnd, &options, &handler)
                .map_err(Into::into)
        }),
        Box::new(move |result, controller| {
            result?;
            let _ = tx.send(controller.ok_or_else(|| windows::core::Error::from(E_POINTER))?);
            Ok(())
        }),
    )?;
    Ok((env, rx.recv()?))
}

fn configure(view: &ICoreWebView2, env: ICoreWebView2Environment, current: Current) -> Result<()> {
    // All handlers are installed before the first navigation. WebView2 holds their
    // references until Close. Never retain the controller or the view in a closure.
    unsafe {
        let settings = view.Settings()?.cast::<ICoreWebView2Settings7>()?;
        settings.SetIsScriptEnabled(false)?;
        settings.SetAreHostObjectsAllowed(false)?;
        settings.SetIsWebMessageEnabled(false)?;
        settings.SetAreDefaultScriptDialogsEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;
        settings.SetAreDefaultContextMenusEnabled(false)?;
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetAreBrowserAcceleratorKeysEnabled(false)?;
        settings.SetIsPasswordAutosaveEnabled(false)?;
        settings.SetIsGeneralAutofillEnabled(false)?;
        settings.SetIsSwipeNavigationEnabled(false)?;
        settings.SetHiddenPdfToolbarItems(COREWEBVIEW2_PDF_TOOLBAR_ITEMS(
            COREWEBVIEW2_PDF_TOOLBAR_ITEMS_PRINT.0
                | COREWEBVIEW2_PDF_TOOLBAR_ITEMS_SAVE.0
                | COREWEBVIEW2_PDF_TOOLBAR_ITEMS_SAVE_AS.0
                | COREWEBVIEW2_PDF_TOOLBAR_ITEMS_MORE_SETTINGS.0,
        ))?;

        let mut token = 0;
        let active = current.clone();
        view.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    let mut uri = PWSTR::null();
                    args.Uri(&mut uri)?;
                    let uri = take_pwstr(uri);
                    let allowed = active.borrow().as_ref().is_some_and(|doc| doc.url == uri);
                    args.SetCancel(!allowed)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetHandled(true)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.cast::<ICoreWebView2_4>()?.add_DownloadStarting(
            &DownloadStartingEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetCancel(true)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.cast::<ICoreWebView2_18>()?
            .add_LaunchingExternalUriScheme(
                &LaunchingExternalUriSchemeEventHandler::create(Box::new(|_, args| {
                    if let Some(args) = args {
                        args.SetCancel(true)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        view.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
        view.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut uri = PWSTR::null();
                args.Request()?.Uri(&mut uri)?;
                let uri = take_pwstr(uri);
                let active = current.borrow();
                let response = if let Some(doc) = active.as_ref().filter(|doc| doc.url == uri) {
                    let stream = SHCreateMemStream(Some(&doc.content))
                        .ok_or_else(|| windows::core::Error::from(E_OUTOFMEMORY))?;
                    env.CreateWebResourceResponse(
                        &stream,
                        200,
                        w!("OK"),
                        &HSTRING::from(doc.headers()),
                    )?
                } else {
                    env.CreateWebResourceResponse(
                        None,
                        403,
                        w!("Blocked"),
                        w!("Cache-Control: no-store"),
                    )?
                };
                drop(active);
                args.SetResponse(&response)
            })),
            &mut token,
        )?;
    }
    Ok(())
}

fn controls(hwnd: HWND, controller: &ICoreWebView2Controller) -> Result<()> {
    // Defer changes until the accelerator callback returns to WebView2.
    unsafe {
        controller
            .cast::<ICoreWebView2Controller4>()?
            .SetAllowExternalDrop(false)?;
        let mut token = 0;
        controller.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                args.KeyEventKind(&mut kind)?;
                if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN {
                    return Ok(());
                }
                let mut key = 0;
                args.VirtualKey(&mut key)?;
                let (msg, direction) = if key == 0x1b {
                    (WM_CLOSE, 0)
                } else {
                    let ctrl = GetKeyState(VK_CONTROL.0.into()) < 0;
                    let alt = GetKeyState(VK_MENU.0.into()) < 0;
                    let Some(direction) = super::zoom_shortcut(key, ctrl, alt) else {
                        return Ok(());
                    };
                    (ZOOM, direction)
                };
                args.SetHandled(true)?;
                PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(direction))
            })),
            &mut token,
        )?;
    }
    Ok(())
}

fn valid_content(doc: &Document) -> bool {
    if doc.mime.starts_with("image/") {
        return imagesize::blob_size(&doc.content).is_ok_and(|size| {
            size.width > 0
                && size.height > 0
                && size.width.saturating_mul(size.height) <= 32_000_000
        });
    }
    doc.mime != "application/pdf" || doc.content.starts_with(b"%PDF-")
}

fn input(hwnd: HWND) -> mpsc::Receiver<Document> {
    let (tx, rx) = mpsc::sync_channel(1);
    let handle = hwnd.0 as usize;
    std::thread::spawn(move || {
        let hwnd = HWND(handle as *mut _);
        let mut input = io::stdin().lock();
        for sequence in 1.. {
            let Ok(Some(mut doc)) = Document::read(&mut input, sequence) else {
                break;
            };
            if !valid_content(&doc) {
                doc.content = tr("Cannot display this document.").as_bytes().to_vec();
                doc.mime = "text/plain";
            }
            // Only integer messages cross threads. The message carries no pointers.
            if tx.send(doc).is_err()
                || unsafe { PostMessageW(Some(hwnd), ARRIVED, WPARAM(0), LPARAM(0)) }.is_err()
            {
                return;
            }
        }
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    });
    rx
}

fn pump(
    hwnd: HWND,
    controller: &ICoreWebView2Controller,
    view: &ICoreWebView2,
    current: Current,
) -> Result<()> {
    let rx = input(hwnd);
    let mut msg = MSG::default();
    // The HWND and controller belong to this thread. Close them on the same STA.
    unsafe {
        loop {
            match GetMessageW(&mut msg, None, 0, 0).0 {
                -1 => return Err(windows::core::Error::from_thread().into()),
                0 => break,
                _ => {}
            }
            if msg.hwnd == hwnd {
                match msg.message {
                    ARRIVED => {
                        let Ok(doc) = rx.try_recv() else { continue };
                        let url = HSTRING::from(&doc.url);
                        SetWindowTextW(hwnd, &HSTRING::from(format!("{}  —  Robotou", doc.name)))?;
                        *current.borrow_mut() = Some(doc);
                        controller.SetZoomFactor(1.0)?;
                        view.Navigate(&url)?;
                        continue;
                    }
                    FIT => {
                        let mut rect = RECT::default();
                        GetClientRect(hwnd, &mut rect)?;
                        if rect.right > 0 && rect.bottom > 0 {
                            controller.SetBounds(rect)?;
                        }
                        controller.NotifyParentWindowPositionChanged()?;
                        continue;
                    }
                    FOCUS => {
                        controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)?;
                        continue;
                    }
                    ZOOM => {
                        let mut factor = 1.0;
                        controller.ZoomFactor(&mut factor)?;
                        controller.SetZoomFactor(match msg.lParam.0 {
                            1 => (factor * 1.2).min(5.0),
                            -1 => (factor / 1.2).max(0.25),
                            _ => 1.0,
                        })?;
                        continue;
                    }
                    _ => {}
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

pub(crate) fn run(language: &str) -> Result<()> {
    i18n::set(i18n::Lang::parse(language).context("invalid preview language")?);
    // The helper has its own process, so it cannot change the TUI's DPI or COM mode.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    }
    let hwnd = create_window()?;
    let (env, controller) = create_controller(hwnd, language)?;
    let view = unsafe { controller.CoreWebView2()? };
    let current = Rc::new(RefCell::new(None));
    configure(&view, env, current.clone())?;
    controls(hwnd, &controller)?;
    unsafe {
        let mut rect = RECT::default();
        GetClientRect(hwnd, &mut rect)?;
        controller.SetBounds(rect)?;
        controller.SetIsVisible(true)?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    let result = pump(hwnd, &controller, &view, current);
    unsafe {
        controller.Close()?;
    }
    result
}
