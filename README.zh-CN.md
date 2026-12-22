<p align="center">
  <img src="assets/icon/robotou.png" width="128" alt="robotou 胡萝卜工程师标志">
</p>

# robotou

[English](README.md) | 简体中文

一个用 Rust 编写的终端工作区（TUI），用于编程、AI 智能体和 SQL。

> 状态：早期。里程碑 1–7、SQLite 和设置编辑器已经实现。剩余工作和验证情况见
> [路线图](docs/roadmap.md)。

## 现有功能

- 右击编辑器文件标签可关闭它、其他文件、左侧、右侧或全部文件。按 **Shift+F10** 再按 **t** 操作当前标签。批量关闭前请核对带 * 的未保存文件，按 **Esc** 取消。
- 工作区标签页、分割窗格、停靠面板、鼠标支持和会话保存。
- 按 **Alt+N** [搜索文件、操作和设置](docs/usage.md#the-palette)，按 **Alt+A** 只搜操作。可以输入「日历同步」「重试失败项」或快捷键 `Alt+S`。
- 打开邮件、日历或待办，在窗口右上角点「操作」新建或管理当前插件的内容。也可在插件窗口按 **Alt+A** 查找操作。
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
- OTP、邮件和网页版邮件不再因闲置锁定。OTP 按 **L** 只锁验证码，邮件照常工作。首次使用或系统凭据库不可用时仍需输入口令。
- OTP 勾选多项或按住 Ctrl、Shift 点击，右击选「导出所选验证码」。确认后在数据目录的 `otp/exports/` 生成加密 JSON，含所选密钥和备注，用原口令导入。
- 在 OTP 列表中单击选择，双击条目或按 **Ctrl+C** 复制当前验证码。复制不会推进 HOTP 计数器。
- 通过 IMAP 和 SMTP 收发邮件：多个账户保存在加密保险库中，支持密码或 Microsoft/Google 登录；阅读、撰写、回复、转发。
- 邮件列表可直接勾选，按住 **Ctrl** 点击可多选，按住 **Shift** 点击可连选。右击已选邮件可批量操作。按两次 **Delete** 确认删除，**Esc** 取消。
- 右击已选邮件导出，单封为 EML，多封为 MBOX。终端保存在数据目录的 `mail/exports/`，网页由浏览器下载。文件未加密。
- 阅读邮件时点「▾ 贝叶斯分类」或网页版分类下拉框，直接改选、新增或撤销本封标注。删除分类会先确认样本数，保留邮件和规则。至少标注两类后才会出现建议。
- 在「设置 → 附加组件 → 插件入口顺序」按空格输入标识，如 `mail calendar todo otp db`。保存立即生效，设置固定在最右侧。
- 终端标签可单击 ×，也可右击选择「关闭终端会话」。关闭会结束该终端的命令。关闭后台标签不会切走当前会话。
- 日历、待办、邮件和 OTP 在支持 Kitty 图形协议的终端显示彩色窗口图标。邮件有未读圆点，OTP 显示当前动态码的倒计时条。设置 `ROBOTOU_IMAGE_PROTOCOL=text` 可使用纯文字界面。
- 邮件和 Outlook 日历默认共用 Thunderbird 的公开应用 ID。微软授权页可能显示 Mozilla Thunderbird，请核对账号和日历权限。已有自定义日历 ID 优先，可用 `robotou --outlook-client` 修改。
- 用 Microsoft 登录邮箱后，可直接进入日历授权。已有账户从邮件或日历的「操作 → 设置 Outlook 日历同步」进入。定时同步需勾选日历并打开自动同步。
- [本地邮件分类与规则](docs/usage.md#automatic-rules-for-new-inbox-mail)支持批量试跑。每条自动规则都需单独确认，仅在本次解锁期间生效。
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

直接运行会打开上一次的工作区；Alt+O（或 `≡` 菜单）可选择运行中的会话、已保存的会话、文件夹和主机。
按 **Alt+I** 打开「会话」，用 Alt+Shift+PageUp/PageDown 或点击项目标签切换。邮件、OTP 等仍在顶栏。
多会话标签用颜色和图标显示状态。▶ 表示运行中，! 表示提醒，* 表示未保存。右击标签可查看任务、消息或确认关闭那个会话。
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

## 终端图片预览

右键单击文件，选择「在终端预览图片」。也可以在终端输出中按住 **Ctrl** 单击图片路径，或按 **Alt+A** 输入 `file preview_image 图片路径`。路径含空格时加引号。

- **F** 适应窗口，**1** 查看原像素，**+ / -** 或滚轮缩放，方向键或鼠标拖动平移。**F5** 重新读取，**Esc** 或右键退出。底栏也可单击。
- 支持 PNG、JPEG 和 GIF 首帧。自动识别 Kitty、iTerm2 和 SIXEL 终端。tmux 单窗格连接 Kitty 或 Ghostty 时可开启 `allow-passthrough`。无法确认透传条件、缺少像素尺寸或使用 screen 时显示彩色字符。字符模式不提供原像素显示。
- 也可运行 `file preview_window 图片路径` 打开独立窗口。WebP 和 BMP 的 Ctrl+单击仍使用独立窗口。
- SSH 工作区只读取项目内文件。新服务端按可见区域传输大图，原像素平移时可复用重叠区域。支持受限读取的旧服务端最多读取 16 MiB。详见[预览说明](docs/architecture/terminal-image-preview.md)。

### 网页高清预览

按 **Alt+A** 输入 `web preview https://example.org`，或点击内置浏览器工具栏的 **HD**。默认显示整页。按 **1** 看原像素，拖动或用方向键平移。放大后用 **PageUp / PageDown** 翻页，**Home / End** 跳到顶部或底部。

单击链接或按钮，按 **退格** 后退。点中普通输入框后按 **F2**，输入或粘贴新内容，按 **回车** 替换，按 **Esc** 放弃。提交表单需单击网页上的提交按钮。按 **R** 更新画面，**F5** 用新配置重新打开起始网址，**Esc** 退出。

需要本机安装 Chromium 系浏览器或 Firefox。可用 `ROBOTOU_WEB_BROWSER` 指定可执行文件的绝对路径。预览使用独立临时配置。页面过大时会标注截断，无法启动交互接口时回退到静态快照。[查看限制和快捷键](docs/architecture/terminal-image-preview.md)

## 语言服务器

- 打开项目时自动扫描文件名，打开文件时还会检查脚本首行和编辑器模式声明。无需逐项添加语言。
- 优先使用项目所在主机 PATH 中的服务器。默认按项目询问是否安装缺少的可下载组件。运行 `lsp scan` 可再次检查。
- PowerShell 支持 `.ps1`、`.psm1` 和 `.psd1`。自动安装只包含 PowerShell Editor Services，项目主机需已有 PowerShell 7（`pwsh`）。
- 「设置 → 语言服务器」默认只显示安装策略、安装目录和「单独设置语言」。选择语言后可调整命令或禁用它，按 **Ctrl+F** 也能搜索未展开的配置。

## 远程服务端更新

运行 `remote server install`。升级只替换已校验的程序文件，现有 SSH 连接和终端继续运行。兼容连接沿用原服务，下一次启动服务进程时使用新版。

没有连接、终端、保留进程和未保存的共享草稿后，服务连续空闲 60 秒会退出。协议不兼容时会另启服务进程，已有会话仍归原服务管理。

客户端仍下载完整发行包。已支持增量更新的服务端会在本机重建新版。首次安装、旧版不支持、差异过大或重建校验失败时，自动全量上传。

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

按 **Alt+2** 进入会话页，再按 **n**，或从「会话 → Telnet / 串口」新建连接。连接由客户端发起，使用当前电脑的网络和串口。

- Telnet 默认端口为 23，可用 `telnet router.local 23` 预填表单。Telnet 明文传输，请仅在可信网络内使用。
- 串口可输入 `COM3` 或 `/dev/ttyUSB0`，也可按 **Ctrl+Space** 选择设备。默认 115200、8N1、无流控。
- **Ctrl+S** 只保存配置，选择「保存并连接」会打开终端。配置不包含登录密码，重启后不会自动连接。
- 在会话页选中设备终端，**Enter** 切换到终端，**R** 重连，**x** 确认后关闭。配置列表支持 **F2** 编辑和 **Delete** 删除。

## 夸克网盘

夸克网盘默认隐藏。在「设置 → 高级功能」开启「夸克网盘」，或在 `[addons.quark]` 下设置 `enabled = true` 后重启。已有明确设置会保留。关闭前请先解除挂载。

**终端扫码登录（实验性）**　打开「文件 → 夸克网盘」，选择「扫码应用设置（管理员）」。需要夸克批准的扫码应用。管理员首次在「扫码应用设置（管理员）」中填入自有应用 ID、签名密钥和 Agent ID。预览版没有内置应用身份，未登记时会提示缺少配置。真实账号登录尚未联调。

图形终端会显示带白边的原像素二维码，普通终端会显示字符码。窗口过小时可按 **Ctrl+C** 复制本次授权链接。**R** 刷新，**Esc** 取消。过期后旧码自动清除。

[夸克官网](https://pan.quark.cn/)的扫码只登录网页。Robotou 需要单独授权。已有配置可选「使用已保存的配置登录」。

**在 Robotou 内复制或挂载文件（实验性）**　选择「配置浏览器授权」。需要已登记的夸克应用，回调地址为 `http://127.0.0.1:43867/quark/callback`。
在本机表单填写应用 ID、签名密钥和 OAuth 应用密钥。点击「保存并登录」或按 **Ctrl+S**，在同一台电脑的浏览器中确认授权。按 **Esc** 放弃填写，返回登录页。
授权成功后，签名密钥、应用密钥和访问令牌保存在系统密钥环。应用 ID 存在配置目录的 `quark-client-id`，环境变量 `ROBOTOU_QUARK_CLIENT_ID` 优先。
已有配置时，使用登记的登录方式申请授权。也可以按 **Ctrl+L** 重新登录。

1. 在本地或 SSH 工作区的文件面板选中目标文件夹。选中文件时会使用它所在的目录。
2. 打开「文件 → 夸克网盘」，也可按 **Alt+A** 搜索「夸克网盘」。需要登录时，按 **Ctrl+L** 重新申请授权。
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

Linux（x86_64、arm64）和 macOS（Intel、M 系列）安装到 `~/.local/bin`，并在你的 shell 启动文件（`~/.zshrc`、
`~/.bashrc`、fish 的 `conf.d`，否则 `~/.profile`）中加一行把它加入 PATH：

```sh
curl -fsSL https://raw.githubusercontent.com/12Tall/robotou/main/install.sh | sh
```

请在 Mac 原生终端中运行，脚本会自动选包。也可以手动下载
[M 系列版](https://github.com/12Tall/robotou/releases/latest/download/robotou-aarch64-apple-darwin.tar.gz)
或 [Intel 版](https://github.com/12Tall/robotou/releases/latest/download/robotou-x86_64-apple-darwin.tar.gz)。
Mac 版为终端程序，采用临时签名，未经 Apple 公证。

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

[最新正式版](https://github.com/12Tall/robotou/releases/latest) 提供 macOS（Intel、M 系列）、Linux（x86_64）、Windows（x86_64）
和不依赖系统 libc 的 Linux 静态构建（x86_64、aarch64）。例如：

```sh
curl -L https://github.com/12Tall/robotou/releases/latest/download/robotou-x86_64-unknown-linux-gnu.tar.gz | tar xz
./robotou-x86_64-unknown-linux-gnu/robotou
```

仅推送与工作区版本一致的版本标签（如 `v0.1.0`）才会发布。推送到 `main` 只运行 CI，不自动发布。
