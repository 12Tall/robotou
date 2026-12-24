# Browser preview regression checks

The opt-in FileWeb fixture exercises the actual loopback listeners and Chromium's
native PDF viewer. It uses temporary documents, an in-memory editor and simulated
host acknowledgements. It never opens a real workspace or contacts an SSH host.

Use Node.js 22 or newer, Playwright Core and its matching full Chromium browser.
The test uses an ephemeral browser profile and a private debugging pipe. It never
installs a browser. Set `NODE_PATH` to the directory containing `playwright-core`
if it is outside the normal module search path.

```sh
export ROBOTOU_BROWSER_EVIDENCE="$(mktemp -d)"
cargo test --locked -p robotou --bin robotou -- --ignored --exact \
    file_web::wiring_tests::browser_fixture::isolated_browser
```

To focus on a single case set `ROBOTOU_BROWSER_CASES` to `local`, `remote`, `html`
or `pdf`. A comma-separated list runs several cases. Each case runs in English
and Simplified Chinese. Ordinary test runs do not launch Chromium.

| Case | Evidence |
| --- | --- |
| Local and simulated remote | Keyboard and mouse editing, narrow and short windows, page zoom, conflict recovery, focus and save acknowledgement |
| HTML | Separate loopback resource origin, executed script, blocked controller access, no credentials or referrer and revoked grants |
| PDF | Native red and blue pages before and after scrolling, byte-range reads and a separate PDF-only content origin |

Screenshots and JSON summaries contain synthetic data. The driver sends the
bootstrap fragment over a pipe and records only console error categories. A
blocked cross-origin request is expected in the HTML case. Chromium may also
report the unsupported CSP directive `navigate-to`. The isolation checks rely
on the iframe sandbox, origin checks and authorization at the control listener.

The PDF case uses Chromium's normal network stack. Intercepting its requests
through the debugging protocol can suppress the built-in viewer. A missing
browser or viewer fails the test. This suite does not certify Edge, Windows,
macOS, LibreOffice or actual remote writes.

## Installed office tools

On Linux with Writer, Python UNO and `pdftotext` already installed, run
`timeout 45s /usr/bin/python3 crates/robotou/tests/file_web_office.py`.
The probe creates a disposable profile and a temporary ODT. It checks that
editing leaves the original bytes unchanged until Save, reopens the saved
document, exports it to PDF and checks the exported text. This exercises
the installed tools only. Robotou does not invoke Writer in this test.

## Platform evidence from 2026-12-24

| Environment | Observed locally |
| --- | --- |
| Linux x86_64, Chromium 159.0.8154.6 | Native PDF displayed both pages in English and Simplified Chinese. Scrolling and HTTP 206 range reads passed. |
| Linux x86_64, LibreOffice 26.8.3.1 | Save detection, reopening and PDF text verification passed. |
| Google Chrome and Microsoft Edge | Unverified. Neither branded browser was available. |
| Windows | Unverified. Drive roots, case folding, alternate data streams, junctions, file sharing and WebView2 need a Windows host. |
| macOS | Unverified. No macOS desktop was available. |
