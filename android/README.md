# robotou Android · 0.4.3 原生预发布版

Android 9 及以上。原生版使用 Android Views 和 Canvas，无需 WebView。手机通过 SSH 直接连接主机。默认使用 robotou 原生会话，不依赖 tmux。

下载 [android-v0.4.3](https://github.com/12Tall/robotou/releases/tag/android-v0.4.3) 的 `robotou-android-0.4.3.apk`，安装后打开 **robotou Native**。
包名为 `io.github.robotou.ssh.nativeui`。旧版 WebView 客户端使用不同包名，可以同时安装。

使用长期签名的 0.4.0 至 0.4.2 预发布包可直接覆盖升级。0.4.2 支持在应用内检查更新，更早版本请手动下载安装。
独立包名的 robotou Preview 可以与本版共存，两者不共享主机、会话或凭据。

## 0.4.3 新功能

| 操作 | 效果 |
| --- | --- |
| 会话「••• → 关闭会话并移除」或列表 Delete | 确认后结束指定远端会话，其他连接到同一会话的客户端也会断开。未保存的工作可能丢失。 |
| 断开连接 | 保留 robotou 或 tmux 远端会话和本机记录，之后可以接回。 |
| 离线会话「仅移除记录」 | 只删除本机快捷方式，不向主机发送关闭命令。 |
| 远端程序支持鼠标 | 直接轻点按钮，发送对应位置的鼠标按下和释放。滑动、长按、取消触摸和本地回看不会触发点击。 |
| 纯文本选项 | 点带编号或快捷键的选项，例如 `1. Allow`、`Yes (y)`、`[Y/n]`，核对提示后发送一个键。不会自动回车。 |
| 中文输入 | 按 ⌨ 调出输入法，拼音选词后发送。需要键盘操作的程序仍可用方向键、Enter、Tab 和 Ctrl。 |
| SSH 密码、私钥口令 | 默认使用系统密码键盘。需要中文时，可在弹窗勾选「允许中文输入」，请只使用可信输入法。 |
| 远端命令等待密码 | 先确认程序已关闭回显。用「终端密码」或「密码」热键输入，点发送后自行按 Enter。应用不保存此密码，无法控制远端回显。 |

关闭操作使用 robotou 的单会话命令或 tmux 的精确会话名。离线时会要求登录，已有凭据可复用。关闭失败会保留本机记录。
普通 SSH 关闭的是当前 SSH 终端，不会清理已独立运行的后台任务。没有明确快捷键且不支持鼠标的界面请使用键盘操作。

### Android 0.4.3

- **Shut down and remove** ends the named robotou or tmux session after confirmation. All its clients disconnect. Detached sessions require authentication.
- **Disconnect** keeps a persistent session running. **Remove record only** forgets a local shortcut. Closing plain SSH may leave detached jobs running.
- Tap a remote mouse-enabled button to click. For numbered or labeled shortcuts, confirm the displayed key. Plain text without shortcuts still needs the keyboard.
- Use ⌨ for direct CLI typing and Chinese IME composition. Enable Chinese in password prompts only with a trusted keyboard.
- **Terminal password** sends masked input without Enter or saving. Check that the remote program has disabled echo before sending.

## 0.4.2 新功能

### 主机、会话和提醒

- 顶栏「会话」可切换或新建连接，同时最多 8 个。切换保留各自的终端，圆点表示有新输出。
- 在「••• → 重命名会话」修改手机上的名称，留空恢复默认。robotou 和 tmux 会话重启应用后保留别名，普通 SSH 随临时连接保留。
- 点终端标题查看用户、地址、模式、保活和已连接时长。独立通道读取主机名、系统、负载、运行时间、内存和主目录磁盘用量。按 F5 刷新。
- 受限账号或非 Linux 系统可能缺少指标。编辑主机可设置保活间隔为 15、30、60 秒或关闭，对该主机全部连接生效。默认 15 秒，重试上限 3。
- 「⚙ → 状态提醒」可分别关闭图标和短振动。▶ 运行，⚠ 待查看，✓ 完成，✕ 异常结束。短振动间隔至少两秒。
- 识别终端响铃、常见确认提示、OSC 通知、OSC 133/633 命令标记和普通 SSH 退出状态。普通 Shell 也会尝试识别回车后原提示符重新出现。
- 提示符识别可能遗漏或误判，无法确认任意程序的退出码。仅在客户端进程和连接存活时接收新信号，后台可能被系统限制。提醒不会代替用户确认。

### 对话滚动

- 手指向下拖动看更早的消息，向上推回到后续内容。程序开启鼠标跟踪时，会向触点所在的远端窗口发送滚轮事件。
- 默认自动选择滚动方式。全屏备用屏幕未开启鼠标时按页翻动，普通终端则浏览手机历史。仅本地历史支持惯性滑动。
- 翻不动时打开「••• → 对话滚动」。选择「远端翻页」会发送 PgUp / PgDn，选择「本地历史」只滚动手机缓存。手动选择适用于当前连接。
- 也可以仅点一次 PgUp 或 PgDn 测试远端是否支持翻页。某些程序会把翻页键用于其他操作，离开程序后可以切回「自动」。
- 「本地最早」和「本地最新」只跳转到手机保存的范围。右侧滑块表示本地阅读位置。远端未提供、已清空或已被覆盖的历史无法补回。

### 文件和剪贴板

- 在线打开「••• → 远程文件」或点「文件」热键。使用当前 SSH 连接的 SFTP 子系统。起点是 SFTP 主目录，可能与终端工作目录不同。
- 点目录进入，↑ 返回上级，长按可重命名、粘贴路径或确认删除。删除仅支持文件和空目录。点普通文件下载并在系统选择器中选择保存位置。
- 点「上传」选本机文件。剪贴板含可读的内容 URI 时，点「粘贴」上传第一项，先选目录，再确认名称。纯文本沿用粘贴预览。
- 已有同名文件会提示改名。上传完成后可点「粘贴路径」，以 POSIX Shell 单引号转义，不发回车。使用嵌套 SSH 或其他 Shell 时请先核对路径。
- 关闭文件窗口会取消正在进行的传输。中断可能留下部分下载或远端临时文件。每个目录最多显示 5000 项，隐藏不安全名称，符号链接不直接下载。
- 「⚙ → 热键排序」先点按键，再点同组目标位置，可重置或取消。前四个热键常驻，其余横向滚动。数字行单独排序。

### 应用更新

每天回到前台时自动检查一次 GitHub。发现较新的 Android 版本后，主机页显示提示。「⚙ → 检查更新」可关闭或手动检查。
确认下载后，客户端核对大小、SHA-256、包名、版本名、递增的版本号与签名，再交给 Android 系统安装器确认。系统可能要求允许此来源安装。
调试包与发布包的签名不同，无法相互覆盖。安装包校验失败时不会交给系统。

### Android 0.4.2

- Use **Tabs** to switch or add connections. Rename each session from its menu. Clear the name to restore the default.
- Tap the terminal title for host details. F5 refreshes the report. Edit a host to set its SSH keepalive interval.
- **Settings** controls shortcut order, vibration, status icons and daily GitHub checks. Tap a key, then its new position.
- ▶ running, ⚠ attention, ✓ finished, ✕ failed. Signals and prompts vary by shell. Android may suspend background connections.
- Drag down for older messages. Auto uses mouse wheel reports, page keys on the alternate screen, or local history.
- In **Conversation scrolling**, select remote pages or local history for this connection. PgUp / PgDn always go to the host.
- **Remote files** uses SFTP. Tap a file to download. Hold for actions. Use n, F2, Delete and F5 to create folders, rename, remove and refresh.
- Paste a clipboard image or file, choose a remote folder, then confirm its name. **Paste path** inserts a quoted path without Enter.
- Confirm an update to download and verify it before Android asks to install it. Debug and release signatures differ.

## 从原生调试版迁移

原生调试版与预发布包签名不同，不能直接覆盖。
卸载会清除手机上的主机记录、信任的指纹、登录凭据和会话快捷方式。请先确认能重新登录，另存必要的主机信息，保留原始私钥。
记录远端会话名，断开保留会话，避免执行 `exit`。先处理普通 SSH 中尚未完成的任务。
卸载原生调试版后再安装本包。重新添加相同主机和账号，核对指纹后选择仍在运行的 robotou 会话。
旧版 tmux 会话可以在同一远端登录账号中手动接回。

## 第一次连接

1. 安装 APK，打开「添加主机」，填写地址、用户名和端口。默认端口为 22。IPv6 地址不用加方括号。
2. 选择密码或私钥文件。默认只保存主机配置，每次连接时输入密码或选择私钥。加密私钥需要输入口令。
3. 默认勾选自动安装并进入 robotou 模式。选择 tmux 或普通 SSH 会取消自动安装，再勾选会切回 robotou。
4. 保存后点主机。第一次连接先向管理员核对 SHA256 主机指纹。指纹变化会阻止连接。
5. 如果管理员确认更换了主机密钥，在主机行的更多菜单里忘记旧指纹。重新连接时再核对新指纹。

这是预发布版本，请先用测试主机验证。尚未在 Android 真机上验证软键盘、文件选择器和网络切换。

## 自动接回与登录凭据

1. 在「编辑主机」里开启「断线自动接回」。默认开启，需要已保存的凭据或已启用的本机密钥。
2. 在密码或口令弹窗勾选本机加密保存。默认不勾选。用私钥登录时保存的是文件副本和口令，无需持续访问原文件。
3. 连接成功后才写入密文。使用 [Android Keystore](https://developer.android.com/privacy-and-security/keystore) 中的 AES 密钥和 GCM 加密，凭据绑定主机记录、地址、端口、用户名和认证方式。
4. 保存后下次连接不再要求重复输入。本版没有另加生物识别或应用锁，能操作已解锁手机的人可以用保存的凭据连接。请仅在个人测试设备使用。
5. 主机右侧「••• → 登录凭据 → 清除凭据」可移除本机副本。下次登录重新输入或另选文件即可更换。清除不会删除原文件或中断在线会话。
6. 更改主机地址、端口、用户、认证方式或删除主机会清除相应凭据。忘记主机指纹时，清除同一地址和端口下所有账号的本机凭据。

| 情况 | 行为 |
| --- | --- |
| 已上线的 robotou 或 tmux 会话意外断线 | 具备已保存凭据并开启自动接回时，尝试接回原会话。终端可点「停止重试」 |
| 没有可用网络或应用在后台 | 暂停新尝试，网络恢复且应用回到前台后继续。未申请常驻后台服务 |
| 反复断线 | 依次等待 2、4、8、16、30 秒，最多尝试 5 次。稳定在线 30 秒后重置计数 |
| 用户主动断开、认证失败、指纹不符、原会话不存在 | 停止自动接回，不重放输入，不自动替换指纹 |
| 进程被系统终止、用户关闭应用 | 重新打开后手动选择会话。没有保存凭据时需要重新认证 |
| 普通 SSH | 仅支持重新登录，不自动接回 |

### 在手机上生成密钥并安装公钥

1. 用原登录方式连上主机。打开在线会话的「••• → 安装本机公钥 · ssh-copy-id」，核对用户名、地址和端口再确认。
2. 手机为这条主机记录生成 ECDSA P-256 密钥对，用 Android Keystore 保护的 AES 密钥加密保存私钥。取消确认不会生成密钥。
3. 客户端通过独立 SSH 通道追加公钥到当前账号的 `~/.ssh/authorized_keys`。需要支持 POSIX Shell、awk 和公钥认证，使用默认授权文件位置。
4. 手机另开连接，核对同一主机指纹，用新密钥试登录。成功后优先用本机密钥。验证失败时原登录方式保持不变，重试会复用原密钥并跳过已有公钥。
5. 在「主机 → ••• → 登录凭据」查看已启用的公钥指纹。选「改用原方式」可切回密码或私钥文件，保留本机密钥。

**请保留备用登录方式。** 清除凭据、忘记主机指纹、卸载应用或更改账号和认证方式都可能删除本机私钥。远端公钥会保留，撤销授权需另行从主机移除对应条目。

### 原生版验证范围

Android 15 x86_64 KVM 模拟器通过主机表单、无效端口校验、中文分段字节和 ANSI 光标测试。
使用临时 Linux x86_64 测试账号，经密码、指纹和部署确认后进入终端。断开连接、关闭页面，等待任务完成。
重开页面，重新认证，验证完成提示、继续输入和原 Shell PID。测试使用隔离回环 SSH 服务。

测试还覆盖 Keystore 加密读写、绑定错误、清除后的迟到写入、主动切断 SSH、自动接回和停止重试。
持续输出测试每秒约 300 行，持续 120 秒，随后核对命令只执行一次、原进程仍在。此前的 0.4.0 APK 在模拟器飞行模式下验证任务离线完成，恢复网络后自动接回。
测试使用隔离的回环服务，没有测量公网延迟或真机能耗。

只绘制当前终端。按内存给每个在线会话分配 2,000 到 10,000 行终端缓冲（含可见行），退出离线终端时释放缓存。
重连依赖服务端屏幕快照，无法保证恢复全部历史输出。手机端不向文件写入历史输出。
远端剪贴板控制序列不会触发本地复制或粘贴。

## 原生模式与电脑共享终端

1. 点主机时，客户端先检查远端的 `~/.robotou/bin/robotou` 和 PATH。可用时直接使用，已有版本不会被覆盖。
2. 默认在 SSH 认证成功后自动安装缺失的服务端，然后进入 robotou 会话。关闭自动安装后，缺少服务端时会先询问。取消不会创建安装目录。
3. 在同一个远端账号上有会话时，选择已有名称即可共享输入输出，也可以选择新建。电脑和手机上的输入都会影响同一个任务。
4. 在电脑端也可通过 `robotou server list` 查看会话名，在同一主机用 `robotou server attach 名称` 打开。电脑命令会在没有对应会话时新建。
5. 手机上的会话记录按完整名称接回。若远端会话已结束，手机会提示，不自动开新 Shell 或重发历史命令。

新装支持 Linux x86_64 和 ARM64，使用应用内 v0.8.1 静态发行包。需要远端提供兼容 POSIX 的 Shell、tar、sha256sum、mktemp 和支持 -T 的 ln。
安装在登录用户目录，使用 SSH 传输，校验归档后才解包和检查服务端状态，无需 sudo 或远端联网。其他主机可选普通 SSH。
原有 robotou 主机也默认启用自动安装。原有 tmux 和普通 SSH 主机保留原模式。接回已有会话时不会重新安装。

## 断线后继续任务

| 操作 | 结果 |
| --- | --- |
| 点已保存的主机 | 原生模式下可以新建终端或选择当前用户的远端会话 |
| 点会话记录 | 在线时切换，离线时重新认证并接回原会话 |
| 终端左上角返回 | 回到主机列表，连接保持打开 |
| 更多 → 断开连接 | 关闭手机 SSH 连接。使用 robotou 或 tmux 时远端会话继续运行 |
| 更多 → 移除记录 | 仅移除手机记录。先记下菜单里的完整会话名，以便从其他终端手动接回 |
| 执行 exit | 退出当前 Shell。原生会话在 Shell 结束后释放 |

手机保存主机配置、信任的指纹和保留会话标识，按需加密保存登录凭据。不保存终端输出或待重发的输入。
重连时点「接回会话」，按提示重新认证。客户端只接回原会话，找不到时会提示，不自动创建或重放命令。

可在编辑主机时切换普通 SSH。普通连接中断可能结束任务。远端重启、管理员清理进程、tmux 配置为断开即销毁等情况也会结束保留会话。
断线瞬间提交的命令是否已执行，需要接回后检查。

## 操作

| 场景 | 操作 |
| --- | --- |
| 主机列表 | n 添加，Ctrl+F 或 Alt+N 搜索，聚焦主机后 Enter 打开、F2 编辑、Delete 确认删除 |
| 表单 | Tab 和 Shift+Tab 切换字段，Ctrl+S 保存，Esc 取消 |
| 会话列表 | F2 重命名，Enter 打开，Alt+A 显示操作菜单 |
| 远程文件 | n 新建目录，Enter 打开，F5 刷新，F2 重命名，Delete 确认删除，Esc 关闭 |
| 会话 | 顶栏「会话」切换，双指缩放字号。底部有一行数字，Tab 所在区域可横向滚动，常用键包括 `.`、`/`、`-` 和 `:` |
| 对话 | 下拉查看更早的消息。PgUp / PgDn 发送给远端，「••• → 对话滚动」可换模式 |
| 方向键 | 在四向图标上向上下左右拖动，拖得越远移动越多。轻点打开单步方向选择，取消不发送 |
| 组合键 | Ctrl 和 Shift 各对下一键生效，再点取消。Shift 可输入大写字母、切换数字行符号，或与 Tab、方向键组合 |
| 终端 | Esc 发给远端。长按或 Ctrl+Shift+C 进入文本选择，Ctrl+Shift+V 预览粘贴 |
| 截屏 | 主机列表和终端支持系统截屏。密码和私钥口令弹窗保留截屏保护。分享前请检查终端输出是否包含敏感信息 |
| 全局 | Alt+A 操作，Alt+K 快捷键与帮助，Android 返回键逐层返回 |

## 开发与验证

在 android 目录运行。需要 JDK 17、Android SDK 35、Build Tools 35.0.0、Python 3。
Gradle Wrapper 会校验 Gradle 8.13 的下载摘要。Linux x64 原生回环测试需要 /usr/bin/script。兼容模式测试还需要 /usr/bin/tmux。

原生版单独构建，不需要 Node.js 和 npm。准备脚本下载并校验固定版本的终端源文件和 Linux 服务端归档。

```sh
python3 prepare-native.py
./gradlew :native:assembleDebug :native:lintDebug :native:assembleDebugAndroidTest
adb install -r native/build/outputs/apk/debug/native-debug.apk
# 以下仪器测试在 API 29 以上的独立测试模拟器中使用
adb install -r -t native/build/outputs/apk/androidTest/debug/native-debug-androidTest.apk
adb shell am instrument -w io.github.robotou.ssh.nativeui.test/io.github.robotou.ssh.NativeSmoke
```

上面的调试构建使用本机调试签名。构建未签名的发布 APK 可运行 `./gradlew :native:assembleRelease :native:lintRelease`。
发布签名由维护者在仓库外完成。请勿将签名文件或密码写入项目。

默认仪器测试检查启动、Keystore、表单校验、取消、组合键、拖动和终端解析。以下命令在 Linux x86_64 上启动临时回环 SSH，使用独立测试模拟器。
请将测试模拟器序列号替换成 `adb devices` 显示的值。测试会在模拟器内留下临时主机记录。不要用于日常设备。

```sh
ROBOTOU_TEST_AVD=emulator-5582 ./gradlew :native:testDebugUnitTest --tests '*DeviceLoopTest*' --rerun-tasks
```


下列命令构建旧版 WebView 客户端并测试共用 SSH 连接层。需另装 Node.js 和 npm。

```sh
python3 prepare-servers.py
npm ci --ignore-scripts
./gradlew :app:assembleDebug :app:testDebugUnitTest :app:lintDebug
# 将 CHROME 指向已有的 Chromium 或 Chrome 可执行文件
CHROME=/usr/bin/chromium npm test
```

输出为 `app/build/outputs/apk/debug/app-debug.apk`。安装到已授权的测试设备可以使用
`adb install -r app/build/outputs/apk/debug/app-debug.apk`。

| 测试 | 覆盖 |
| --- | --- |
| DeviceLoopTest | 自动安装进入 robotou、关闭后手动确认、窄屏辅助键、取消和重试公钥安装、密钥重新登录、自动接回、清除凭据和持续输出 |
| DeviceIdentityTest | 保留已有授权、跳过带限制的相同公钥、拒绝符号链接 |
| NativeSessionTest | 原生安装取消、错误校验和、实际部署、共享终端、离线写入、接回后显示完成提示、原进程与会话消失 |
| ResumeTest | 仅监听回环地址的临时 SSH 服务。密码登录，断开传输，离线任务写入结果，私钥接回，核对 PID 和环境变量 |
| ResumeTest | 原会话消失与指纹不符时不得创建新会话。缺少 tmux 或 script 时该测试跳过 |
| SshConnectionTest | 主机、端口和会话标识校验，接回指令不能新建会话 |
| mobile.test.mjs | Chromium 加载本地页面并模拟 Android 消息端口，验证中英文、表单、触屏、横竖屏、多会话与重启恢复 |

真机复验时，先在测试主机的保留会话执行以下命令。看到 PID 后开启飞行模式，关闭应用，至少等 30 秒再联网。
从原会话记录接回，检查完成时间和 PID，再执行 `echo $$` 核对。

```sh
echo "PID=$$"; sleep 30; echo "finished PID=$$"; date
```

## 范围与依赖

两版共用 JSch 和 Bouncy Castle。原生版使用 [Termux v0.118.3](https://github.com/termux/termux-app/tree/v0.118.3) 的 Java 终端解析和 Canvas 绘制代码。
不需要在手机安装 Termux。未打包 Termux 本地 Shell、JNI 和进程管理代码。依赖说明和许可见 APK assets。
旧版使用 WebView 和本地 xterm.js。在同一仿真环境中，系统 WebView 124 和 133 均出现过崩溃。
主机指纹按地址和端口保存。密码、私钥和口令由 Android 原生界面处理。最多同时连接 8 个会话。

首版不包含 SFTP、端口转发、插件、Git、Agent、编辑器和 LSP。通过同一个远端用户的 robotou 服务端共享终端，手机本地主机资料独立保存。
参考 WebSSH 的[多会话导航](https://webssh.net/documentation/help/howtos/launching-multiple-terminals/)
和[手机辅助键](https://webssh.net/documentation/guides/free-ssh-client-for-iphone/)。
