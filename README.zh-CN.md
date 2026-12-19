<p align="center">
  <img src="assets/icon/robotou.png" width="128" alt="robotou 胡萝卜工程师标志">
</p>

# robotou

[English](README.md) | 简体中文

一个用 Rust 编写的终端工作区（TUI），用于编程、AI 智能体和 SQL。

> 状态：早期。里程碑 1–7、SQLite 和设置编辑器已经实现。剩余工作和验证情况见
> [路线图](docs/roadmap.md)。

## 现有功能

- 工作区标签页、分割窗格、停靠面板、鼠标支持和会话保存。
- 按 **Alt+N** [搜索文件、操作和设置](docs/usage.md#the-palette)，按 **Alt+A** 只搜操作。可以输入「日历同步」「重试失败项」或快捷键 `Alt+S`。
- 右键点击顶部的邮件、日历或待办即可新建。也可以从「文件」菜单或 **Alt+A** 选择「新建邮件」「新建日程」「新建待办」。已有草稿会保留。
- 表单按屏幕顺序移动。用 **Tab / Shift+Tab** 前后切换，**Ctrl+空格** 查看可用候选，**↑↓** 选择，**Tab** 补全，**Esc** 先关闭候选。
- 在待办的「今天」「明天」中按 **n**，输入标题后回车，截止日期会自动填好。待办和新建日程也能点「今天」「明天」「一周后」选日期。
- 在待办或日历中直接粘贴多行清单，每行一条。日程可写成 `09:30 例会`。预览后按 **Ctrl+S** 全部保存，**Esc** 取消。
- 多文件编辑器：语法高亮、查找/替换、系统剪贴板和 LSP 集成。
- Shell 终端标签页，以及 Git 面板：日志、差异、暂存/取消暂存、提交和推送。
- 多提供方 AI 对话、上下文提及，以及需经批准才执行的编辑、命令和网络工具。
- 文本浏览器：页面标签、历史、表单和智能体网页工具（不支持 JavaScript）。
- SQLite 工作区：连接默认只读，支持 SQL 编辑、结构浏览和有上限的结果。
- 两步验证码（TOTP、HOTP、Steam），保存在加密保险库中，该保险库同时也是 Ente Auth 导出文件；可导入 Ente 的明文和加密导出。
- 通过 IMAP 和 SMTP 收发邮件：多个账户保存在加密保险库中，支持密码或 Microsoft/Google 登录；阅读、撰写、回复、转发。
- [本地邮件分类与规则](docs/usage.md#automatic-rules-for-new-inbox-mail)支持批量试跑。每条自动规则都需单独确认，仅在本次解锁期间生效。
- 按 **Alt+S** [同步所选的邮件、日历和待办](docs/usage.md#automatic-sync-experimental)。点击状态栏的“重试失败项”可仅重试失败的模块。
- 带校验的配置编辑器：保存/放弃提示，检测外部修改；重启后生效。

参见[用法与配置](docs/usage.md)和
[下一阶段规格](docs/milestones/m6-sql-settings.md)（文档为英文）。

## 构建与运行

```sh
cargo run            # 调试构建
cargo run --release  # 优化构建
cargo run -- --fresh # 忽略已保存的会话（保存时仍使用同一会话名）
cargo run -- --session work
cargo run -- ~/src/app  # 打开一个文件夹，使用它自己的会话
```

直接运行会打开上一次的工作区；Alt+O（或 `≡` 菜单）可选择运行中的会话、已保存的会话、文件夹和主机。
用 Alt+Shift+PageUp/PageDown 或点击标签切换会话，Alt+Q 只关闭当前会话。Linux 和 Windows 均可设置
`ROBOTOU_SINGLE_INSTANCE=1`，让后续启动请求转给同一用户、同一配置目录下正在运行的 TUI。
Linux 和 Windows 均可用 `robotou --resident --session work` 启动常驻工作区，Ctrl+Alt+D 断开界面，
`robotou --resume` 重新接入，`robotou --resident-status` 查看状态。断开后所有会话和草稿留在后台进程的内存中，
不能替代磁盘备份。

在本地编辑器按 Alt+T 新建未命名页，首次按 Ctrl+S 输入文件名并确认，在工作区根目录创建文件。
可设置 `ROBOTOU_DRAFT_KEY_FILE` 加密备份本地编辑器草稿（含未命名页）。Linux 使用私有的 32 字节密钥文件，
Windows 使用当前用户的 DPAPI 加密密钥文件。异常退出后用
`session recover` 检查并打开副本。会话改名保留 ID 和草稿关联，另存为或删除后同名新建会获得新 ID。
额外设置 `ROBOTOU_REMOTE_DRAFTS=1` 可备份远程文件的未保存编辑，恢复副本只保存到本地，不会上传。
用 `robotou session list --json` 查看已分配的 `session_id`。详见[工作区说明](docs/usage.md#workspaces)。

Git 功能需要 PATH 中有 `git`；语言服务器需另行安装。智能体的网络提供方需要配置相应凭据。
SQLite 已内置；从源码构建除 Rust 外还需要 C 工具链。

## 本地检查

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

CI 同样把编译器警告视为错误，并在 Linux 和 Windows 上运行测试套件。

验收测试默认被忽略。CI 在 Linux 和 Windows 上运行它们；在本地运行需要 PATH 中有
`rust-analyzer`（`rustup component add rust-analyzer`）和 `pyright-langserver`
（`npm install --global pyright`）：

```sh
cargo test -p robotou-lsp --test real_servers -- --ignored
cargo test -p robotou --test pty_smoke -- --ignored
```

在真实终端中手动检查应用，以及用真实提供方检查智能体（一个需要你自己密钥的被忽略测试），见
[docs/acceptance.md](docs/acceptance.md)。

针对真实 SSH 服务器的远程测试需要 Docker。`ci/sshd/start.sh` 会在 `127.0.0.1:2201` 和 `:2202`
上启动两个临时服务器，使用它自己生成的密钥，并为它们写好 SSH 配置；CI 在 Linux 上运行这些测试：

```sh
mkdir -p /tmp/robotou-sshd && ci/sshd/start.sh /tmp/robotou-sshd
ROBOTOU_TEST_SSHD_CONFIG=/tmp/robotou-sshd/ssh_config \
  cargo test -p robotou-remote --test sshd -- --ignored
ci/sshd/stop.sh
```

SFTP 客户端和远程后端的测试直接运行 OpenSSH 的 `sftp-server`，不经过网络：

```sh
ROBOTOU_TEST_SFTP_SERVER=/usr/lib/openssh/sftp-server \
  cargo test -p robotou-remote --test sftp -- --ignored
ROBOTOU_TEST_SFTP_SERVER=/usr/lib/openssh/sftp-server \
  cargo test -p robotou-remote --test remote_backend -- --ignored
```

## 安装与更新

Linux（x86_64、arm64），安装到 `~/.local/bin`，并在你的 shell 启动文件（`~/.zshrc`、
`~/.bashrc`、fish 的 `conf.d`，否则 `~/.profile`）中加一行把它加入 PATH：

```sh
curl -fsSL https://raw.githubusercontent.com/12Tall/robotou/main/install.sh | sh
```

Windows（x86_64，PowerShell），安装到 `%LOCALAPPDATA%\Programs\robotou`，并加入你的 PATH：

```powershell
irm https://raw.githubusercontent.com/12Tall/robotou/main/install.ps1 | iex
```

两者都会先校验 SHA-256，再安装最新正式版和 shell 补全。
如果此前使用的是 nightly，请重新运行一次安装脚本，以后即可通过 `robotou update` 更新正式版。
`ROBOTOU_INSTALL_DIR` 可安装到别处；`ROBOTOU_NO_MODIFY_PATH=1` 则不改动 PATH、补全和启动文件。
`robotou update` 在其所在文件夹不在 PATH 中时，也会用同样的方式把它加入。之后：

```sh
robotou update           # 用最新构建覆盖当前版本（下次启动时生效）
robotou update --check   # 只告知是否有更新的版本
robotou completions install bash  # 为指定 shell 安装补全
robotou --version        # robotou 0.1.0 (7248187)：构建所用的提交
```

已安装的 robotou 每天启动时也会检查一次是否有更新的构建，并在状态栏提示；在 `config.toml` 中设置
`[update] auto = true` 会同时安装它，`check = false` 则不再检查。自己构建的版本（`cargo build`）
从不检查，`robotou update` 只有加上 `--force` 才会替换它。

## 发布

[最新正式版](https://github.com/12Tall/robotou/releases/latest) 提供 Linux（x86_64）、Windows（x86_64）
和不依赖系统 libc 的 Linux 静态构建（x86_64、aarch64）。例如：

```sh
curl -L https://github.com/12Tall/robotou/releases/latest/download/robotou-x86_64-unknown-linux-gnu.tar.gz | tar xz
./robotou-x86_64-unknown-linux-gnu/robotou
```

仅推送与工作区版本一致的版本标签（如 `v0.1.0`）才会发布。推送到 `main` 只运行 CI，不自动发布。
