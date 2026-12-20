# robotou Android · 0.4.0 原生预发布版

Android 9 及以上。原生版使用 Android Views 和 Canvas，无需 WebView。手机通过 SSH 直接连接主机。默认使用 robotou 原生会话，不依赖 tmux。

下载 [android-v0.4.0](https://github.com/12Tall/robotou/releases/tag/android-v0.4.0) 的 `robotou-android-0.4.0.apk`，安装后打开 **robotou Native**。
包名为 `io.github.robotou.ssh.nativeui`。旧版 WebView 客户端使用不同包名，可以同时安装。

## 从原生调试版迁移

本次为首次使用长期签名的预发布。此前的 0.3.0、0.4.0 原生调试版签名不同，不能直接覆盖。
卸载会清除手机上的主机记录、信任的指纹、登录凭据和会话快捷方式。请先确认能重新登录，另存必要的主机信息，保留原始私钥。
记录远端会话名，断开保留会话，避免执行 `exit`。先处理普通 SSH 中尚未完成的任务。
卸载原生调试版后再安装本包。重新添加相同主机和账号，核对指纹后选择仍在运行的 robotou 会话。
旧版 tmux 会话可以在同一远端登录账号中手动接回。

## 第一次连接

1. 安装 APK，打开「添加主机」，填写地址、用户名和端口。默认端口为 22。IPv6 地址不用加方括号。
2. 选择密码或私钥文件。默认只保存主机配置，每次连接时输入密码或选择私钥。加密私钥需要输入口令。
3. 「终端模式」默认选 robotou。也可选择 tmux 或普通 SSH。
4. 保存后点主机。第一次连接先向管理员核对 SHA256 主机指纹。指纹变化会阻止连接。
5. 如果管理员确认更换了主机密钥，在主机行的更多菜单里忘记旧指纹。重新连接时再核对新指纹。

这是预发布版本，请先用测试主机验证。尚未在 Android 真机上验证软键盘、文件选择器和网络切换。

## 自动接回与登录凭据

1. 在「编辑主机」里开启「断线自动接回」。默认开启，但不勾选保存凭据就不会自动登录。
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

### 原生版验证范围

Android 15 x86_64 KVM 模拟器通过主机表单、无效端口校验、中文分段字节和 ANSI 光标测试。
使用临时 Linux x86_64 测试账号，经密码、指纹和部署确认后进入终端。断开连接、关闭页面，等待任务完成。
重开页面，重新认证，验证完成提示、继续输入和原 Shell PID。测试使用隔离回环 SSH 服务。

测试还覆盖 Keystore 加密读写、绑定错误、清除后的迟到写入、主动切断 SSH、自动接回和停止重试。
持续输出测试每秒约 300 行，持续 120 秒，随后核对命令只执行一次、原进程仍在。最终 APK 在模拟器飞行模式下验证任务离线完成，恢复网络后自动接回。
测试使用隔离的回环服务，没有测量公网延迟或真机能耗。

只绘制当前终端。在线会话各自保留最多 1000 行的终端缓冲，退出离线终端时释放缓存。
重连依赖服务端屏幕快照，无法保证恢复全部历史输出。手机端不向文件写入历史输出。
远端剪贴板控制序列不会触发本地复制或粘贴。

## 原生模式与电脑共享终端

1. 点主机时，客户端先检查远端的 `~/.robotou/bin/robotou` 和 PATH。可用时直接使用，已有版本不会被覆盖。
2. 若缺少服务端，手机会显示用户、地址、架构和安装位置。点击「安装并连接」才会传输，取消不会创建安装目录。
3. 在同一个远端账号上有会话时，选择已有名称即可共享输入输出，也可以选择新建。电脑和手机上的输入都会影响同一个任务。
4. 在电脑端也可通过 `robotou server list` 查看会话名，在同一主机用 `robotou server attach 名称` 打开。电脑命令会在没有对应会话时新建。
5. 手机上的会话记录按完整名称接回。若远端会话已结束，手机会提示，不自动开新 Shell 或重发历史命令。

新装支持 Linux x86_64 和 ARM64，使用应用内 v0.8.1 静态发行包。需要远端提供兼容 POSIX 的 Shell、tar、sha256sum、mktemp 和支持 -T 的 ln。
安装在登录用户目录，使用 SSH 传输，校验归档后才解包和检查服务端状态，无需 sudo 或远端联网。其他主机可选普通 SSH。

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
| 会话 | 顶栏「会话」切换，双指缩放字号，底部辅助键栏可以横向滚动 |
| 终端 | 点 Ctrl 再点字母，Esc 发给远端。长按或 Ctrl+Shift+C 进入文本选择，Ctrl+Shift+V 预览粘贴 |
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

默认仪器测试检查启动、Keystore、表单校验、取消和终端解析。以下命令在 Linux x86_64 上启动临时回环 SSH，使用独立测试模拟器。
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
| DeviceLoopTest | 手动登录、保存凭据后自动接回、停止重试、清除凭据和持续输出。核对 PID，检查任务仅启动一次 |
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
