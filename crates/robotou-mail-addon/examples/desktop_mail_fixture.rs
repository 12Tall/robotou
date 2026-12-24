//! Local, short-lived IMAP data for desktop_mail.py. Never opens a user profile.
use robotou_mail::{
    account::{Account, Auth},
    testing::{stateful_imap_server, MockImapState},
    Vault,
};
use robotou_otp::Cost;
use zeroize::Zeroizing;

fn main() {
    let home = tempfile::tempdir().unwrap();
    let remote = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    remote.set_nonblocking(true).unwrap();
    let mut store = MockImapState::default();
    let inbox = store.folder_mut("INBOX").unwrap();
    for (i, (name, subject, text)) in [
        ("Yuki", "交付清单", "请确认本周交付范围。"),
        ("Mina", "设计资料已更新", "图标和排版规范已经更新。"),
        ("Alex", "下周工作安排", "周二下午同步开发进度。"),
        (
            "Nora",
            "桌面端体验反馈",
            "这是一封纯文本邮件。\r\n窗口缩小时，请确认标题、发件人和正文仍然清晰可读。",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        inbox.push(&["\\Seen"], format!("From: {name} <team@example.test>\r\nTo: me@example.test\r\nSubject: {subject}\r\nDate: Tue, 22 Dec 2026 09:0{i}:00 +0900\r\nMessage-ID: <team{i}@example.test>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{text}\r\n"));
    }
    let mail = r##"From: Lin <lin@example.test>
To: me@example.test
Subject: 产品设计评审 · 会议确认
Date: Tue, 22 Dec 2026 09:20:00 +0900
Message-ID: <meeting@example.test>
MIME-Version: 1.0
Content-Type: multipart/related; boundary="bundle"

--bundle
Content-Type: multipart/alternative; boundary="message"

--message
Content-Type: text/plain; charset=utf-8

会议时间已确认，周二 09:30 开始。
主题：桌面端体验评审
地点：北楼 3F · 会议室 B
请提前阅读评审材料，并准备一个实际使用场景。
--message
Content-Type: text/html; charset=utf-8

<html><body style="margin:0;background:#f2f7fa;color:#21374a;font:15px/1.5 sans-serif">
<a href="https://example.test/meeting?day=22&amp;room=B" style="display:block;background:#124859;color:white;padding:12px 16px">
<img alt="确认" width="28" height="28" style="float:right" src="cid:check@example.test">
<b style="letter-spacing:2px">NORTHSTAR</b>　会议已确认</a>
<div style="padding:12px 16px">
<div style="font-weight:bold;font-size:20px">桌面端体验评审</div>
<div style="color:#35657b;margin:4px 0 12px">12 月 22 日　周二　09:30 – 10:30</div>
<table width="100%" style="border-collapse:collapse;background:white;font-size:14px">
<tr><td style="padding:8px;color:#467282">地点</td><td>北楼 3F · 会议室 B</td></tr>
<tr style="background:#e0eef1"><td style="padding:8px;color:#467282">主持</td><td>Lin · 产品设计组</td></tr>
</table>
<h3>会议议程</h3>
<p>09:30　收件箱与阅读区的布局</p>
<p>09:50　日程与待办的协作流程</p>
<p>10:15　讨论下一版的改进建议</p>
<p>请提前阅读评审材料，并准备一个实际使用场景。我们会在会议中一起验证宽窗和窄窗下的交互。</p>
<div style="background:#6d4a88;color:white;padding:12px">Northstar · Design</div>
<img alt="" width="1" height="1" src="http://127.0.0.1:REMOTE_PORT/pixel">
</div></body></html>
--message--
--bundle
Content-Type: image/svg+xml
Content-ID: <check@example.test>
Content-Disposition: inline

<svg xmlns="http://www.w3.org/2000/svg" width="28" height="28"><circle cx="14" cy="14" r="14" fill="#51dfa2"/><path d="M7 14l5 5 9-10" stroke="#124859" stroke-width="3" fill="none"/></svg>
--bundle--
"##;
    let mail = mail.replace(
        "REMOTE_PORT",
        &remote.local_addr().unwrap().port().to_string(),
    );
    inbox.push(&["\\Flagged"], mail.replace('\n', "\r\n"));
    let server = stateful_imap_server(store);
    let path = home.path().join("data/mail/accounts.json");
    let mut vault = Vault::create(&path, "localtest", Cost::MIN).unwrap();
    vault.accounts.push(Account {
        address: "me@example.test".into(),
        display_name: "Demo".into(),
        login: "demo".into(),
        imap: server.server(),
        smtp: server.server(),
        auth: Auth::Password {
            password: Zeroizing::new("fixture".into()),
        },
    });
    vault.save().unwrap();
    println!("{}", home.path().display());
    std::io::stdin().read_line(&mut String::new()).unwrap();
    assert_eq!(
        remote.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "remote image requested"
    );
}
