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
- 通过「文件 → 夸克网盘」[浏览网盘、复制文件，或在本机和 SSH 主机上读写挂载目录](#夸克网盘)。
- Shell 终端标签页，以及 Git 面板：日志、差异、暂存/取消暂存、提交和推送。
- 多提供方 AI 对话、上下文提及，以及需经批准才执行的编辑、命令和网络工具。
- 文本浏览器：页面标签、历史、表单和智能体网页工具（不支持 JavaScript）。
- SQLite 工作区：连接默认只读，支持 SQL 编辑、结构浏览和有上限的结果。
- 两步验证码（TOTP、HOTP、Steam），保存在加密保险库中，该保险库同时也是 Ente Auth 导出文件；可导入 Ente 的明文和加密导出。
- 在 OTP 列表中单击选择，双击条目或按 **Ctrl+C** 复制当前验证码。复制不会推进 HOTP 计数器。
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
按 **Alt+I** 打开「会话」，用 Alt+Shift+PageUp/PageDown 或点击项目标签切换。邮件、OTP 等仍在顶栏。
Linux 和 Windows 默认将同用户、同配置目录的启动请求交给主窗口。设置 `ROBOTOU_SINGLE_INSTANCE=0` 可独立启动。
选「会话 → 在独立窗口中显示项目」弹出当前项目。Linux 需要图形桌面和终端模拟器，Windows 使用新控制台。
关闭独立窗口后保留项目。选「收回到主窗口」或按 Alt+Q 主动收回。主窗口的 Alt+Q 仍关闭当前项目。
Linux 和 Windows 均可用 `robotou --resident --session work` 启动常驻工作区，Ctrl+Alt+D 断开界面，
`robotou --resume` 重新接入，`robotou --resident-status` 查看状态。断开后所有会话和草稿留在后台进程的内存中，
不能替代磁盘备份。

在本地编辑器按 Alt+T 新建未命名页，首次按 Ctrl+S 输入文件名并确认，在工作区根目录创建文件。
可设置 `ROBOTOU_DRAFT_KEY_FILE` 加密备份本地编辑器草稿（含未命名页）。Linux 使用私有的 32 字节密钥文件，
Windows 使用当前用户的 DPAPI 加密密钥文件。异常退出后用
`session recover` 检查并打开副本。会话改名保留 ID 和草稿关联，另存为或删除后同名新建会获得新 ID。
额外设置 `ROBOTOU_REMOTE_DRAFTS=1` 可备份远程文件的未保存编辑，恢复副本只保存到本地，不会上传。
用 `robotou session list --json` 查看已分配的 `session_id`。详见[工作区说明](docs/usage.md#workspaces)。

Git 功能需要 PATH 中有 `git`。智能体的网络提供方需要配置相应凭据。
SQLite 已内置；从源码构建除 Rust 外还需要 C 工具链。

## 语言服务器

- 打开项目时自动扫描文件名，打开文件时还会检查脚本首行和编辑器模式声明。无需逐项添加语言。
- 优先使用项目所在主机 PATH 中的服务器。默认按项目询问是否安装缺少的可下载组件。运行 `lsp scan` 可再次检查。
- PowerShell 支持 `.ps1`、`.psm1` 和 `.psd1`。自动安装只包含 PowerShell Editor Services，项目主机需已有 PowerShell 7（`pwsh`）。
- 「设置 → 语言服务器」默认只显示安装策略、安装目录和「单独设置语言」。选择语言后可调整命令或禁用它，按 **Ctrl+F** 也能搜索未展开的配置。

## Telnet 和串口会话

按 **Alt+2** 进入会话页，再按 **n**，或从「会话 → Telnet / 串口」新建连接。连接由客户端发起，使用当前电脑的网络和串口。

- Telnet 默认端口为 23，可用 `telnet router.local 23` 预填表单。Telnet 明文传输，请仅在可信网络内使用。
- 串口可输入 `COM3` 或 `/dev/ttyUSB0`，也可按 **Ctrl+Space** 选择设备。默认 115200、8N1、无流控。
- **Ctrl+S** 只保存配置，选择「保存并连接」会打开终端。配置不包含登录密码，重启后不会自动连接。
- 在会话页选中设备终端，**Enter** 切换到终端，**R** 重连，**x** 确认后关闭。配置列表支持 **F2** 编辑和 **Delete** 删除。

## 夸克网盘

「设置 → 附加组件」中的夸克网盘默认启用。也可用 `[addons.quark]` 下的 `enabled = false` 关闭。先卸载挂载再停用。

**原生 Rust 连接（实验性）** 无需 Node.js 或 Skill，需要已获夸克开放平台授权的应用。尚未完成真实账户联调。

1. 将应用回调地址设为 `http://127.0.0.1:43867/quark/callback`，在客户端设置环境变量 `ROBOTOU_QUARK_CLIENT_ID` 为应用 ID。
2. 在系统密钥环中，使用服务名 `robotou-quark`，分别给账户 `<应用ID>:sign` 和 `<应用ID>:secret` 保存自己的签名密钥和 OAuth 应用密钥。
3. 按 **Ctrl+L** 登录。访问令牌保存在同一服务的 `<应用ID>:access` 中，过期后重新登录。不要把密钥写进项目配置。

**兼容模式** 仅在未设置应用 ID 时查找已安装的 [官方 Skill](https://www.quark.cn/documents/help/quark-drive-skill) 1.0.20 和 Node.js。

robotou 会在用户主目录下的 `.codex/skills`、`.agents/skills`、`.openclaw/skills`、`.claude/skills` 查找
`quarkclouddrive/scripts/quark-drive.cjs`。安装在其他位置时，在启动前指定可信脚本的绝对路径。

```sh
export ROBOTOU_QUARK_CLI="$HOME/.codex/skills/quarkclouddrive/scripts/quark-drive.cjs"
```

```powershell
$env:ROBOTOU_QUARK_CLI = "$HOME\.codex\skills\quarkclouddrive\scripts\quark-drive.cjs"
```

1. 在本地或 SSH 工作区的文件面板选中目标文件夹。选中文件时会使用它所在的目录。
2. 打开「文件 → 夸克网盘」，也可按 **Alt+A** 搜索「夸克网盘」。需要登录时，按 **Ctrl+L** 在浏览器核对权限并授权。
3. 输入名称筛选，按 **Enter** 打开目录，按 **Backspace** 删除筛选字符或返回上层。按 **F5** 刷新。
4. 选中文件或整个文件夹后按 **Ctrl+S**，核对主机和目录，按 **Enter** 复制。遇到同名文件会询问，按 **Esc** 可取消。

复制操作会在客户端暂存文件，传输结束后清理临时副本。网盘授权仅保留在客户端。

### 在网盘中删除

卸载挂载后，选中一项按 **Delete**，或右击该行。核对名称，默认选中「取消」。按 **↓** 再按 **Enter** 确认，或按 **Esc** 返回。
文件夹及其全部内容会一起移入 `Robotou-Recovery`，仍占用网盘空间。回到删除时所在目录（包括根目录），按 **Ctrl+R** 恢复。

### 在 Linux 上挂载

1. 在本机或 SSH 工作区打开「夸克网盘」。选中想共享的文件夹，按 **F6**。
2. 默认选中「只读挂载」。要修改网盘，请按 **↓** 选择「读写挂载」。核对主机和路径后按 **Enter**。
3. 按 **Esc** 关闭窗口，挂载继续生效。重新打开「夸克网盘」，按 **F6** 卸载，或按 **Enter** 继续浏览。

挂载目标需为 Linux，当前用户需能使用 `/dev/fuse` 和 `fusermount3`。挂载点固定为 `~/Robotou-Quark`，不存在时自动创建。
已有目录必须属于当前用户、为空且其他用户不可写。每个目标用户同时只能在该路径挂载一个文件夹。

远端挂载要求 SSH 主机已安装配套的 `~/.robotou/bin/robotou`，且可通过 SSH 密钥或代理免交互连接。服务端无需安装 Skill 或登录夸克。
客户端会单独建立 SSH 通道。读写模式下，该主机上以你的用户身份运行的程序可以更改或删除选中目录里的内容。请只向可信主机开放。

首次读取文件时，客户端会下载整个文件并暂存，后续按需传送字节。若其他设备更改了目录，请卸载再挂载以刷新清单。
工作区切换、通道断开或客户端退出时，挂载会结束。复制和挂载每次最多 256 MiB、512 个条目（含所选目录），最多向下 32 层。

### 写入与恢复

- 在 `~/Robotou-Quark` 内可以新建、修改、截断和删除文件，也能新建或移除空目录。保存并关闭文件后再卸载。
- 文件在客户端暂存，执行 `fsync`、关闭写入句柄或重命名未保存文件时上传。
- 可以在同一挂载内跨目录移动文件或整个文件夹，同时改名。也支持编辑器用临时文件替换原文件。
- 用文件管理器拖动或执行 `mv` 即可。移动已保存的文件时，客户端调用网盘移动命令，无需重新下载。支持仅改变文件名或文件夹名的大小写，例如将 `notes.md` 改为 `Notes.md`。
- 文件夹可以替换空文件夹，原空文件夹会移到恢复目录。禁止替换非空文件夹、在文件和文件夹之间相互覆盖，或把文件夹移入自身的子目录。
- 仅改变大小写或移动并改名可能分多步完成。如果连接中断，请核对源目录、目标目录和恢复目录，留意 `robotou-move-` 开头的临时文件或文件夹。
- 替换时会检查源文件和目标文件的云端版本。云端操作分多步完成，其他设备可能短暂看不到目标文件。请避免多端同时编辑。
- 删除或覆盖会把旧内容移到所选网盘文件夹下的 `Robotou-Recovery`。新备份目录名包含时间戳和用于识别原目录的摘要。
- 恢复目录在挂载中隐藏，仍占用网盘空间。覆盖中断时也请检查原目录的临时文件和恢复目录下的 `pending-时间戳`，里面可能保留了新版。
- 检测到版本冲突或发布失败时，客户端不会重复覆盖。请从通知中的本地草稿路径另存文件，核对云端内容后再挂载。系统可能定期清理临时目录。

### 恢复误删或覆盖的内容

1. 如仍在挂载，先在「夸克网盘」按 **F6** 卸载。重新打开「文件 → 夸克网盘」，进入之前挂载的网盘文件夹，按 **Ctrl+R**。
2. 输入或粘贴文件名、日期（如 `2026-12-19`）筛选备份。按 **PgUp / PgDn** 翻页，用方向键选择备份，按 **Enter** 预览目标路径和文件名。
3. 找到原目录时默认恢复到那里，也可按 **↓** 选择当前目录。核对路径后按 **Enter** 确认移动，或按 **Esc** 返回。

目录改名后仍可识别。旧备份、原目录被删除或移到其他父目录时，可先进入想要存放文件的文件夹，再按 **Ctrl+R** 恢复到当前目录。
同名时会保留现有文件，例如把备份恢复成 `报告 (restored).md`。确认前若目标名被占用，请刷新后重试。

恢复列表从当前目录逐级向上查找最近的 `Robotou-Recovery`，按本地时间从新到旧显示文件及文件夹。
列表会跳过空记录。页数旁的 `+` 表示还有更早的记录。筛选先查已加载的备份，选「搜索更早的备份」按 **Enter** 可继续查找。
按 **Esc** 取消加载或清空筛选，按 **F5** 保留筛选并重新查找最新记录。恢复会把文件从备份目录移到你选的目录。

#### 一次恢复多份备份

1. 在要存放文件的网盘目录按 **Ctrl+R**。用 **空格** 标记或取消标记，也可按 **Ctrl+A** 全选当前页，最多 8 项。
2. 标记多项后按 **Enter**，核对当前目录和每个目标文件名。用方向键选中明细可查看完整路径，再回到第一行按 **Enter** 确认。
3. 多项会按列表顺序恢复到当前目录。同名版本分别保存。若想恢复到不同的原目录，请逐项恢复。

翻页或更改筛选会清除标记。输入含空格的文件名可用 **Shift+空格** 或粘贴。按 **Esc** 可退出预览，再按一次清除标记。
执行时按 **Esc** 会在当前项完成后停止，遇到失败也会停止。已完成的项目保留，列表保留筛选条件，方便继续处理剩余备份。

## 同步与断线恢复

- 在日历或待办按 **F5**，查看本次云端写入成功次数。一次任务及其清单可能对应多次写入。显示 0 表示本次没有收到成功的写入确认。
- 「仅下载」可按 **Shift+S** 再按 **A** 检查上传授权。「仅本地」可按 **Shift+S** 再按 **Y** 逐条核对，先检查云端是否已有副本。
- 网页邮件断线后只重试读取会话状态和邮件列表。若发信结果未知，请先检查已发送文件夹，避免重复发送。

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
