//! Run with an unlocked Windows desktop, WebView2 and the preview window unobscured.
//! Only the centre pixel of our synthetic test page is checked. No screenshot is saved.
#![cfg(windows)]

use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{ClientToScreen, GetDC, GetPixel, ReleaseDC};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetAncestor, GetClientRect, GetWindowThreadProcessId, WindowFromPoint, GA_ROOT,
};

struct Helper(Child);

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// Use visible content, not just the window title, as evidence of a completed navigation.
fn shows(hwnd: HWND, pid: u32, expected: [u8; 3]) -> bool {
    // All handles are used synchronously. Reject stale windows and occluded samples.
    unsafe {
        let mut owner = 0;
        let mut rect = RECT::default();
        GetWindowThreadProcessId(hwnd, Some(&mut owner));
        if owner != pid
            || GetClientRect(hwnd, &mut rect).is_err()
            || rect.right <= 0
            || rect.bottom <= 0
        {
            return false;
        }
        let mut point = POINT {
            x: rect.right / 2,
            y: rect.bottom / 2,
        };
        if !ClientToScreen(hwnd, &mut point).as_bool()
            || GetAncestor(WindowFromPoint(point), GA_ROOT) != hwnd
        {
            return false;
        }
        let dc = GetDC(None);
        if dc.is_invalid() {
            return false;
        }
        let pixel = GetPixel(dc, point.x, point.y);
        ReleaseDC(None, dc);
        pixel.0.to_le_bytes()[..3]
            .iter()
            .zip(expected)
            .all(|(value, want)| value.abs_diff(want) <= 24)
    }
}

fn display(helper: &mut Helper, name: &str, mime: &str, bytes: &[u8], expected: [u8; 3]) -> HWND {
    let name = format!("{}-{name}", helper.0.id());
    let input = helper.0.stdin.as_mut().unwrap();
    let metadata = serde_json::json!({"name":name,"mime":mime,"size":bytes.len()});
    writeln!(input, "{metadata}").unwrap();
    input.write_all(bytes).unwrap();
    input.flush().unwrap();
    let title = HSTRING::from(format!("{name}  —  Robotou"));
    let start = Instant::now();
    loop {
        assert!(
            helper.0.try_wait().unwrap().is_none(),
            "preview helper exited while opening {name}"
        );
        if let Ok(hwnd) = unsafe { FindWindowW(w!("RobotouPreviewWindow"), &title) } {
            if shows(hwnd, helper.0.id(), expected) {
                return hwnd;
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "no matching preview for {name}, check that its window is visible"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn blue_bitmap() -> Vec<u8> {
    // 24-bit uncompressed BMP. The width makes each scanline a multiple of four bytes.
    let mut bytes = vec![0; 54];
    bytes[..2].copy_from_slice(b"BM");
    for (offset, value) in [
        (2, 54u32 + 512 * 512 * 3),
        (10, 54),
        (14, 40),
        (18, 512),
        (22, 512),
    ] {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes[26] = 1;
    bytes[28] = 24;
    bytes.extend([255, 0, 0].repeat(512 * 512));
    bytes
}

fn two_page_pdf() -> Vec<u8> {
    let green = "0 1 0 rg 0 0 400 560 re f\n";
    let purple = "1 0 1 rg 0 0 400 560 re f\n";
    let page = |id| format!("<< /Type /Page /Parent 2 0 R /Contents {id} 0 R >>");
    let stream = |s: &str| format!("<< /Length {} >>\nstream\n{s}endstream", s.len());
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for object in [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 400 560] /Resources << >> >>",
        &page(5),
        &page(6),
        &stream(green),
        &stream(purple),
    ] {
        offsets.push(pdf.len());
        writeln!(pdf, "{} 0 obj\n{object}\nendobj", offsets.len()).unwrap();
    }
    let xref = pdf.len();
    let size = offsets.len() + 1;
    writeln!(pdf, "xref\n0 {size}\n0000000000 65535 f ").unwrap();
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ").unwrap();
    }
    writeln!(
        pdf,
        "trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
    )
    .unwrap();
    pdf
}

fn start_helper() -> Helper {
    let binary = std::env::var_os("ROBOTOU_TEST_EXE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_robotou").into());
    Helper(
        Command::new(binary)
            .args(["__preview_window_v1", "en"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

fn expect_exit(helper: &mut Helper, reason: &str, seconds: u64) {
    let start = Instant::now();
    loop {
        if let Some(status) = helper.0.try_wait().unwrap() {
            assert!(status.success(), "preview helper exited with {status}");
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(seconds), "{reason}");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "needs an interactive Windows desktop with WebView2"]
fn renders_three_formats_in_one_window_then_closes_on_eof() {
    let mut helper = start_helper();
    let window = display(
        &mut helper,
        "draft.html",
        "text/html",
        b"<style>html{background:red}</style><script>document.documentElement.style.background='black'</script>",
        [255,0,0],
    );
    assert_eq!(
        display(
            &mut helper,
            "picture.bmp",
            "image/bmp",
            &blue_bitmap(),
            [0, 0, 255]
        ),
        window
    );
    assert_eq!(
        display(
            &mut helper,
            "page.pdf",
            "application/pdf",
            &two_page_pdf(),
            [0, 255, 0]
        ),
        window
    );
    drop(helper.0.stdin.take());
    expect_exit(&mut helper, "helper did not exit on EOF", 10);
}

// Keep input with the person running the test. Never inject desktop-wide keystrokes.
fn wait_for_color(helper: &mut Helper, window: HWND, color: [u8; 3], instruction: &str) {
    eprintln!("{instruction}");
    let start = Instant::now();
    while !shows(window, helper.0.id(), color) {
        assert!(
            helper.0.try_wait().unwrap().is_none(),
            "preview closed early"
        );
        assert!(start.elapsed() < Duration::from_secs(60), "{instruction}");
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
#[ignore = "guided check, requires a person to zoom and change PDF pages"]
fn guided_zoom_and_pdf_controls() {
    let mut helper = start_helper();
    // The media query changes the page color when zoom reduces the CSS viewport.
    let html = br#"<style>
        html {background:red; font:18px sans-serif}
        @media(max-width:540px) {html {background:cyan} body {display:none}}
        </style><body>Click here. Press Ctrl + plus until cyan. Then press Ctrl + 0.</body>"#;
    let window = display(&mut helper, "zoom.html", "text/html", html, [255, 0, 0]);
    wait_for_color(
        &mut helper,
        window,
        [0, 255, 255],
        "Click the red page. Press Ctrl + plus until cyan. Do not resize the window.",
    );
    wait_for_color(
        &mut helper,
        window,
        [255, 0, 0],
        "Press Ctrl + 0 to return to red.",
    );
    assert_eq!(
        display(
            &mut helper,
            "pages.pdf",
            "application/pdf",
            &two_page_pdf(),
            [0, 255, 0]
        ),
        window
    );
    wait_for_color(
        &mut helper,
        window,
        [255, 0, 255],
        "Go to PDF page 2 (magenta).",
    );
    wait_for_color(
        &mut helper,
        window,
        [0, 255, 0],
        "Return to PDF page 1 (green).",
    );
    eprintln!("Press Esc to close the preview.");
    expect_exit(&mut helper, "preview did not close", 60);
}
