# 远程应用与桌面接入方案

状态为设计草案。第一步只规划会话入口和外部窗口，暂不引入新的网络服务、内置桌面协议或额外安装器。

## 用户看到什么

| 想看的内容 | 远端前提 | Windows 客户端的打开方式 |
| --- | --- | --- |
| Codex 输出的项目图片 | 有可读取的文件路径 | Robotou 独立预览窗。SSH 项目从当前工作区读取 |
| 一个 Windows 应用窗口 | Windows Server RDS 已发布该 RemoteApp，用户有权访问 | 用户选取管理员提供的可信 `.rdp` 文件，交给系统远程桌面客户端 |
| 已分配的云端应用 | Azure Virtual Desktop 已分配 RemoteApp | 通过 Windows App 工作区打开已分配的应用，首版提供指引 |
| Windows 整个桌面 | 主机支持并已开启远程桌面，当前用户有登录权限 | 经用户确认打开系统远程桌面客户端 |
| 一个 Linux 图形应用 | 远端程序支持 X11，SSH 服务端允许转发，本机有可用的 X Server | 独立的 SSH 图形会话。Windows 可选已有的 VcXsrv，Linux 使用现有 X11 或 XWayland |

普通 Windows 电脑仅开启远程桌面时，按整桌面处理。单独的应用窗口需要远端提供相应能力。不能仅凭一个 EXE 路径推断远端已发布应用。

RemoteApp 启动的是获授权的远程程序。它不保证能看到另一位用户已经打开的窗口。若目标是查看原桌面现场，需要另行确认桌面共享方式和授权。

## 会话入口

1. 在会话页按 **n**，选择「远程应用」或「远程桌面」。已有 **Alt+2**、**F2**、**Delete** 映射继续生效。
2. 先选择远端系统和显示范围。Windows 用户若不确定，可选择「我有发布文件」「我有工作区」或「仅知道主机地址」。
3. 只知道地址时，说明完整桌面模式的效果。切换显示范围须再次确认，不能在单应用失败后自动打开整个桌面。
4. **Ctrl+S** 只保存配置。**Enter** 确认打开，**Esc** 逐层取消。键鼠入口、操作面板、提示和中英文说明同步更新。
5. 列表区分「未配置」「待确认」「已交给系统客户端」「启动失败」。外部进程启动不能作为登录成功、应用可见或已断线的证据。

## 第一阶段 · Windows 客户端

- 优先接入现有 `mstsc.exe`，用独立参数传入用户选定的本地连接文件或已确认的目标。保持外部窗口原有的任务栏、输入法和缩放行为。
- 不执行来自终端输出或项目文件的连接指令。只在用户主动选择时打开连接文件。保留原始签名、系统发布者和资源重定向提示。
- 登录、证书校验与网关认证交给系统客户端。仅保存名称、模式和目标引用，不导入密码或复制连接文件到项目、日志和设置同步中。
- 未提供可信发布文件时提示用户确认 RDS 或 AVD 工作区。未安装客户端、登录取消、目标拒绝分别提示，不更改主机设置。
- 先验证管理员提供的 RDS RemoteApp 和标准桌面。云端工作区的自动枚举、嵌入 TUI、非 Windows 客户端留待后续评估。

## 第二阶段 · Linux 应用转发

`crates/robotou-remote/src/ssh.rs` 的通用连接显式使用 `-x`。继续保持文件、代理、终端和后台任务的默认行为。另建一次性图形 SSH 会话，复用现有主机校验。

- 先检查本地显示环境、SSH 实现和远端权限。Windows 的 SSH 实现与 X Server 组合须实测，不能仅凭安装路径判为可用。
- 由 SSH 在该连接内分配远端显示环境。普通转发不可用时给出诊断，不自动升级为受信任转发，不关闭访问控制，不开放公网显示端口。
- 不向常驻服务写入临时显示环境。每个图形会话单独管理连接，关闭时仅释放本次创建的资源，不终止用户原有的 X Server。
- 转发断开时提示窗口可能关闭，重新连接前由用户确认。不能保证原应用状态恢复。需要弱网重连时单独验证 Xpra 的持久会话方案。

## 验收与决策

| 场景 | 通过标准 |
| --- | --- |
| 已发布 Windows 应用 | 单独窗口可交互，中文输入、缩放和多显示器正常。只关闭该窗口不影响已有 SSH 终端 |
| Windows 整桌面 | 单应用不可用时解释原因，只有用户确认后才打开整桌面 |
| 不可信文件、缺少客户端或取消登录 | 保留系统警告。不自动重试，不记录凭据，不误报成功 |
| Windows 与 Linux 客户端显示 Linux 图形程序 | 分别验证简单窗口和 GTK 应用。两台主机并发时窗口互不串用 |
| 掉线、睡眠、关闭、重复点击 | 明确区分已知失败与外部状态未知。无重复启动、残留转发或自动重放 |
| 回归 | 原有 SSH 终端、文件传输、预览、主机校验和自定义快捷键保持原行为 |

实施前先确认远端是普通 Windows、RDS 还是 AVD，以及要启动一个程序还是查看现有桌面。首轮用测试主机和无敏感数据的应用验收。

## 依据

- 微软的 [RDS 发布应用](https://learn.microsoft.com/en-us/windows-server/remote/remote-desktop-services/rds-create-collection) 与 [Azure Virtual Desktop 应用组](https://learn.microsoft.com/azure/virtual-desktop/manage-app-groups)
- 微软的 [mstsc 用法](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/mstsc) 与 [RDP 文件安全提示](https://learn.microsoft.com/windows-server/remote/remote-desktop-services/remotepc/understanding-security-warnings)
- [OpenSSH 图形转发](https://man.openbsd.org/ssh.1#X11_FORWARDING)、[VcXsrv](https://github.com/marchaesen/vcxsrv/releases) 与 [Xpra](https://xpra.org/)
