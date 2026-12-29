<p align="center">
  <img src="assets/icon/robotou.png" width="128" alt="robotou 胡萝卜工程师标志">
</p>

# robotou

> **正式版** · [下载 v0.10.4 和查看升级说明](https://github.com/12Tall/robotou/releases/tag/v0.10.4)

[English](README.md) | 简体中文

一个用 Rust 编写的桌面与终端工作区，用于编程、AI 智能体和 SQL。

> 状态：早期。里程碑 1–7、SQLite 和设置编辑器已经实现。剩余工作和验证情况见
> [路线图](docs/roadmap.md)。

## Linux 桌面效果

从 **视图 → 工作区背景** 启用半透明背景，宽窗口也可点顶部的 **背景**。
默认关闭。Claude 内置 4 张横图，蓝色大肥鱼内置 2 张。默认每 30 秒换图，可暂停、翻图，调节不透明度与模糊。
点「上传」（u），用 Ctrl 或 Shift 多选本机图片，也可在面板打开时拖入多张图片。Esc 可停止导入剩余文件。
启用背景后，文件预览和智能体输入框默认半透明。批量导入后显示最后一张成功导入的图片。
点「添加 URL」（n）粘贴公网 HTTPS 图片直链，不支持跳转。
按 Enter 或 Ctrl+S 确认链接，Esc 取消。导入后立即显示并暂停轮播，点「轮播」可恢复。
自选图片支持横图和竖图，限 PNG、JPEG 或 WebP，单张不超过 16 MiB、单边不超过 8192 像素，总像素不超过 16,777,216。
最多保留 48 张，存于本机 `data/workspace-background/`，不保存源路径或链接。清缓存会保留自选图。
启用并登录夸克网盘后，新上传的本机原图会自动同步到 `/Robotou/喜欢的背景`，相同内容只存一份。重启后保留队列，按 F5 重试。
仅通过 URL 添加的图片和以前导入的自选图仍留在本机。要同步这些图片，请重新选择对应文件上传。

内置图、在线图库和对应的离线预览均只显示宽高比至少为 1.2 的横图。
启用蓝色大肥鱼后，每 2～3 天自动筛选符合条件的 CC0 插画，每次最多新增 5 张，最多保留 20 张扩展预览。
联网时按需下载当前原图，离线时优先使用本机缓存，没有缓存时显示预览。面板中按 F5 重试原图并刷新当前在线图库。

点击标题栏右侧的心形即可喜欢当前背景。每点一次累计一次，支持连点。悬停可查看次数，实心表示已经喜欢过。
图集有两张时交替播放。三张起，喜欢越多越常出现，普通图也会轮到。使用时标题栏的心形偶尔会亮起提醒。
点击爱心左侧的 ⊘「不喜欢」立即隐藏当前图，轮播、手动切图和图库刷新都会跳过它。
误点可在背景面板点「恢复上一张」，按隐藏的逆序逐张恢复。全部隐藏时可切换来源或恢复图片。
使用系统标题栏时，可在背景面板点「喜欢」和「不喜欢」。两项记录都保存在本机的 `config/workspace-hearts.toml`，清缓存时保留。
[素材署名与许可](assets/workspace/NOTICE.md) · Claude 图集限非商业用途，蓝色大肥鱼入选作品标注为 CC0。

在编辑器里对照智能体建议的修改，逐个勾选要写入 SSH 主机的文件。

[![左侧是文件树，中间展示 Rust 代码差异，右侧已勾选三个文件中的两个](docs/architecture/desktop-agent-ssh-review.png)](docs/architecture/desktop-agent-ssh-review.png)

| HTML 邮件正文 | 月历与待办 |
|:---:|:---:|
| [![在收件箱右侧直接阅读带排版的会议邀请](docs/architecture/desktop-mail-body.png)](docs/architecture/desktop-mail-body.png) | [![按月查看农历和节气，右侧列出选中日期的待办和日程](docs/architecture/desktop-planner-month.png)](docs/architecture/desktop-planner-month.png) |
| **SQL 控制台** | **Markdown 备忘与 LaTeX 公式** |
| [![上方编写 SQLite 查询，下方查看结果表格](docs/architecture/desktop-sql.png)](docs/architecture/desktop-sql.png) | [![带有行间公式和任务清单的实验笔记](docs/architecture/desktop-memo.png)](docs/architecture/desktop-memo.png) |
| **SSH 连接中心** | **HTML 与 Canvas 预览** |
| [![SSH 连接中心](docs/architecture/desktop-connections.png)](docs/architecture/desktop-connections.png) | [![HTML 与 Canvas 预览](docs/architecture/desktop-workspace-ux-preview.png)](docs/architecture/desktop-workspace-ux-preview.png) |

## 现有功能

- 右击编辑器文件标签可关闭它、其他文件、左侧、右侧或全部文件。按 **Shift+F10** 再按 **t** 操作当前标签。批量关闭前请核对带 * 的未保存文件，按 **Esc** 取消。
- 工作区标签页、分割窗格、停靠面板、鼠标支持和会话保存。
- Mac 桌面窗口中，左 Option 用作 Alt，右 Option 输入特殊字符。Fn+↑/↓ 翻页，⌘+Shift+[ 或 ] 切换标签页。
- Mac 键盘可在「设置 → 按键」选择 `mac` 并重启。先按 **F12**，再按字母代替 Alt 组合键，或按 ↑/↓ 翻页、按 `[` 或 `]` 切换标签页。**Esc** 取消。
- 按 **Alt+N** [搜索文件、操作和设置](docs/usage.md#the-palette)，按 **Alt+A** 只搜操作。可以输入「日历同步」「重试失败项」或快捷键 `Alt+S`。
- 同时启用日历和待办后，从工具栏「日历」切换到「待办」。点击方框即可完成任务，在「已完成」里再点可恢复。
- **Alt+M** 打开消息中心，按 **Enter** 跳到来源，**Ctrl+C** 复制选中消息的详情。分享前请检查隐私信息。
- 打开邮件、日历或待办，在窗口右上角点「操作」新建或管理当前插件的内容。也可在插件窗口按 **Alt+A** 查找操作。
- 表单按屏幕顺序移动。用 **Tab / Shift+Tab** 前后切换，**Ctrl+空格** 查看可用候选，**↑↓** 选择，**Tab** 补全，**Esc** 先关闭候选。
- 在待办的「今天」「明天」中按 **n**，输入标题后回车，截止日期会自动填好。待办和新建日程也能点「今天」「明天」「一周后」选日期。
- 在待办或日历中直接粘贴多行清单，每行一条。日程可写成 `09:30 例会`。预览后按 **Ctrl+S** 全部保存，**Esc** 取消。
- 多文件编辑器：语法高亮、查找/替换、系统剪贴板和 LSP 集成。
- 通过「文件 → 夸克网盘」[浏览网盘、复制文件，或在本机和 SSH 主机上读写挂载目录](#夸克网盘)。
- Shell 终端标签页，以及 Git 面板：日志、差异、暂存/取消暂存、提交和推送。
- 已打开的会话与插件入口共用第二行。点击会话标签直接切换，点击 **+N** 查看全部。弹窗中按左右键预览其他工作区，按 **Enter** 切换。
- 打开 SSH 工作区，选择「会话 → 在主机新建会话…」，或运行 `sessions new-host`。在「从主机添加」中也能新建，默认快捷键为 **Alt+Shift+T**。
- 显示名选填，**Enter** 或 **Ctrl+S** 在当前主机项目目录启动终端，**Esc** 取消。关闭标签后终端留在主机上，其他客户端可以接回。创建时若断线，先刷新主机列表。
- **Alt+2** 查看服务端运行版本和连接数。SSH 主机同时显示登录时的安装版本，旧服务端仅显示终端连接数。多个 `server stdio` 可以共用一个 `server run`。
- 按 **u** 或点击「安全重启」查看影响范围，**Esc** 取消。命令行运行 `robotou server restart` 也能安排重启。
- Linux、macOS 和 Windows 使用共享的 `server terminal-keeper` 托管终端。本地终端直连它，管理服务退出后仍可操作。
- 管理服务等待共享草稿保存、托管进程结束、管理连接和 SSH 转发断开后退出。下次连接启动已安装版本，已分离终端继续运行。
- 管理服务意外退出时，SSH 需重新连接并按原实例接回，断开期间的历史有容量限制。旧版 0.10.4 的终端仍由原进程持有，只能按名称接回。
- `server stop` 和 `server uninstall` 会结束终端。共享托管进程崩溃或主机重启也会丢失整组会话。更新托管进程本身请等最后一个终端退出。
- 旧服务端不支持安排重启，完全空闲 60 秒后再连接。更新到磁盘不会中断会话，重新连接后可查看新版本号。
- 点击第二行「会话管理」或按 **Alt+2** 打开弹窗，选中本机或远程终端后按 **F2**，也可右键修改共享显示名。**Ctrl+S** 保存，**Esc** 取消。接回终端仍用原名。
- 服务端按启动目录和终端原名保存显示名，正常退出或重启后可恢复。清空后保存或执行 `server kill` 会删除记录。
- 多提供方 AI 对话、上下文提及，以及需经批准才执行的编辑、命令和网络工具。
- 文本浏览器：页面标签、历史、表单和智能体网页工具（不支持 JavaScript）。
- SQLite 工作区：连接默认只读，支持 SQL 编辑、结构浏览和有上限的结果。
- 两步验证码（TOTP、HOTP、Steam），保存在加密保险库中，该保险库同时也是 Ente Auth 导出文件；可导入 Ente 的明文和加密导出。
- OTP 和邮件不再因闲置锁定。OTP 按 **L** 只锁验证码，邮件照常工作。首次使用或系统凭据库不可用时仍需输入口令。
- 桌面 OTP 首次使用时分两步设置口令。空库可用方向键或 Tab 选中添加、扫码、导入或锁定，按 Enter 执行，也可单击。[窗口预览](docs/architecture/desktop-otp.png)
- OTP 勾选多项或按住 Ctrl、Shift 点击，右击选「导出所选验证码」。确认后在数据目录的 `otp/exports/` 生成加密 JSON，含所选密钥和备注，用原口令导入。
- 在 OTP 列表中单击选择，双击条目或按 **Ctrl+C** 复制当前验证码。复制不会推进 HOTP 计数器。
- 通过 IMAP 和 SMTP 收发邮件：多个账户保存在加密保险库中，支持密码或 Microsoft/Google 登录；阅读、撰写、回复、转发。
- 邮件列表可直接勾选，按住 **Ctrl** 点击可多选，按住 **Shift** 点击可连选。右击或按 **Shift+F10** 打开常用操作，**→** 展开更多，**←** 或 **Esc** 返回。按两次 **Delete** 确认删除，**Esc** 取消。
- 单封邮件可从列表的「更多操作」或正文右键菜单导出 EML。多选后右击可直接导出 MBOX。统一保存在数据目录的 `mail/exports/`。文件未加密。
- 阅读邮件时点「▾ 贝叶斯分类」，直接改选、新增或撤销本封标注。删除分类会先确认样本数，保留邮件和规则。至少标注两类后才会出现建议。
- 在「设置 → 附加组件 → 插件入口顺序」按空格输入标识，如 `mail calendar todo otp db`。保存立即生效，设置固定在最右侧。
- 终端标签可单击 ×，也可右击选择「关闭终端会话」。关闭会结束该终端的命令。关闭后台标签不会切走当前会话。
- 日历、待办、邮件和 OTP 在支持 Kitty 图形协议的终端显示彩色窗口图标。邮件有未读圆点，OTP 显示当前动态码的倒计时条。设置 `ROBOTOU_IMAGE_PROTOCOL=text` 可使用纯文字界面。
- 邮件和 Outlook 日历默认共用 Thunderbird 的公开应用 ID。微软授权页可能显示 Mozilla Thunderbird，请核对账号和日历权限。已有自定义日历 ID 优先，可用 `robotou --outlook-client` 修改。
- 用 Microsoft 登录邮箱后，可直接进入日历授权。已有账户从邮件或日历的「操作 → 设置 Outlook 日历同步」进入。定时同步需勾选日历并打开自动同步。
- 月视图点选日期，下方或右侧显示当天日程。绑定后新事件默认选 Outlook。点击「日历」或从标题按 **Shift+Tab** 再按空格，可切换到「仅本地」。旧本地事件保留原设置。
- 「待上传」表示尚未得到 Outlook 确认。若顶部显示「仅下载」，按 **Shift+S** 再按 **A** 重新授权上传，或按 **Shift+S** 再按 **Y** 逐条审核。**F5** 使用已保存的授权同步。
- [本地邮件分类与规则](docs/usage.md#automatic-rules-for-new-inbox-mail)支持批量试跑。每条自动规则都需单独确认，仅在本次解锁期间生效。
- 在 **文件** 菜单选[打开文件](docs/architecture/desktop-picker-files.png)或[打开文件夹](docs/architecture/desktop-picker-folders.png)。**Alt+↑** 返回上级，选择工作区时按 **Ctrl+Enter** 直接选定目录。
  [跨目录多选](docs/architecture/desktop-picker-multi.png)支持点击勾选框、**Insert** 或 **Ctrl+空格**。**Shift+点击** 连选，**Enter** 只打开已勾选文件，**Esc** 先清空勾选。
  按 **F6** [核对全部已选路径](docs/architecture/desktop-picker-review.png)。**Delete** 只移出清单，**Ctrl+Z** 撤销移出，**Esc** 回到原目录。
  清单内按 **a** 将全部已选文件加入[当前 Agent 草稿](docs/architecture/desktop-picker-agent.png)，保留原输入，等待你发送。引用较多时按 **F6** 翻页。
  有未保存的修改时会提示[选择版本](docs/architecture/desktop-picker-versions.png)。按 **s** 使用已保存版本，按 **e** 引用此刻的编辑器快照，按 **Esc** 取消整批操作。
- 点击草稿里的 [`@image`](docs/architecture/desktop-agent-image-draft.png) 查看本地图片或 SSH 已同步副本。模型只收到路径、格式、尺寸和文件大小。
  在只读 Git 差异页按 **a** 将选区加入[草稿](docs/architecture/desktop-agent-diff-draft.png)。未选中文字时引用整页，单条上限 200 KiB。
- Agent 同一轮请求修改多个独立文件时，可[逐个查看差异](docs/architecture/desktop-agent-batch.png)。**空格** 勾选，**Ctrl+Z** 撤销勾选，**Enter** 核对。
  [确认页](docs/architecture/desktop-agent-batch-confirm.png)按 **Ctrl+S** 应用勾选项并拒绝其余项，**Esc** 返回修改选择。
  审批时按 **d** 打开完整差异。[SSH 审查](docs/architecture/desktop-agent-ssh-review.png)先读取主机文件，确认时再检查版本。主机或编辑器内容变化会阻止该项写入。
- 在智能体面板右键打开[本地文件修改](docs/architecture/desktop-agent-history.png)或 [SSH 文件修改](docs/architecture/desktop-agent-ssh-undo.png)，也可运行 `agent history`。按 **d** 核对差异，**空格** 多选，**Enter** 核对，**Ctrl+S** 确认。
  可撤销或重做本次对话中每个文件的最近一次修改。保留新建文件，跳过有冲突的文件。SSH 修改等待主机确认。关闭会话后释放快照。
- [命令审批](docs/architecture/desktop-agent-command-review.png)显示执行主机、目录、Shell 和超时。按 **d** 查看详情，**Enter** 仅运行一次，**Esc** 拒绝。
  在智能体面板右键打开[操作历史](docs/architecture/desktop-agent-command-history.png)，核对执行位置、耗时和退出码。
- 在 **视图 → 备忘录** 选中条目即可[分栏预览](docs/architecture/desktop-memo-list.png)。桌面版与 Markdown 文件共用排版，长文可翻页。
  按 **空格** 展开预览。通过 **操作** 菜单可将编号加入 Agent 草稿。
  按 **Enter** 打开[所见即所得编辑器](docs/architecture/desktop-memo.png)。**Ctrl+M** 切换 Markdown 源码，**Ctrl+S** 保存到本机 SQLite。GTK 版可离线排版 LaTeX 公式。
  在[可视化编辑器](docs/usage.md#markdown-memos)按 **Ctrl+M** 切换 Markdown 源码。
- 工作区 Agent 可查询邮件、日程、待办和备忘录的标题与日期。读取正文、修改记录和发信都要[逐次确认](docs/architecture/desktop-personal-review.png)。
- 在 **视图 → [同步中心](docs/architecture/desktop-sync.png)** 选中模块，按 **F5** 单独同步。[窄窗](docs/architecture/desktop-sync-compact.png)也能查看最近结果。选中日历或[待办](docs/architecture/desktop-sync-todo.png)后，可查看上传状态与本地数量。
- 按 **Alt+S** [同步所选的邮件、日历和待办](docs/usage.md#automatic-sync-experimental)。点击状态栏的“重试失败项”可仅重试失败的模块。
- 智能体面板和邮件智能体的齿轮打开「智能体设置」，可选服务商、调整参数或打开服务商向导。
- 「设置 → 导出配置」把已保存的配置打包到配置目录的 exports 文件夹。关闭新客户端，解压后将 config 内的文件放入新配置目录，再启动。
- ZIP 未加密，原样保留配置文件中手填的值。传输前检查敏感内容。密钥文件、保险库、登录会话和插件程序需另行处理。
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

直接运行会打开上一次的工作区。按 **Alt+O** 或选择「会话 → 管理会话」，即可在同一弹窗中管理运行中、已保存和最近的会话。
按 **n** 新建，**Ctrl+S** 另存为，**F2** 重命名，**Delete** 移除。删除存档前会要求确认。
按 **Alt+I** 打开「会话」，用 Alt+Shift+PageUp/PageDown 或点击项目标签切换。邮件、OTP 等仍在顶栏。
多会话标签用颜色和图标显示状态。▶ 表示运行中，! 表示提醒，* 表示未保存。右击标签可查看任务、消息或确认关闭那个会话。
Linux、Windows 和 macOS 默认将同用户、同配置目录的启动请求交给主窗口。设置 `ROBOTOU_SINGLE_INSTANCE=0` 可独立启动。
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

普通 SSH 工作区会自动保存文件标签、光标和拆分布局。设置 `ROBOTOU_NO_AUTO_LAYOUT=1` 可改为手动保存。
另一台设备用相同账号打开同一项目，选择「文件 → 从主机恢复编辑器布局」。也可使用
`remote layout-save` 和 `remote layout-restore`。只同步布局，文件内容需另行保存。
更新后的主机按项目保留最近 8 份不同布局。在「文件 → 编辑器布局历史」中，可保留当前布局或在本地恢复某一份。
v0.10.2 主机只保留一份布局，协作草稿仍为明文。请用 `remote server install` 升级主机端。

两台设备可用同一 SSH 账号运行 `robotou collab work dev@box:/srv/project notes.txt`，共同编辑主机上的已有文件。
换设备后可用 `robotou collab work dev@box:/srv/project --resume` 接续主机最近接受的编辑，版本一致时恢复编辑位置。
更新后的主机会加密保存当前协作草稿。密钥保存在主机私有目录中。保存或明确丢弃草稿后会删除恢复文件。
各自的光标和文件视图独立。断线时输入暂存在本端内存中。重连后，一端增删整行、另一端修改保留段落的编辑可以自动合并。
核对内容后按 **Ctrl+S** 保存。若同一行被一端删除、另一端修改，先按 **Alt+Q** 复制本端草稿，在外部确认副本后再退出。

Git 功能需要 PATH 中有 `git`。智能体的网络提供方需要配置相应凭据。
SQLite 已内置；从源码构建除 Rust 外还需要 C 工具链。

## 桌面工作区

默认构建包含实验性桌面显示。有图形环境时普通启动优先开窗口。无桌面时保留 TUI。可用以下命令明确选择。

```sh
ROBOTOU_DISPLAY=gui cargo run
ROBOTOU_DISPLAY=tui cargo run
cargo run --no-default-features --features mail
```

- 托盘有红点时，点击图标可查看所有会话的待处理通知。也可右键选「全部待处理通知」。托盘只显示数量和来源模块。
- 按 Enter 打开来源，按 Delete 或点击「关闭」将选中通知移入原会话历史。F5 刷新，Alt+M 查看当前会话的通知和历史。
- 打开列表停止本次闪烁。遇到确认框或设置窗口时，请先处理当前窗口，再次点击托盘。
- 默认单例运行。托盘可用时，点关闭收起窗口，点击托盘图标或再次启动可恢复。托盘「退出」会关闭所有会话并结束程序。
- 直接启动会恢复上次退出时未关闭的会话，并选中原来的标签。指定目录、`--session` 或 `--fresh` 时按启动参数打开。
- 设置 → 外观与语言 → 登录系统时启动 Robotou，默认关闭。更新成功后自动重启，有未保存内容或临时终端时先确认。
- [半透明桌面月历](docs/architecture/desktop-wallpaper.png)在右下角显示农历、节日和二十四节气。启用日历插件后，标出有日程的日期，并列出今天的时间和标题。
- 屏幕共享时能看到日程标题。如需隐藏桌面月历，在用户配置 `[desktop]` 下设置 `calendar_wallpaper = false` 并重启。
- 通过 **Alt+I** 管理会话，**Alt+4** 切换内置终端，**Alt+A** 搜索操作。Ctrl 加减号缩放，Ctrl+0 复位，macOS 使用 Command。
- 滚动文件树、Git、数据库、备忘录等树形列表时，[顶部最多固定三级父节点](docs/usage.md#navigation)。点击吸顶行可定位到该节点，保持分支展开。
- 从文件树拖到内置智能体，或右键添加文件、编辑器选区到草稿。可先点引用预览，点 × 移除。图片仅附带元数据。
- [审查文件修改](docs/architecture/desktop-agent.png)时，按 Enter 批准，Esc 拒绝。等待期间本地文件或编辑器内容有变化时，需重新审查。选「全部批准」会放行本次对话中同一工具的后续调用。
- 按 **Alt+9** 查看[彩色 Git 历史](docs/architecture/desktop-git.png)。文件树打开且空间足够时，Git 横跨文件树和编辑区下方。打开终端后，Git 回到左栏。
- 右键选择「在工作区预览」打开 PNG、JPEG 或 GIF 首帧。滚轮缩放，拖动平移，F 适应窗口，1 显示原始像素。
- Linux [邮件阅读区](docs/architecture/desktop-mail-body.png)可直接显示 HTML 正文，默认阻止远程图片。按 **h** 切换文本，按 **o** 在工作区预览。点击邮件正文或预览中的 HTTP、HTTPS 链接可用系统浏览器打开。
- [拖动窗口](docs/architecture/desktop-mail-body-resize.png)时，邮件正文和 HTML、PDF 预览会保留当前页不超过 4 MiB 的画面，停下后按最终尺寸重排。
- 阅读时，空闲的邮件代理收成一行，点击或按 **Ctrl+J** 展开。[窄窗](docs/architecture/desktop-mail-body-compact.png)可点击标签或按 **F6** 切换列表、正文和邮件代理。
- HTML 邮件、HTML 文件和 PDF 也可在工作区预览。用工具栏或左右键翻页。文件预览与源码共用编辑器标签。
- 三端的[文档预览和备忘录编辑](docs/usage.md#rich-preview-setup)使用系统 WebView，无需 Python 或 Qt。
- 图片标签隐藏时释放解码缓存，切回后重新读取，保留缩放和平移位置。SSH 图片可能需要再次传输。
- Linux 桌面程序启动需要 GTK 3 和 WebKitGTK 4.1。Windows 需 WebView2 运行时，macOS 使用 WKWebView。
- 桌面版默认执行[本地和 SSH 的 HTML 预览](docs/architecture/desktop-workspace-ux-preview.png)脚本。可直接点击、输入和滚动。按 **Esc** 返回预览操作，按 **j** 切换脚本。
- 内置终端支持部分 Kitty 图片指令。完整范围、安装方法和实测见[桌面方案](docs/architecture/desktop.md)。

从交互式命令行启动桌面版后，可继续使用原终端。加 `--wait` 可等待窗口退出。
Markdown 和 HTML 预览按 **e** 原位编辑。点击文件链接或按 Tab 选中后回车。SQLite 数据库自动进入 DB 插件。
焦点在终端时，按 **Ctrl+Alt+\\** 左右拆分，按 **Ctrl+Alt+−** 上下拆分。拖动分隔线可调节大小。
按 Alt+A 输入 `contacts` 打开[通讯录](docs/usage.md#address-book)，输入 `memo` 打开备忘录。

## 自愿赞助

在「帮助 → 赞助 Robotou」查看打赏码。也可通过 [Buy Me a Coffee](https://buymeacoffee.com/robotou)、
[PayPal](assets/support/support_paypal.png) 或[支付宝](assets/support/support_alipay.jpg)支持开发。

## 终端图片预览

右键单击文件，选择「在终端预览图片」。也可以在终端输出中按住 **Ctrl** 单击图片路径，或按 **Alt+A** 输入 `file preview_image 图片路径`。路径含空格时加引号。

- **F** 适应窗口，**1** 查看原像素，**+ / -** 或滚轮缩放，方向键或鼠标拖动平移。**F5** 重新读取，**Esc** 或右键退出。底栏也可单击。
- 支持 PNG、JPEG 和 GIF 首帧。自动识别 Kitty、iTerm2 和 SIXEL 终端。没有像素尺寸或经过 tmux、screen 时使用彩色字符预览。字符模式不提供原像素显示。
- 也可运行 `file preview_window 图片路径` 在编辑器中预览图片，桌面端支持 WebP 和 BMP。
- SSH 工作区只读取项目内文件。新服务端按可见区域传输大图。支持受限读取的旧服务端最多读取 16 MiB。详见[预览说明](docs/architecture/terminal-image-preview.md)。

## 语言服务器

打开 [JX 示例](examples/jx/main.jx) 即可使用内置高亮、自动补全、参数提示、诊断、快速修复和格式化。编辑无需安装 JX。
状态栏显示 **JX LSP ✓** 后，输入 `JSON.` 或按 Ctrl+Space 查看候选，按 Tab 接受。
在 `double(21)` 上按 Ctrl+B 可跳转到另一个模块的定义，Alt+F7 查引用，F2 重命名。
旧版 SSH 主机缺少 JX 服务时，可在当前文件内补全。更新远端 Robotou 并重连即可使用跨模块功能。

- 打开项目时自动扫描文件名，打开文件时还会检查脚本首行和编辑器模式声明。无需逐项添加语言。
- 优先使用项目所在主机 PATH 中的服务器。默认按项目询问是否安装缺少的可下载组件。运行 `lsp scan` 可再次检查。
- PowerShell 支持 `.ps1`、`.psm1` 和 `.psd1`。自动安装只包含 PowerShell Editor Services，项目主机需已有 PowerShell 7（`pwsh`）。
- 「设置 → 语言服务器」默认只显示安装策略、安装目录和「单独设置语言」。选择语言后可调整命令或禁用它，按 **Ctrl+F** 也能搜索未展开的配置。

## SSH 工作区优先使用 IPv6

首次用原 SSH 入口登录，客户端自动记住远端报告的稳定公网 IPv6。之后优先尝试该地址，网络不通时回到原 SSH 入口。状态栏显示实际连接使用的 IPv4 或 IPv6。

跳板机、代理、绑定接口和显式地址族设置优先。认证失败或主机密钥异常时停止切换。详见[连接策略](docs/usage.md#workspace-ipv6)。

## Linux SSH 自动选线

打开 **会话 → [连接中心](docs/architecture/desktop-connections.png)** 查看当前线路和延迟。
默认每 5 分钟比较符合条件的 SSH 地址，连续 3 次明显更快才提醒。按 R 确认重连，可能中断终端、端口转发和运行中的任务。

按 A 打开高级网络设置，查看远端主机的 IPv4 和 IPv6。按 E 设置该工作区的出口，按 G 设置全局出口。
空格勾选，Ctrl+S 保存，Esc 取消。单选固定网卡，多选只在所选范围内均衡。清空工作区设置后继承全局选择。

代理、跳板机和手动绑定优先。详见[自动选线的条件和限制](docs/usage.md#automatic-ssh-routing-on-linux)。

## 远程服务端更新

运行 `remote server install`。升级只替换已校验的程序文件，现有 SSH 连接和终端继续运行。兼容连接沿用原服务，下一次启动服务进程时使用新版。

最后一个终端结束且连接关闭后，共享托管进程自行退出。管理服务在没有连接、终端、保留进程和未保存的共享草稿时，连续空闲 60 秒会退出。协议不兼容时会另启服务进程，已有会话仍归原服务管理。

远程主机优先从 GitHub 下载稳定版，校验 SHA-256 后解压。失败时由客户端下载同一版本，再通过 SFTP 增量或全量上传。指定 `--from` 时仍使用本地安装包。

## 在文件面板粘贴

- 在本机文件管理器复制文件、文件夹或混合多选。在 Robotou 文件面板选中目标文件夹，按 **Ctrl+V** 或右击选择「粘贴」。
- 本地工作区直接复制，SSH 工作区自动上传。源文件保留，同名冲突时会询问。
- 终端无法读取桌面文件列表时，可用终端的粘贴操作传入绝对路径或本机 `file://` 地址，每行一个。远程上传前会列出路径和主机，按 **Esc** 可取消。

## USB 串口和 U 盘共享

在「设置 → 高级功能」开启「USB 映射」，或在配置文件的 `[advanced]` 下设置 `usb_mapping = true` 后重启。
默认隐藏。关闭会停止共享，保留主机的设备列表。本地串口终端不受影响。

连接 Linux SSH 工作区，打开「文件 → USB 映射」。选择本机 USB 设备，再点串口波特率或已挂载的 U 盘。核对目标主机后点「开始共享」。
重新打开 USB 窗口，点「停止共享」即可断开。切换工作区或 SSH 断开也会停止。

- 两端需要 Linux 和支持此功能的 robotou。串口使用 8N1、无流控，远端设备名显示为 /dev/pts/编号。
- U 盘须已挂载到 /media、/run/media 或 /mnt 下。远端需可用的 FUSE，文件只读挂载到 ~/Robotou-USB。隐藏文件、符号链接和其他挂载点不共享。
- 仅向可信主机共享。对方可读写串口或读取 U 盘文件。一次共享一个设备，不接管原始 USB 驱动。

## Telnet 和串口会话

按 **Alt+2** 打开会话管理，再按 **t**，或运行 `sessions devices` 新建连接。连接由客户端发起，使用当前电脑的网络和串口。会话管理中按 **l** 打开本地文件夹，按 **n** 新建终端，按 **h** 从当前主机添加会话，按 **o** 显示所有工作区（包括当前工作区）的作业。预览另一个工作区时，这些快捷操作不会执行。

- Telnet 默认端口为 23，可用 `telnet router.local 23` 预填表单。Telnet 明文传输，请仅在可信网络内使用。
- 串口可输入 `COM3` 或 `/dev/ttyUSB0`，也可按 **Ctrl+Space** 选择设备。默认 115200、8N1、无流控。
- **Ctrl+S** 只保存配置，选择「保存并连接」会打开终端。配置不包含登录密码，重启后不会自动连接。
- 在会话页选中设备终端，**Enter** 切换到终端，**R** 重连，**x** 确认后关闭。配置列表支持 **F2** 编辑和 **Delete** 删除。

## Jupyter 笔记本

从文件面板打开 `.ipynb`，即可查看 Markdown、代码、执行序号、文本输出、异常和 PNG/JPEG 图片。支持 nbformat 4，打开文件时不会执行代码。

打开示例或新建空的 `.ipynb` 文件。按 **l**（小写 L）或点击工具栏内核名，方向键选择，Enter 确认，Esc 取消。按 **n** 插入代码单元格。

| 示例 | 所需的本机程序 |
| --- | --- |
| [JX](examples/jx.ipynb) | Linux 上的 `jx repl`，实测 JX 0.14.0。可用 `ROBOTOU_JX` 指定可执行文件的绝对路径 |
| [JavaScript](examples/node.ipynb) | `node`，使用 Node.js，支持 CommonJS 的 `require` 和返回 Promise |
| [Python](examples/notebook.ipynb) | `python3`，Windows 用 `python`，新笔记本默认选用 |


| 操作 | 按键 |
| --- | --- |
| 选择单元格、滚动长输出 | ↑ / ↓、PgUp / PgDn |
| 编辑单元格、结束编辑 | Enter、Esc |
| 在下方添加代码或 Markdown 单元格 | n、m |
| 运行选中单元格、运行后选择下一个 | r、Shift+Enter |
| 按顺序运行全部代码，遇错停止 | a |
| 停止并重置当前内核 | x |
| 清除当前输出、删除单元格 | c、Delete |
| 查看或修改 JSON 源码、返回单元格 | s、Esc |
| 保存笔记本及输出 | Ctrl+S |

内核根据笔记本元数据选择。切换会停止旧进程，保留源码和已保存的输出。按 Ctrl+S 保存选择。切换语言后请检查代码，Robotou 不会自动转换语法。

确认后，代码在笔记本所在目录以当前用户权限运行。仅运行可信代码。同一标签页共享变量，单元格超过 120 秒会停止内核。

JX 按 REPL 的逐行规则执行，支持多行定义。若单元格结束时定义未写完，将报告错误并重置会话。重新运行声明前可按 **x** 重置。

这些内核由 Robotou 直接调用，不依赖 Jupyter 服务。不支持 IPython 魔法命令或交互式输入。SSH 工作区支持查看、编辑和保存。

## 夸克网盘

1. 在「设置 → 插件 → 内置插件」中选择「夸克网盘」并启用。也可在「设置 → 附加组件」中打开开关。
2. 打开「文件 → 夸克网盘」，用手机夸克扫描屏幕上的二维码并确认。登录成功后自动进入网盘。

等待扫码时，过期的二维码会自动更新。按 **Esc** 取消。窗口太小时，请按提示放大终端。
登录有效时再次打开直接进入网盘。插件启用期间会保活，关闭插件或退出 Robotou 后停止。关闭插件前请先卸载通过 F6 手动挂载的目录。

插件随 Robotou 分发，使用非官方网页接口。Linux 客户端需安装 Python 3 和 requests（Debian 或 Ubuntu 软件包为 `python3-requests`）。
扫码确认后，登录凭证自动保存在本机当前数据目录的 `quark/session.json`（权限 `0600`，未加密）。请勿分享此文件。
保活时会同步保存更新的凭证。停用插件或重启 Robotou 后，凭证有效就无需再次扫码。SSH 主机无需接收凭证或另行登录。

### 工作区 .drive

在夸克网盘点「工作区挂载」或按 **F8**，核对主机和路径，选择「读写挂载到 .drive」并按 Enter。再次按 F8 可卸载。选择只对当前工作区连接生效。

Linux 客户端会在夸克网盘创建或复用 `Robotou/工作区目录名`，读写挂载到当前工作区根目录的 `.drive`。
例如，打开 `/home/me/demo` 后，终端中的 `.drive` 对应网盘 `Robotou/demo`。工作区的其他文件不会自动上传。

挂载后，应用和插件可按工作区文件权限读写 `.drive`。建议在项目根目录的 `.gitignore` 中加入 `/.drive` 和 `/.robotou-quark-*/`，同时排除目录和兼容链接。

SSH 工作区使用远程根目录名和远端的 `.drive`。**同名工作区共享云端内容**，请只连接可信主机。
切换工作区、关闭插件或退出会结束原挂载。自动挂载默认关闭。若需对所有工作区开启，在「设置 → 附加组件」启用「在工作区 .drive 挂载夸克网盘」，或设置 `[addons.quark]` 下的 `auto_mount = true`。

系统挂载需要 Linux FUSE。原生挂载可使用本人所有的空目录 `.drive`，建议权限 `0700`，不能是链接。
SSH 主机上的 Robotou 若为 `0.10.5-linux.10` 至 `.12`，客户端会使用远端的 `/usr/bin/python3` 和旧版读写挂载功能。
兼容模式在工作区内新建私有临时目录，再创建指向挂载点的 `.drive` 链接。退出时清理。已有任何同名路径都会跳过，不要提前创建 `.drive`。
网盘窗口标题显示挂载状态、主机和实际路径。以文件树根目录为准，终端内的 `cd` 不改变工作区。SSH 自动挂载复用文件树连接。
挂载失败时仍可在网盘窗口读写。按提示处理后，在网盘列表按 **F5** 重试。已挂载时 F5 会重新检查目录并刷新列表。修改所挂载的根文件夹前请先关闭挂载开关。

### 直接在 Robotou 中读写

无需系统挂载。打开「文件 → 夸克网盘」，或在操作面板执行 `open quark:/文档/笔记.txt`。路径从网盘根目录开始。

| 操作 | 按键 |
| --- | --- |
| 从本机上传单个文件到当前网盘目录 | u 或「上传」 |
| 将文件或文件夹下载到本机，包括使用 SSH 工作区时 | d 或「下载」，选好文件夹后点「下载到此处」 |
| 筛选文件名，包括以快捷键字母开头的名称 | Ctrl+F 开始，Esc 清除 |
| 打开文件夹或编辑 UTF-8 文本（最大 2 MiB） | Enter |
| 保存到网盘，或返回并选择是否放弃修改 | 编辑器中 Ctrl+S 或 Esc |
| 新建文件夹 | 按 F7，输入名称，按 Enter 确认。也可按 n 后用 Tab 切换类型 |
| 移动文件或文件夹 | Ctrl+X 剪切，进入目标目录，Ctrl+V 预览，Enter 确认。Esc 取消 |
| 打开操作菜单 | 右键或 Shift+F10 |
| 重命名、移入恢复目录、恢复 | F2、Delete、Ctrl+R |
| 刷新网盘列表，或将选中项复制到当前工作区 | F5 或列表中 Ctrl+S |

可直接选择本机文件或输入、粘贴路径。核对路径后按 Enter 传输，Esc 取消。单次最多 256 MiB，不覆盖同名项。
上传时显示已发送字节数，连续 90 秒没有进展会停止。若取消或超时，请先用 F5 确认网盘是否已收到文件。

保存时会核对文件版本并将旧版放入 `Robotou-Recovery`。版本冲突时保留草稿，请先复制编辑内容再重新打开文件。此过程包含多次网盘请求。

内置应用用 `ctx.open_file("quark:/文档/笔记.txt")` 打开编辑器，或用 `ctx.quark_files` 在后台列目录、读取和写入。

插件在 `plugin.toml` 中声明 `permissions = ["quark-read", "quark-write"]`，按需申请并由用户启用。权限覆盖整个网盘，仅授权给可信插件。
使用 `files/list`、`files/read`、`files/write` 访问 `quark:/`。更新文件须带读取时返回的 `version`。详见[插件接口](docs/usage.md#quark-plugin-files)。

### 复制到工作区

先在文件面板选好目标目录，再打开「夸克网盘」。输入名称筛选，按 **Backspace** 删除筛选字符或返回上层。
选中文件或文件夹按 **Ctrl+S**，核对主机和目录后按 **Enter** 复制。遇到同名文件会询问，按 **Esc** 取消。
复制操作在客户端暂存文件，传输结束后清理临时副本。

### 在网盘中删除

若使用了 F6 手动挂载，请先卸载。选中一项按 **Delete**，或右击后选择「移入 Robotou-Recovery」。核对名称，默认选中「取消」。按 **↓** 再按 **Enter** 确认，或按 **Esc** 返回。
文件夹及其全部内容会一起移入 `Robotou-Recovery`，仍占用网盘空间。回到删除时所在目录（包括根目录），按 **Ctrl+R** 恢复。

### 在 Linux 上挂载

1. 在本机或 SSH 工作区打开「夸克网盘」。选中想共享的文件夹，按 **F6**。
2. 默认选中当前工作区只读挂载，也可选择读写。在 SSH 工作区选择「同时读写挂载到」或「同时只读挂载到」，核对主机和路径后按 **Enter**。
3. 按 **Esc** 关闭窗口，挂载继续生效。重新打开「夸克网盘」，按 **F6** 卸载，或按 **Enter** 继续浏览。

双端共享时，两端都打开各自的 `~/Robotou-Quark`。两端共用本机缓存。按 **F6** 卸载、任一端断开或切换工作区都会结束整组挂载。
双端读写时，同一文件只允许一端持有写入句柄。关闭后另一端可写。网盘窗口、插件或其他客户端的变更需要重新挂载才能刷新。`.drive` 可用 F8 卸载后重新挂载来刷新。

挂载目标需为 Linux，当前用户需能使用 `/dev/fuse` 和 `fusermount3`。F6 手动挂载点为 `~/Robotou-Quark`，不存在时自动创建。
已有目录必须属于当前用户、为空且其他用户不可写。每个目标用户同时只能在该路径挂载一个文件夹。

远端挂载要求 SSH 主机已安装配套的 `~/.robotou/bin/robotou`，且可通过 SSH 密钥或代理免交互连接。服务端无需登录夸克。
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

1. 在目标目录按 **Ctrl+R**。用 **空格**、单击复选框或 **Ctrl+单击** 勾选备份。按 **PgUp / PgDn** 或滚动鼠标滚轮跨页选择，合计最多 8 项。
2. 在备份行按 **Enter**，核对已选项目和每个目标文件名。用方向键选中明细可查看完整路径，再回到第一行按 **Enter** 确认。
3. 多项会按列表顺序恢复到当前目录。同名版本分别保存。若想恢复到不同的原目录，请逐项恢复。

**Ctrl+A** 全选或取消全选当前页，其他页的选择不变。全选会超过 8 项时保留原选择。加载更早的备份会保留勾选，修改筛选或刷新列表会清除勾选。
输入含空格的文件名可用 **Shift+空格** 或粘贴。按 **Esc** 可退出预览，再按一次清除勾选。

批量恢复时按 **Esc** 会在当前项完成后停止，遇到错误也会停止。已完成项从列表移除，未完成项保持勾选。按 **Esc** 返回列表，再按 **Enter** 核对剩余项目的目标路径。

## 同步与断线恢复

- 在日历或待办按 **F5**，查看本次云端写入成功次数。一次任务及其清单可能对应多次写入。显示 0 表示本次没有收到成功的写入确认。
- 「仅下载」可按 **Shift+S** 再按 **A** 检查上传授权。「仅本地」可按 **Shift+S** 再按 **Y** 逐条核对，先检查云端是否已有副本。
- 若发信结果未知，请先检查已发送文件夹，避免重复发送。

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

Linux GNU 版安装后，可从应用菜单打开 **robotou**，也可在项目目录运行 `robotou`。
没有图形环境时会进入终端界面。安装时设置 `ROBOTOU_NO_DESKTOP=1` 可跳过菜单入口和图标。
静态 musl 包用于终端和 SSH 主机。桌面版优先使用 Wayland 原生剪贴板，具体支持取决于合成器。

Windows（x86_64，PowerShell），安装到 `%LOCALAPPDATA%\Programs\robotou`，并加入你的 PATH：

```powershell
irm https://raw.githubusercontent.com/12Tall/robotou/main/install.ps1 | iex
```

两者都会先校验 SHA-256，再安装最新正式版和 shell 补全。
如果此前使用的是 nightly，请重新运行一次安装脚本，以后即可通过 `robotou update` 更新正式版。
`ROBOTOU_INSTALL_DIR` 可安装到别处；`ROBOTOU_NO_MODIFY_PATH=1` 则不改动 PATH、补全和启动文件。
`robotou update` 在其所在文件夹不在 PATH 中时，也会用同样的方式把它加入。之后：

```sh
robotou update           # 默认使用稳定版
robotou update --check   # 只告知是否有更新的版本
robotou update --preview --check  # 只检查适合当前平台的预览版
robotou update --preview          # 更新到较新的预览版，通知正在运行的工作区重启
robotou completions install bash  # 为指定 shell 安装补全
robotou --version        # robotou 0.1.0 (7248187)：构建所用的提交
```

**Linux 预览版**从 `0.10.0-linux.2` 起支持 `--preview`。使用 `linux.1` 时，先[下载对应压缩包和 SHA256SUMS](https://github.com/12Tall/robotou/releases/tag/v0.10.0-linux.2)，
放在同一目录，运行一次 `robotou update --from <压缩包路径>`。
预览参数只对本次命令生效，更新会保留当前 CPU 架构和 libc 类型。
用 `robotou update --preview --force` 重装预览版或替换本地构建，用 `robotou update --force` 切回稳定版。

稳定版每天启动时会检查一次是否有更新的构建，并在状态栏提示。在 `config.toml` 中设置
`[update] auto = true` 会同时安装它，`check = false` 则不再检查。自己构建的版本（`cargo build`）
从不检查，`robotou update` 只有加上 `--force` 才会替换它。

## 卸载客户端

先保存工作，断开网盘挂载并退出 Robotou。如需一并移除本机终端服务，请在卸载客户端前运行
`robotou server uninstall`。这会结束该服务上的终端和任务。

macOS 和 Linux

```sh
curl -fsSL https://raw.githubusercontent.com/12Tall/robotou/main/install.sh | sh -s -- --uninstall
```

Windows PowerShell

```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/12Tall/robotou/main/install.ps1))) -Uninstall
```

卸载保留设置、会话、凭据和项目文件。自定义安装目录请沿用安装时的 `ROBOTOU_INSTALL_DIR`。
完成后重新打开终端。[离线卸载与清理范围](docs/install.md#uninstall)

## 发布

[最新正式版](https://github.com/12Tall/robotou/releases/latest) 提供 Linux（x86_64、ARM64）、Windows x64、
macOS（Intel）及 Linux 静态终端和服务端。例如：

```sh
curl -L https://github.com/12Tall/robotou/releases/latest/download/robotou-x86_64-unknown-linux-gnu.tar.gz | tar xz
./robotou-x86_64-unknown-linux-gnu/robotou
```

仅推送与工作区版本一致的稳定版标签（如 `v0.1.0`）才会自动发布。推送到 `main` 只运行 CI。
手动发布预览版时，构建阶段设置 `ROBOTOU_PREVIEW=1`，并保持 `ROBOTOU_COMMIT` 未设置。
