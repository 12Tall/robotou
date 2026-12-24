# 桌面版完整实施方案

[布局原型](workspace-ux.html) · [设计决策与内存预算](workspace-ux.md) · [会话原型](session-windows.html)

本方案纳入新增的内置 Terminal、Kitty 图形、菜单栏、会话管理和插件要求。下表是目标与验收方式。原型和平台实测分开记录。

## Linux 验收目标

按用户要求，云盘和 USB 映射的开发与验收暂停，保留已有实现和测试记录。设置及其他插件继续推进。

以 2026 年 12 月 22 日桌面重构前的工作区为功能基准，以当天确认的桌面方案和后续调整为体验目标。每轮提供实际窗口预览，分别核对画面和操作结果。
先做 Linux。关闭窗口默认收进托盘，显式退出保留保存检查。内置终端支持 Kitty 直接传输。早期原型中的模拟控制项不计入产品功能。

| 场景 | 预期效果 | 当前证据与缺口 |
|---|---|---|
| 工作区 | 字符网格对齐，图标清晰，主区保留焦点，窄窗有返回路径 | [原型](workspace-ux.png) · [实际窗口](desktop-image.png)。已测菜单折叠及缩放。布局和视觉层次仍需逐项对照 |
| ├─ 文件 → 图片 → Agent | 原图与适配可切换，拖入只改草稿，重复引用只留一条，缩窄再恢复仍可移除 | X11 已测[草稿图片](desktop-agent-image-draft.png)和未保存版本选择。SSH 副本用模拟主机验证 |
| ├─ Agent → Git | 查看主机、路径和差异，可批准或拒绝。差异可引用，分支和合并线可辨 | X11 已测[本地审批](desktop-agent.png)、[差异引用](desktop-agent-diff-draft.png)和[分支图](desktop-git.png)。真实服务待验 |
| ├─ 终端和会话 | Kitty 图片随所属终端显示，切换项目不串输入，托盘恢复后任务保留 | [终端实测](desktop-workspace.png)。已测 PTY 及会话恢复，仍需验证多主机切换 |
| ├─ 邮件和文档 | 文本与独立窗口保留，按需打开工作区预览，缩窄后可翻页 | [正文](desktop-mail-body.png) · [添加邮箱](desktop-mail-setup.png) · [HTML](desktop-html.png) · [PDF](desktop-pdf.png)。真实邮箱仍待验收 |
| ├─ 日历和待办 | 目标日历可见，能确认同步结果。独立月历显示农历、节日和今日日程 | [工作区月历](desktop-planner-month.png) · [待办](desktop-planner-list.png) · [桌面月历](desktop-wallpaper.png)。真实 Outlook 写入和回读待验 |
| ├─ 数据库 | 键盘焦点可辨，窄窗保留可读列，查询失败后能修正重试 | X11 已测 [查询结果](desktop-sql.png) · [窄窗](desktop-sql-compact.png) · [错误定位](desktop-sql-error.png) |
| ├─ 两步验证 | 创建步骤清楚，空库可直接操作，锁定后隐藏内容 | X11 临时空库已测 [空库](desktop-otp.png) · [窄窗锁屏](desktop-otp-locked.png) |
| └─ 其他插件 | 设置和扩展的状态与下一步清楚可见 | 已有部分样例和逻辑测试。需逐项验证真实窗口的正常、空白、失败和恢复路径 |

每项应分别记录实测平台、画面或测试、未验证路径。缺证据的环节保持待验收。[旧功能回归](#重构前后功能对照)单独检查。

### Linux 后续验收顺序建议

| 顺序 | 用户操作 | 验收条件 |
|---|---|---|
| 1 | 将未保存文件或 SSH 图片交给 Agent，再查看 Git 差异 | 标明主机、路径和内容来源。拒绝后文件不变，批准后差异与操作一致 |
| 2 | 向指定 Outlook 日历写入日程，刷新后再核对 | 从服务端回读目标日历、时区和时间，重试后同一日程只有一条。真实测试需使用获准的测试账户 |
| 3 | 在不同主机的终端之间切换，断线后再连接 | 输入、图片和会话名称始终对应当前主机。手动指定出口掉线时保持限制 |
| 4 | 在 Wayland 真机跨屏拖动、输入中文、反复开关预览并收进托盘 | 核对候选位置、缩放和焦点，记录空闲、预览峰值与关闭后的内存 |

## 运行截图

以下截图来自实际 Linux X11 窗口的工作区区域，使用本地示例数据。顶部的离线原型用于对照设计意图。

### SSH 工作区连接

同一工作区连续启动三次，底部状态栏显示服务端报告的地址族。打开[首次登录](desktop-ssh-first.png)、[优先 IPv6](desktop-ssh-ipv6.png)和[回退 IPv4](desktop-ssh-fallback.png)查看实际窗口。

`desktop_ssh_ipv6.py` 使用本地模拟 SSH 和独立的 robotou 服务端，检查启动顺序与工作区文件。真实公网连通性和路由切换仍需在双栈环境验收。

Linux 版通过「会话 → 连接中心 → 高级网络设置」查看远端地址和[网卡列表](desktop-connections-edit.png)。
默认走系统路由，在原 SSH 目标的可信地址范围内比较 TCP 建连耗时。每 5 分钟检测一次，连续 3 次快至少 30% 且节省至少 20 毫秒才提示。

新版 Unix 服务端在收到客户端请求时枚举本机地址。客户端每分钟随工作区指标请求携带上次地址表的版本，只有地址表变化时才返回列表。

选中网卡后，客户端用 `SO_BINDTODEVICE` 绑定 TCP 套接字，经 `ProxyUseFdpass` 交给系统 OpenSSH。原入口回退也受相同限制。DNS 仍由系统解析。

负载按当前客户端持锁的工作区连接计数。每条连接加 100 毫秒，每次近期失败加 4000 毫秒。再加近期建连耗时的加权平均值，得分低的网卡优先。记录十分钟后过期。

`ssh_route.py` 通过本机回环和系统 OpenSSH 验证无可用网卡时拒绝连接，以及首选失败后在已选范围内重试。未使用真实 VPN 账号或外部服务器。

### Linux 连接中心

从「会话 → 连接中心」打开[多工作区列表](desktop-connections.png)或[窄窗视图](desktop-connections-compact.png)。
圆点标记当前工作区，浅色行标记选中项。按 Enter 才切换会话。

选中 SSH 工作区按 A 打开高级网络设置，按 E 编辑[项目出口](desktop-connections-edit.png)，按 G 编辑全局出口。
[保存后的预览](desktop-connections-saved.png)同时列出当前线路和下次连接策略。清空项目选择后继承全局设置。
按 R 切换到目标会话，核对[重连提示](desktop-connections-confirm.png)后决定是否中断当前连接。

工作区按 SSH 目标或配置名称及远端目录识别。绝对路径和用户主目录相对路径共同保存。设置文件加锁并原子替换，读取失败会停止登录。
往返时间复用主机监控。网卡表中的建连耗时和失败次数来自目标地址和端口的近期记录。列表本身不发起网络探测。

`desktop_connections.py` 在临时模拟主机上测试选路、取消、重连和会话切换。截图中的接口与延迟用于演示。
`desktop_ssh_ipv6.py` 在回环上另用系统 OpenSSH 测试项目设置优先级。

### 工作区 Agent、备忘录和同步中心

| 功能 | 交互与实现 |
| --- | --- |
| [逐次确认](desktop-personal-review.png) | 标题、日期和记录 ID 可自动查询。正文和变更逐项核对，批准前重新检查记录版本、邮件和收件人。 |
| ├─ 邮件 | AgentMailbox 只开放当前列表、已打开邮件和发件箱。确认后复用原有发件队列及撤销时间。 |
| └─ 日历与待办 | 使用插件原有保存和完成逻辑。日历目标和本地日程在同一个事务中保存。 |
| [文件选择](desktop-picker-files.png) | 路径补全和表单共用候选行、选中颜色和路径详情。绘制时只读候选数据，保留原始值。 |
| ├─ [跨目录多选](desktop-picker-multi.png) | 勾选记录按路径保留。切换目录或筛选后显示隐藏数量，[窄窗](desktop-picker-multi-compact.png)保留计数。 |
| │　├─ [已选清单](desktop-picker-review.png) | F6 查看全部路径。[窄窗](desktop-picker-review-compact.png)合并文件名和目录。Delete 移出，Ctrl+Z 按原顺序恢复，Esc 返回。 |
| │　├─ [加入 Agent 草稿](desktop-picker-agent.png) | 清单中按 a 追加全部文件，保留输入。草稿中按 F6 或 Shift+F6 [翻页](desktop-picker-agent-next.png)。按 Enter 才发送。 |
| │　└─ 批量打开 | 本机使用现有文件打开逻辑，SSH 复用批量获取和标签排序。已选中的高亮文件优先激活。 |
| ├─ [目录选择](desktop-picker-folders.png) | 标出本机或 SSH。Alt+↑ 返回上级，选中后 Enter 进入，Ctrl+Enter 打开为工作区。 |
| └─ [窄窗](desktop-picker-compact.png) | 少于 72 列时，底边显示路径。长路径保留前缀和文件名末尾。 |
| [Markdown 备忘录](desktop-memo.png) | 本地 SQLite 保存 Markdown 原文，按版本拒绝过期写入。图形窗口按需启动，终端可编辑源码。 |
| ├─ [分栏浏览](desktop-memo-list.png) | 面板宽度达到 72 列时分栏。[窄窗](desktop-memo-compact.png)按空格预览，Esc 返回。与 Markdown 文件共用样式和分页，支持整篇备忘录。 |
| ├─ [Agent 草稿](desktop-memo-agent.png) | 从操作菜单将含编号的总结请求追加到当前草稿。按 Enter 才发送，读取正文仍须单独同意。 |
| ├─ [源码视图](desktop-memo-source.png) | Ctrl+M 切换，Ctrl+S 保存。可视编辑器使用 Tiptap，公式由 KaTeX 输出 MathML。 |
| └─ 离线构建 | 在 `crates/robotou/src/memo/editor` 执行 `npm ci --ignore-scripts` 和 `node build.mjs`，Rust 嵌入压缩包。 |
| [同步中心](desktop-sync.png) · [窄窗](desktop-sync-compact.png) | F5 仅请求当前模块。日历区分仅本地、待上传、上传待确认、待处理和已确认的日程。 |
| [待办同步](desktop-sync-todo.png) · [窄窗](desktop-sync-todo-compact.png) | 仅统计主任务。分为尚未上传、上传待确认、本地或暂停、已关联。关联后仍可能有待上传的修改。 |

### 邮件及其他工作区视图

![收件箱、HTML 正文与邮件助手](desktop-mail-body.png)

宽窗读信时，空的邮件代理只占一行。点击底栏或按 Ctrl+J [展开邮件代理](desktop-mail-body-agent.png)。已有输入、对话、草稿或待审批操作时保持展开。Ctrl+G 可手动隐藏和恢复。

窄窗可点击[邮件列表](desktop-mail-body-compact-list.png)、[阅读器](desktop-mail-body-compact.png)和[邮件代理](desktop-mail-body-compact-agent.png)切换，也可按 F6。返回正文保留滚动位置。

[工作区预览](desktop-mail-body-tab.png) · [单封](desktop-mail-list-menu.png) · [多选](desktop-mail-batch-menu.png) · [正文菜单](desktop-mail-body-menu.png) · [更多操作](desktop-mail-list-more.png)

[正文二级菜单](desktop-mail-reader-more.png) · [窄窗二级菜单](desktop-mail-compact-more.png) · [窄窗正文](desktop-mail-body-compact.png) · [页尾](desktop-mail-body-end.png) · [文本视图](desktop-mail-body-text.png) · [渲染失败](desktop-mail-body-fallback.png)

阅读区和独立标签使用同一套静态渲染器。系统 WebView 可显示表格和邮件自带的图片。正文区禁用脚本和远程图片。按 h 或点击正文上方按钮切换文本，按 o 或右键在工作区打开预览。

登录授权或点击邮件中的 HTTP、HTTPS 链接时才打开系统浏览器。已移除独立网页邮箱和正文的本地 HTTP 服务。终端保留纯文本阅读，列表中的 O 仍打开离线邮件。

滚动时复用页面像素，切到文本或离开阅读区后释放快照。渲染失败或展开后超过 16 MiB 时保留文本。阅读区仅允许打开 HTTP 和 HTTPS 链接，表单不可提交。

`desktop_mail.py` 使用回环 IMAP 和临时保险库。测试检查内嵌图片和表格的像素，确认未请求外部图片，并在渲染器不可用时检查文本回退。

![月历与当天的日程、待办及同步状态](desktop-planner-month.png)

[窄窗月历](desktop-planner-compact.png) · [任务列表](desktop-planner-list.png) · [完成后](desktop-planner-done.png)

月历宽窗在右侧分行显示时间和标题。窄窗在下方保留日程空间，按当月最忙的一天估算行数。切换日期时，日期格保持原位。

日历和待办同时启用时共用日历入口。在视图栏切换两者，原有命令、存储和同步设置保留。弹窗和面板加粗标题，警告保留提示色，屏下窗口不变。

点击日历详情或待办列表中的方框可完成任务，在「已完成」里再点可重开。按空格或点方框左侧进入批选。批选期间，点击方框只改变选中项。

[空邮箱](desktop-mail-empty.png) · [窄窗修复前](desktop-mail-before.png) · [添加账户](desktop-mail-setup.png) · [定位错误](desktop-mail-invalid.png)

`desktop_personal.py` 在 X11 临时配置里创建本地数据。它测试选日与取消、任务完成及重开、切换邮箱登录方式、无效地址与取消。未向外部服务提交账户。

![OTP 空库的四项操作](desktop-otp.png)

[调整前](desktop-otp-before.png) · [创建](desktop-otp-create.png) · [确认与后退](desktop-otp-confirm.png) · [窄窗锁定](desktop-otp-locked.png)

`desktop_otp.py` 在私有显示器中使用临时目录，关闭系统口令记忆。验证长度提示、重复回车、取消后未建库、键鼠空库操作和锁定后重新打开。全程没有导入账号或读取个人保险库。

![数据库工作区与六列查询结果](desktop-sql.png)

[900 × 594 调整前](desktop-sql-before.png) · [同尺寸调整后](desktop-sql-compact.png) · [查询失败](desktop-sql-error.png) · [无匹配行](desktop-sql-empty.png) · [按 ID 降序](desktop-sql-sort.png)

在左侧连接数据库后按 Enter 打开控制台。高亮标签显示键盘焦点。焦点标签里的每个汉字占用两个同底色的字符格。

查询结果按表头和最多 24 行样本估算列宽，采样总数不超过 256 个单元格。手动调整优先。

`desktop_sql.py` 用临时 SQLite 库执行查询，在窄窗中分别用方向键和鼠标选中单元格，核对系统剪贴板。

随后修复错误查询，拖动列宽，取消可写模式并尝试更新。再进入数据视图，用键盘和鼠标切换排序并核对首行值，最后逐字节检查原文件。

![智能体在写入前显示本机路径、增删行数和差异](desktop-agent.png)

[窄窗审批](desktop-agent-compact.png) · [过期审批](desktop-agent-stale.png) · [重新批准](desktop-agent-applied.png) · [Git 差异](desktop-agent-diff.png)

`desktop_review.py` 使用本机模拟服务提出同一项修改。第一次按 Esc 拒绝，第二次手动修改文件后按 Enter，第三次重新审查并点击批准。在 Git 更改列表双击文件可查看全部差异。

审批卡按当前编辑器内容预览。文件在等待期间发生变化时，旧审批失败并要求重新审查。提供「全部批准」的工具可在本对话中持续授权，SSH 工作区的文件写入仅限本次。

![图片预览、智能体草稿与 Git 合并历史同屏](desktop-git.png)

[本次调整前](desktop-git-before.png) · [900 × 594 窄窗](desktop-git-compact.png) · [打开终端](desktop-git-terminal.png)

样例在临时仓库为已有提交设置分支和标签。图片拖入后只加入草稿，未请求模型。日志中的版本号来自历史提交。

![在 HTML 预览下方运行 Kitty 图片命令，右侧是拖入文件后的智能体草稿](desktop-workspace.png)

| 预览标签和会话菜单 | 月历与选中日期 |
|---|---|
| [![会话菜单](desktop-menu.png)](desktop-menu.png) | [![月历](desktop-calendar.png)](desktop-calendar.png) |

| 图片标签与 Agent 引用 | 窄窗口中的 PDF |
|---|---|
| [![图片与文件树、智能体并排](desktop-image.png)](desktop-image.png) | [![PDF 和紧凑工具栏](desktop-narrow.png)](desktop-narrow.png) |

[查看独立桌面月历](desktop-wallpaper.png) · [查看 HTML 正文](desktop-html.png) · [查看 PDF 第 2 页](desktop-pdf.png)

## 当前开发计划

| 项目 | 进展 | 验收范围 |
|---|---|---|
| DESKTOP-1666 | 开发中 | 桌面默认入口、图形交互、无图形环境回退与跨平台验收 |
| ├─ BASE | 已在 X11 验证 | 原生窗口、会话菜单、插件、内置终端、退出与 TUI 回退 |
| ├─ IMAGE | 已在 X11 验证 | 图片与文件、Agent 同屏，重复打开保持缩放，复用已有远端读取许可 |
| ├─ READ | 已在 X11 验证 | 键鼠翻页、紧凑布局、文档共享像素和锁定清理 |
| ├─ DESKTOP-1670 | 已在 X11 验证 | 图片与文档回收、预览进程内存和页面像素对照 |
| ├─ DESKTOP-1672 | 已在 X11 验证 | 托盘常驻、单例恢复与显式退出 |
| ├─ CALENDAR-1678 | 已在 X11 和 Sway 验证 | 独立桌面月历、点击穿透、今天的日程和后台刷新 |
| ├─ CALENDAR-1682 | 已在 X11 和 Sway 验证 | 农历、节日与节气，日程单独标记 |
| ├─ CALENDAR-1685 | 已在 X11 和 Sway 验证 | 小屏适配、任务栏避让、缩放往返与日历刷新 |
| ├─ DESKTOP-1688 | 已在 X11 和 Sway 验证 | 输入法预编辑、选区、候选框定位与取消 |
| ├─ PARITY-1691 | [本地功能对照](#重构前后功能对照) | 旧命令与菜单、键盘、横向滚动、跨界面会话和托盘恢复 |
| ├─ LINUX-1695 | 已在 X11 和 Sway 验证 | 安装、桌面入口、应用标识、双向剪贴板与单例唤回 |
| ├─ LINUX-FLOW-1701 | 部分已测 | 本地与模拟 SSH 流程见下。真实远端和混合修改来源待验收 |
| │　├─ LINUX-GIT-1704 | X11 已测 | 分支分色、HEAD、图片与草稿同屏、提交详情返回后保留选择、拖动与键盘调高、切换终端后恢复高度 |
| │　├─ LINUX-REVIEW-1707 | X11 已测 | 首个对话的默认模型、拒绝、文件变动后停止写入、重试批准和打开 Git 差异 |
| │　├─ LINUX-IPV6-1742 | X11 模拟 SSH | 首次保留原入口、重启优先 IPv6、网络失败回到原入口。真实双栈主机待验 |
| │　├─ LINUX-ROUTE-1746 | Linux X11 和 OpenSSH 回环 | 单选、多选、取消、保存和出口限制。真实多线路切换待验 |
| │　├─ LINUX-CENTER-1752 | Linux X11 和本机回环 | 会话切换、按工作区选路、全局继承与手动重连。真实多主机待验 |
| │　├─ LINUX-REFERENCES-1773 | X11、模拟 SSH 和回环模型 | 草稿图片缩放、已同步副本、断线失效、差异整页或选区引用 |
| │　├─ LINUX-BATCH-1775 | X11 和回环模型 | 同轮独立本地文件逐项查看、勾选、确认、处理过期修改和单文件撤销 |
| │　├─ LINUX-SSH-REVIEW-1777 | X11、模拟 SSH 和回环模型 | 原文读取、完整差异、二次校验、新建防覆盖及过期处理 |
| │　├─ LINUX-COMMAND-1779 | X11、模拟 SSH 和回环模型 | 命令审批、拒绝、超时与操作历史 |
| │　├─ LINUX-HISTORY-1781 | X11 和回环模型 | 本地文件多选、核对、撤销、重做与冲突跳过 |
| │　└─ LINUX-HISTORY-1791 | Linux、模拟 SSH 和 SQLite | 远端撤销重做、日历冲突复核、待办操作反馈 |
| ├─ LINUX-PLUGINS-1701 | 部分已测 | 逐个插件检查界面、操作结果、失败提示与恢复 |
| │　├─ LINUX-SQL-1710 | X11 已测 | SQLite 连接、查询、键鼠复制与排序、拖动列宽、宽窄切换、空结果、失败重试及取消可写模式 |
| │　├─ LINUX-OTP-1714 | X11 已测 | 新建、确认、空库导航、手动锁定、窄窗重新解锁。实际账号、扫码与系统凭据库待单独验收 |
| │　├─ LINUX-DAY-1725 | X11 本地数据 | 邮箱账户引导、窄窗表单、月历和当天日程、任务列表及完成状态 |
| │　├─ LINUX-BODY-1728 | X11 模拟邮箱 | 正文排版、内嵌图片、文本切换、滚动、窄窗和渲染失败 |
| │　├─ LINUX-REFLOW-1787 | Linux 邮件与文档预览 | 首次渲染、合并拖动时的尺寸变化、复用小幅画面、锁定与失败清理 |
| │　├─ LINUX-INSIDE-1730 | X11 模拟邮箱 | 校验工作区预览、移除 W、拦截并检查系统浏览器调用 |
| │　├─ LINUX-RENAME-1736 | 本地 PTY | 终端显示名按目录和原始 ID 保存，验证重启、清空和显式关闭 |
| │　├─ LINUX-MAIL-MENU-1737 | X11 模拟邮箱 | 列表单封、多选、正文、鼠标返回、键盘和窄窗取消 |
| │　├─ LINUX-READER-1740 | X11 模拟邮箱 | 宽窗折叠与展开、窄窗标签、焦点提示、切换后返回页尾 |
| │　├─ LINUX-SYNC-1754 | 临时配置和模拟任务 | 单模块同步、授权提示、上传状态及重复请求 |
| │　├─ LINUX-SYNC-1785 | 本地 SQLite 和模拟任务 | 按需读取日历计数、共享历史、窄窗结果、键鼠重复触发与过期结果处理 |
| │　├─ LINUX-STATUS-1789 | SQLite、模拟 Graph 和 SSH | 本地日程、待办上传状态、快速切换以及更换 SSH 连接后审批失效 |
| │　├─ LINUX-AGENT-1755 | X11 回环模拟模型 | 标题查询、正文拒绝与批准、日程及待办写入。模拟邮箱发件队列和撤销 |
| │　├─ LINUX-MEMO-1758 | X11 和 SQLite | 中文、Markdown、行内和独立公式、源码切换、冲突保护 |
| │　├─ LINUX-MEMO-1761 | X11、SQLite 和回环模拟模型 | 分栏、窄窗、滚动、草稿保留、按编号请求和拒绝读取 |
| │　├─ LINUX-PICKER-1762 | X11 临时工作区和模拟远端 | 宽窄窗、中文路径、空格、上级目录和打开后保存 |
| │　├─ LINUX-PICKER-1765 | X11、临时目录和模拟 SSH | 勾选、连选、同名文件、隐藏数量、清空与跨目录批量打开 |
| │　├─ LINUX-PICKER-1767 | X11 和临时目录 | 查看筛选外的已选项、逐项移出、撤销、空清单和返回原筛选 |
| │　├─ LINUX-PICKER-1769 | X11、临时目录和模拟 SSH | 批量加入当前 Agent 草稿、检查同步状态、逐页查看和移出引用。图片只提供元数据 |
| │　└─ LINUX-PICKER-1771 | [版本选择](desktop-picker-versions.png) · [窄窗](desktop-picker-versions-compact.png) | 列出有未保存修改的文件，s 选已保存版本，e 引用编辑器快照。取消返回原清单 |
| └─ PLATFORM | 待验收 | Wayland、Windows、macOS 的输入法、缩放与资源释放，真实 SSH 和 Outlook 同步 |

桌面窗口变窄时，左右侧栏按比例临时缩窄。中间至少保留半窗宽度或 46 列，取较小值。底部终端同样为主视图保留空间。
用文件栏、PDF 和 Agent 同时打开的工作区测试，窗口从 1360 × 820 缩至 670 × 465 再还原，工作区截图与原图逐字节一致。

## 工作区结构

```text
文件  编辑  会话  视图  转到  运行  帮助      DB  邮件  OTP  日历  待办  云盘  设置
● 本机 · 项目 A *     ⇄ SSH · 项目 B     ! 需要处理     ＋
┌ 文件 ─────────┬ 编辑器 / 图片 / 差异 ──────┬ 内置 Agent ───┐
│ 目录与文件类型 │ 当前项目的文档及选区         │ 对话、引用与审批 │
├ Git ──────────┤                              │              │
│ 分支 / 变更    ├ Terminal · shell 1 · + ────┤              │
│ 历史 / 图线    │ PTY 文字、选择与 Kitty 图片   │              │
└───────────────┴──────────────────────────────┴──────────────┘
主机 / 分支 / 诊断 / 后台任务                    光标 / 编码
当前焦点可用的快捷键与操作
```

默认沿用项目保存的布局、面板可见性和插件启用状态。示意图列出所有入口，实际窗口按空间收起。文字位置、选区和点击范围共用字符坐标。

桌面同时显示文件与 Git 时，收起终端可让 Git 横跨文件和编辑区下方，右侧智能体保留全高。左侧和主区合计少于 50 列或工作区不足 16 行时，Git 留在左栏。
拖动 Git 标题行可调高度，双击分隔线复位。终端和 Git 各自记住高度。终端界面的面板布局不变。

## 中文输入

输入法尚未确认的文字带有下划线，选区使用浅蓝底。候选框和光标共用同一个位置。靠近右边缘时预编辑文字向左移，超出整行时跟随光标滚动。
预编辑只覆盖当前画面。取消时恢复原有内容，确认后通过已有的文本输入路径写入。切换工作区、窗口失焦或收起到托盘时清除预编辑。
桌面层按完整字符把系统提供的 UTF-8 字节位置换算为网格列，保留组合音标和连字表情。系统要求隐藏预编辑光标时仍保留候选框定位。

[Sway 实测截图](desktop-ime.png)中，「中文pin」的拼音部分被选中。移动光标时，截图与系统候选框定位的横坐标均依次为 144、162、171 像素。
在 800 像素宽的窗口输入 50 个汉字，光标仍在第 783 像素。取消后回到 108，确认「中文」后移至 144。
X11 实测的 IBus 经 XIM 仅上报预编辑末尾。已验证混合输入的增删、取消和确认。中间位置与反向选区用 Wayland 模拟输入法验证。

## 菜单与会话

| 入口 | 行为 | 验收 |
|---|---|---|
| 七组菜单 | 窗口内菜单统一渲染，复用现有动作和快捷键映射。宽度不足 90 列时折叠 | 禁用项、鼠标、方向键、字母、Enter、Esc 一致 |
| ├─ 会话 Alt+I | 活动项目、打开文件夹、连接主机、切换、最近记录和管理 | 显示本机或 SSH、未保存、任务、断线和告警 |
| ├─ 文件与编辑 | 打开、保存、搜索、编辑命令按当前焦点可用 | 文本框与 shell 保留输入。关闭请求检查未保存修改 |
| ├─ 视图与转到 | 文件、Git、终端和 Agent 面板、定位和历史 | 键位重映射后菜单与提示同步 |
| └─ 运行与帮助 | 构建、运行、快捷键与设置等现有动作 | 无图形界面时仍能用同一命令 |
| 项目会话 | 每个项目保留 App、文档、面板、锁和任务。切换只转移输入焦点 | 切换瞬间不串键、不跨项目发送草稿 |
| ├─ 终端会话 | 同一项目可有多个 PTY 标签，可连接本机和 SSH 主机 | 切换不复用上一会话的图像或输入；区分退出和断开 |
| ├─ Agent 会话 | 对话有自己的模型、文件引用、审批和工具记录 | 拖放只加入当前草稿，审批显示目标，不自动推送 |
| └─ 插件会话 | 复用各模块已有持久化和锁定规则 | 不额外保存解锁信息、屏幕图像或口令 |
| 系统托盘 | 默认关闭窗口释放绘图表面，保留会话和任务。点击图标或再次启动恢复 | 没有托盘时正常退出。Linux 托盘宿主消失时恢复隐藏窗口 |
| 退出 | 文件菜单或托盘的「退出」执行当前项目退出检查，支持取消 | 最后一个项目退出后进程结束。显式常驻终端模式独立 |
| 桌面日历 | 独立、无边框、半透明，右下角留白 12 像素。收起工作区后保留 | 点击穿透，无焦点。设置 `[desktop]` 下的 `calendar_wallpaper = false` 后重启即可关闭 |

## 插件和视图

| 模块 | 图形增强与操作目标 | 保留边界 |
|---|---|---|
| 文件与图片 | 目录、源码、图片、配置、文档用不同轮廓。预览使用原图像素、适配和缩放 | 本机与 SSH 使用现有读取许可、像素和字节上限 |
| Git | 彩色分支图、当前节点双圈、标签和状态字母 | 差异与提交操作独立，字符回退可辨 |
| Agent | 拖放、菜单添加上下文、审核差异、明确拒绝或批准 | 外部 CLI 与内置 Agent 分开。图片先传元信息 |
| Terminal | 原有 PTY、鼠标报告、复制粘贴和标签。直接传输的 Kitty 图片绘制在所属网格 | 首期限定直接数据。不读取控制串指定的文件或共享内存 |
| 数据库 | 数据库图标、SQL 编辑、结果网格、查询状态 | 保留原执行和写入确认逻辑 |
| 邮件 | 信封、未读提示、列表、正文和撰写视图 | 不因图形预览自动请求外部图片 |
| 日历与待办 | 日期、勾选图标、选中日期、日程和同步方向 | 目标日历和同步授权分开，冲突需用户处理 |
| OTP | 锁图标和剩余时间指示 | 锁定时撤掉进度。验证码不写入图标 |
| 夸克网盘 | 云图标和已有文件传输状态 | 不自动登录、下载或挂载 |
| 设置与其他插件 | 设置图标、搜索、键位表。未知扩展保留自己的符号和标题 | 现有插件渲染接口仍有效 |

## 实施顺序及验证

1. 共享事件与绘制。只对普通交互工作区启用桌面入口。服务、协作终端和常驻协议单独保留。
2. 在原生窗口验证网格、缩放、中文输入法、选区和点击位置。检查无图形环境与强制 TUI。
3. 检查插件开关、弹层遮挡、窄窗、菜单和会话切换。图标不能遮盖标题、按键或编辑内容。
4. 测试图片、Git、Agent 和终端。终端图片需验证分块、上限、删除、清屏和多标签隔离。Kitty 增强键盘单独评估。
5. Linux X11 与 Wayland、Windows、macOS 分别执行启动、输入、关闭和内存测试。交叉编译不替代真机测试。

按实际能力验收。暂不承诺完整 Kitty 模拟器、桌面窗口跨设备接管、每个系统的原生菜单或所有插件的独立浮动窗口。

## 当前实现和可复现的验收步骤

默认构建启用 `desktop` 和 `mail`。桌面模块使用 winit 创建窗口，softbuffer 提交像素，cosmic-text 绘制字形，tiny-skia 绘制图标与 Git 路径。
窗口和 TUI 共用 Ratatui 布局、命中范围、命令、插件和工作区生命周期。桌面直接读取完整帧，避免双宽字符的增量绘制残影。

| 功能 | 本轮实现 | 验收方法 |
|---|---|---|
| 启动 | 普通交互启动检测图形环境，初始化失败且终端可用时回退 | 用 `ROBOTOU_DISPLAY=gui` 和 `ROBOTOU_DISPLAY=tui` 分别测试 |
| 菜单和会话 | 窗口内菜单、会话列表和现有保存流程 | Alt+I 打开列表，Esc 返回。改动文档后退出，先取消再保存 |
| 文件与 Agent | 拖放文件或右键加入选区。引用存在当前草稿，点击可预览和删除 | 用含空格的路径，重复拖入同一文件只出现一次。修改文件后尝试提交 |
| ├─ SSH | 文件预览复用已有的项目读取许可。Agent 对文件引用只读已有同步副本 | 先打开并同步远端文件，未同步时可改用编辑器选区 |
| └─ 图片 | PNG、JPEG、GIF 首帧可在工作区或原有全屏查看器里打开 | 选择图片后打开预览，F 适应，1 原图。图片引用只发送元信息 |
| Git | 彩色路径、分支和当前节点，文字保留状态 | 在有分叉、合并和多个标签的仓库打开历史，检查滚动与窄窗 |
| 内置终端 | 桌面输入交给现有 PTY。每个终端独立解析 Kitty 的直接数据 | Alt+4 打开终端，运行下方示例。清屏、切换和关闭标签 |
| 插件 | 顶栏与弹窗有像素图标，邮件有未读标识，OTP 有倒计时。日历周末与选中日期分色 | 打开 DB、邮件、OTP、日历、待办和设置。未配置账号时应显示设置路径 |

### 工作区富预览

在文件树选择图片、HTML 或 PDF，或打开 HTML 邮件，右键选择「在工作区预览」。也可用 Alt+A 执行 `file preview_rich "文件名"`。

图片直接在本机绘制，不依赖 Python。F 适应窗口，1 原始像素，滚轮或加减号缩放，拖动或方向键平移，F5 重读，Esc 关闭。
同一工作区标签中再次选择同一张图片时复用已有面板。图片隐藏时释放工作线程和解码图，切回时重新读取，恢复缩放与中心点。SSH 图片可能再次传输。
将图片拖到 Agent 后，先检查草稿里的引用，再决定是否发送。

PDF 工具栏可以点击上一页和下一页，也可用左右键。窗口较窄时只显示箭头、页码和 F5。触及首尾页时对应按钮禁用。
滚动时共享页面像素，只改变起始行。仅调整终端高度时沿用当前 PDF 页面。
桌面邮件阅读区在打开邮件后按需渲染 HTML，按 h 切换为文本。终端保留文本阅读。独立窗口仍使用原有 Linux 和 Windows 查看器。预览标签不写入会话恢复文件。

首次打开、显式刷新和 PDF 翻页立即请求渲染。[拖动窗口](desktop-mail-body-resize.png)时，每个预览仅记录最后一次尺寸变化，稳定 150 毫秒后再渲染。
当前页像素不超过 4 MiB 时，拖动期间按新视口裁剪原图。拖回原尺寸可复用同一份像素。更大的画面在尺寸变化时释放。
关闭、隐藏或锁定会取消等待中的重排。邮件阅读器换信和锁定时清空旧画面。独立预览标签沿用下方的隐藏页回收规则。

| 路径 | 组件 | 使用范围 |
|---|---|---|
| Linux HTML | Wry、GTK 3、WebKitGTK 4.1 | 桌面程序启动需要系统运行库 |
| Windows HTML | Wry、WebView2 | 需要 WebView2 Runtime |
| macOS HTML | Wry、WKWebView | 使用系统框架 |
| Linux PDF | Poppler 的 pdfinfo 和 pdftoppm | 每次渲染一页 |
| Windows 和 macOS PDF | 内置 Hayro | 每次渲染一页 |

系统 WebView 默认执行本地和 SSH 工作区 HTML 文件中的脚本。按 **j** 或点击「禁用脚本」「运行脚本」切换当前标签的设置。
预览器提供文档明确引用的资源。SSH 资源限于文档所在目录及其子目录。脚本不能自行联网或直接读取文件。Markdown、备忘录和邮件不执行页面脚本。

[工作区原型实测](desktop-workspace-ux-preview.png)中的日落由 Canvas 绘制。在编辑区可点击按钮、输入文字、拖动和滚动。按 Esc 返回预览快捷键。页面接收模拟事件，依赖浏览器原生授权的功能不可用。

[系统依赖](../usage.md#rich-preview-setup)。静态渲染器输出像素后退出。交互 HTML 在标签可见时保留隔离进程。缩放与窗口调整合并短时间内的请求。
HTML 和 PDF 输入上限 16 MiB，输出上限 1600 万像素。文档原始快照随标签保留。隐藏标签停止正在进行的渲染。超过 4 MiB 的页面像素立即释放，小页面最多保留 15 秒。
静态预览按原页码和滚动位置恢复。交互页隐藏、变更尺寸、切换脚本或重载后可能丢失临时表单输入。分屏中仍可见的标签不受影响。
文档预览只读，F5 对已有内容重新渲染，源文件有变化时重新打开。邮箱锁定后清除正文与快照。长文、加密 PDF 或缺少依赖时可改用文本预览。

### Wry 桌面架构

三端桌面程序默认使用 Wry。静态 musl 终端和 SSH 服务端沿用原依赖。文档预览和备忘录编辑无需 Python 或 Qt。
Linux 使用 GTK 离屏窗口，Windows 和 macOS 使用隐藏的原生窗口。备忘录编辑器保留独立窗口。

| 进程 | 职责 |
|---|---|
| 主窗口 | winit 管理焦点、分屏与浮层。主进程按工作区权限读取资源，保留备忘录数据库连接并按版本写入。 |
| ├─ `__render_v1` 网页 | Wry 在独立进程渲染单页，返回 RGBA、链接坐标和锚点。预览页没有保存接口。Linux 取消时终止该进程组。 |
| ├─ `__render_v1` PDF | Rust 调用 Poppler 或 Hayro，只读取请求页。 |
| └─ `__memo_v1` 编辑 | Wry 独立窗口运行内置 Tiptap。管道只传当前备忘的标题、正文、语言和保存结果。冲突时保留草稿。 |

GTK 和 winit 各用自己的事件循环。编辑区合成静态快照或交互页当前视口，浮层可覆盖页面，X11 和 Wayland 共用布局。
交互页按需接收有界的输入事件批次。画面未变化时跳过静态像素传输，渲染无响应时终止子进程。
Wayland 会按屏幕倍率放大离屏窗口。渲染时同时换算窗口尺寸和网页缩放，保持链接与页面像素对齐。

```sh
bin=target/debug/robotou
tests=crates/robotou/tests
dbus-run-session -- xvfb-run -a python3 -B "$tests/linux_wry.py" "$bin"
dbus-run-session -- python3 -B "$tests/linux_wry.py" "$bin" --wayland
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24" python3 -B "$tests/desktop_memo.py" "$bin" target/memo-wry
```

### 终端兼容范围

支持 Kitty 图形协议的直接数据传输、RGB、RGBA、PNG、zlib、分块、放置和部分删除指令。
每个终端最多 64 张图、256 个位置、64 MiB 解码像素，单图上限 16 MiB。
超出视口的图像可能暂时隐藏。暂未覆盖动画、文件传输、共享内存和完整增强键盘协议。程序可能需要显式指定直接传输。

在内置终端执行以下命令，可见红、绿、蓝三块颜色。该命令仅写入标准输出。

```sh
python3 -c 'import base64; print("\033_Ga=T,f=24,q=2,s=3,v=1,c=30,r=5;" + base64.b64encode(bytes([255,90,65,34,201,145,90,143,250])).decode() + "\033\\" + "\n"*5)'
```

### 平台验证范围

| 平台 | 已检查 | 待验证 |
|---|---|---|
| Linux X11 | 虚拟桌面启动、IBus 测试引擎、菜单、预览、插件、终端图片与退出 | 真机中文输入法、多显示器和长期内存曲线 |
| Linux Wayland | 无头 Sway 的月历、分数缩放、输入法协议与原生剪贴板 | 真机输入法与其他合成器 |
| Windows x86_64 GNU | 交叉 cargo check | 真机启动、ConPTY、高 DPI、输入法、预览和打包 |
| macOS arm64 | 尝试交叉检查，构建 ring 时本机 C 编译器无法识别 Apple 目标参数 | 需要 Apple SDK 和对应工具链完成构建以及真机验证 |

当前验证使用本地样例。真实 Outlook 写入、SSH 服务器、在线插件和真实凭据需要另行验证。尚无可比较的三端内存测量数据。

### 发布版内存对照

在引入托盘前，使用 Linux Xvfb 和 1360 × 820 的窗口，按相同顺序打开 HTML、PDF 和 4000 × 3000 的 PNG，再切到小图。
下表取前两轮画面已稳定的配对采样，单位为 MiB。旧版和新版均使用 Release 构建。PSS 按共享比例计算，包含预览子进程，约每 25 ms 采样一次。

| 采样点 | 旧版 | 优化后 |
|---|---|---|
| 启动主进程 RSS | 55.8–57.5 | 57.0–57.6 |
| WebKit 渲染 HTML 时进程树 PSS 峰值 | 322.9–338.4 | 282.2–283.9 |
| HTML 和 PDF 同时打开后的主进程 RSS | 68.2–73.6 | 65.8–66.2 |
| 大图隐藏后的主进程 RSS | 107.7–111.0 | 68.6–69.3 |

重回大图要重读和解码，实测新版这一步的进程树 PSS 峰值约 133 MiB。对照截图验证了缩放位置。结果随字体、渲染器和图片而变，不能视为内存上限。

### 独立桌面月历

| [冬至实测](desktop-wallpaper.png) | [春节实测，模拟日期](desktop-spring-festival.png) |
|---|---|
| ![冬至与今日安排](desktop-wallpaper.png) | ![正月初一与春节](desktop-spring-festival.png) |

上图来自[隔离的 Sway 桌面](desktop-calendar-layer.png)，使用临时日程。另用模拟日期检查了[英文六行月历](desktop-calendar-six-weeks.png)。
左上角是年月，右上角是今天的农历。周末用暖色，今天用绿色底块，日期右侧的方点标出日程。
春节和冬至样例的日期已对照[香港天文台 2026 年历表](https://www.hko.gov.hk/tc/gts/time/calendar/pdf/files/2026.pdf)。
每格第二行优先显示金色节日，其次显示青色节气，其余显示农历。初一显示月名。多个节日或节气重合时，「今天」旁边列出各自名称。
下方最多显示三条，额外条目用 +N 提示。屏幕共享时可见日程标题。编辑、同步和提醒继续由主窗口的日历插件处理。

- 进程级日历窗口独立于工作区。每两秒检查本地日期、语言、插件状态与数据库及 WAL 修改时间。数据变化时后台只读查询，复用主日历的重复规则和时区换算。
- 未启用日历插件时保留农历、节日和节气，不读取个人日程。关闭桌面月历后不启动读取线程。主窗口隐藏后保留日历帧和日程摘要，更新时按需使用字体资源。
- 月历的基准尺寸为 334 × 438，空间不足时等比缩小。字形直接按目标尺寸绘制。刷新借用工作区的字体库，并保留工作区原有的字形和图标缓存。
- X11 使用 Desktop 类型、置底、跳过任务栏与空输入区域。根据当前虚拟桌面的可用区域和主屏交集定位，跟随任务栏变化。透明度取决于合成器。
- Wayland 使用 layer-shell 的 Bottom 层，先测量可用区域再提交月历。支持分数缩放协议时按实际像素绘制。桌面环境未提供 layer-shell 时跳过月历。
- Windows 尝试使用现有 Explorer 壁纸层，不能挂接时置底。macOS 请求桌面层上方的无焦点窗口。两端仍需原生桌面实测。

Linux 发布版在 Xvfb 1360 × 820、临时中文配置及测试日程下的主进程 RSS 单次采样为启动 59.8 MiB、收进托盘后 48.2 MiB。此时月历继续显示。
Xvfb 模拟底部 40 像素任务栏，月历左上角纵坐标从 370 变为 330。切到高度 360 的工作区后，月历缩至 256 × 336，恢复后画面逐像素一致。
[Sway 双倍缩放实测](desktop-calendar-hidpi.png)中，680 × 410 的逻辑桌面容纳 294 × 386 的月历，顶部、底部和右侧各留 12 个逻辑像素。
发布版在 Sway 下连续三轮按 200% → 125% → 100% → 125% → 200% 切换缩放，15 次截图检查均通过。

### 早期调试版内存采样

Linux Xvfb，1360 × 820，Rust 调试构建，按操作顺序记录主进程的 VmRSS。没有计入短时的 WebKit、Poppler、Python 和 shell 子进程，不能据此推断整个应用峰值。

| 采样点 | 主进程常驻内存 |
|---|---|
| 启动工作区 | 100 MiB |
| HTML 标签渲染完成 | 108 MiB |
| 保持 HTML 标签并切换到 PDF 第二页 | 119 MiB |
| 再打开 Agent 和带彩图的终端 | 122 MiB |

窗口确认退出后程序返回 0。上述数字用于复查同一场景，发布构建、不同字体与更大文档需要单独采样。

## 重构前后功能对照

回归清单取自 2026 年 12 月 22 日 13:35（日本时间）桌面开发前保存的工作区源码，含当时未提交的改动。
[静态清单](../../crates/robotou/tests/desktop_before_20261222.json)记录三个来源文件的 SHA-256 和入口名称，脱离原临时目录也可复测。
命令统计限于主程序显式注册的 ID。菜单按含参数的动作去重。动态插件和操作结果另行验收。

| 范围 | 原有 | 当前 | 结果 |
|---|---:|---:|---|
| 静态命令 ID | 205 | 215 | 新增 Agent 草稿三项、本地文件修改历史、打开文件、富预览、连接中心、SSH 重拨与线路、同步中心 |
| 菜单动作及参数 | 92 | 96 | 新增打开文件、工作区富预览、连接中心、同步中心 |
| 面板类型 | 21 | 21 | 含 19 类内置面板、插件面板和占位面板 |

### 早期版本的快捷键对照

以下调整在 13:35 的工作区中已存在。此次重构前后的核心键位表相同。

现有键位配置优先于桌面缩放、粘贴默认键。可用 F1 至 F24。实际快捷键以当前焦点的菜单和快捷键页为准。

| 旧操作 | 当前入口 |
|---|---|
| 编辑器 Ctrl+Tab、Ctrl+Shift+Tab 切换文件 | Alt+右、Alt+左，或「转到」里的下一个、上一个文件 |
| JetBrains 预设 Ctrl+E 找文件 | Alt+N，或「转到」里的搜索 |
| VS Code 预设 Alt+左、Alt+右 跳转历史 | Ctrl+Alt+左、Ctrl+Alt+右 |
| 文件菜单管理会话 | Alt+I 打开会话菜单，再选管理会话 |
| 横向滚动 | 浏览器宽页面及已启用鼠标上报的终端程序接收左右滚轮 |

### 已执行的验收

| 路径 | 检查内容 |
|---|---|
| 非交互命令 | 无图形环境下比较两种模式的帮助、版本、会话列表、补全和无效服务命令的输出与退出码 |
| 菜单 | Xvfb 136×42 格核对七组菜单的鼠标、方向键与快捷键画面。150% 缩放的 80×24 格从折叠菜单进入 |
| 编辑与恢复 | 自定义搜索和撤销键，保存、长按退出、取消、正常退出，桌面 → 纯终端 → 桌面往返编辑同一文件 |
| 智能体与 Git | 本机模拟服务、临时 Git 仓库。验证 900 像素宽的审批卡、拒绝、过期保护、重新批准及双击查看差异 |
| 托盘与终端 | 隐藏时 PTY 输出色块，恢复后验证像素、终端列数、焦点、左右滚轮的 SGR 事件 |
| Linux 安装 | 校验离线包、图标、启动器转义与路径变更。用 GIO 从应用菜单唤回托盘中的同一工作区 |
| X11 剪贴板 | 从 GTK 粘贴中文多行文本，在编辑器内保存、全选和复制，再确认隐藏到托盘后外部仍能读取 |
| Wayland 剪贴板 | 关闭 XWayland，在 Sway 下核对 app_id，用虚拟键盘粘贴外部中文多行文本，保存、全选并复制回外部 |
| 开发工具 | 本地 Git、SQL、Rust 与 Python 语言服务、GDB、终端服务、SFTP，以及本机 OpenSSH 断线重连和保存应答丢失 |
| 插件 | 通过共享逻辑测试检查邮件、OTP、日历、任务、浏览器、Agent 和插件命令。外部账号和真实服务另行验收 |

### Linux 发布包

GNU 包提供图形工作区和终端。静态 musl 包保留邮件、终端和 SSH 服务，不编译桌面绘图依赖。
应用菜单入口使用安装目录的绝对路径。入口文件名、X11 的 WM_CLASS 与 Wayland 的 app_id 统一为 `robotou`。

| 环境 | 已验证 | 复测边界 |
|---|---|---|
| x86_64 GNU | 临时目录安装、X11 与 Sway、终端回退和本机终端服务 | GNOME、KDE 的托盘与月历取决于宿主协议支持 |
| ARM64 GNU | QEMU 下的 CLI、Sway 月历、外部剪贴板和终端服务 | 模拟器中显式启动同版 ARM64 服务。服务自动启动需在 ARM64 真机复测 |
| x86_64 musl | 静态链接、Shell 断开重连、停止会话和服务 | 只提供终端和服务 |
| ARM64 musl | QEMU 下启动静态服务、Shell 断开重连、停止会话和服务 | 只提供终端和服务，待 ARM64 真机复测 |

### 桌面复测

静态对照直接读取仓库中的清单。工作区测试需要 Linux、Bash、Python 3.11 以上及 Pillow。
Linux 下的 X11 测试需要 Xvfb、Python Xlib、PyGObject、GTK 3 绑定、Pillow 和 dbus-python。审批测试还需要 Git 和本机回环端口。Wayland 测试需要 Sway、swaymsg、grim 和 Pillow。
剪贴板测试还需要 wtype 和 wl-clipboard。运行时通过 arboard 访问剪贴板，无需安装这两个测试工具。
使用 `ROBOTOU_TEST_EXE=target/release/robotou ROBOTOU_TEST_GUI=1 sh ci/offline-install.sh` 验收已构建的 Linux x86_64 版。
X11 输入法测试还需要 IBus、XIM 桥接程序、IBus 的 GObject 绑定和 Pillow。测试引擎在临时用户目录和独立 D-Bus 会话中运行。
两者都使用独立 D-Bus 会话和临时用户目录。Wayland 测试自动启动无头显示器，按 200%、125%、100%、125%、200% 切换缩放，检查每次的月历位置。

```sh
cargo build --locked -p robotou --bin robotou
python3 -B crates/robotou/tests/desktop_parity.py target/debug/robotou
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_preview.py target/debug/robotou
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_review.py target/debug/robotou
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_ssh_review.py target/debug/robotou target/ssh-review
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_sql.py target/debug/robotou
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_otp.py target/debug/robotou
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_personal.py target/debug/robotou
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_html.py target/debug/robotou
# HTML 正文测试另需 WebKitGTK 4.1
cargo build -p robotou-mail-addon --example desktop_mail_fixture
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_mail.py target/debug/robotou target/debug/examples/desktop_mail_fixture
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_menus.py target/debug/robotou
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_picker.py target/debug/robotou target/picker-shots
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_connections.py target/debug/robotou target/connection-shots
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_workspace.py target/debug/robotou
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_tray.py target/debug/robotou
dbus-run-session -- xvfb-run -a -s "-screen 0 1360x820x24 -nolisten tcp" python3 -B crates/robotou/tests/desktop_ime.py target/debug/robotou
dbus-run-session -- python3 -B crates/robotou/tests/desktop_calendar_wayland.py target/debug/robotou
dbus-run-session -- python3 -B crates/robotou/tests/desktop_clipboard_wayland.py target/debug/robotou
dbus-run-session -- xvfb-run -a python3 -B ci/webview.py target/debug/robotou
```

测试通过模拟托盘宿主接收真实图标和菜单。检查月历的位置、透明通道、窗口属性和输入区域。主窗口隐藏时写入测试日程，验证桌面更新。
验证原进程接管、菜单退出可取消、托盘服务断开自动恢复和正常退出。Windows 和 macOS 仍需原生桌面验收。

### 邮件正文缩放与首开（LINUX-REFLOW-1787）

Linux x86_64 发布版使用 Xvfb、回环 IMAP 和相同的 HTML 邮件，交替运行前后两个版本各三次。每次从列表按 Enter 到首次检测到正文横幅，约每 50 毫秒检查一次。

| 观测项 | 上轮版本 | 本轮版本 |
|---|---|---|
| 首次观察到横幅的耗时 | 681、676、672 ms | 536、517、717 ms |
| 首次显示中位数 | 676 ms | 536 ms |
| 缩小窗口后约 70 毫秒的横幅 | 三次均消失 | 三次均可见 |
| 恢复原尺寸后的额外渲染次数 | 每次 1 次 | 每次 0 次 |

样本仅反映本机模拟邮箱。首开时间含本地取信与进程启动，存在波动。窗口从 1350 × 810 缩至 1296 × 774 后恢复。
安装后另测了图文切换、内嵌图片、滚动、菜单、文本回退和工作区标签。未调用系统浏览器，模拟服务器没有收到远程图片请求。

### 同步中心响应与内存（LINUX-SYNC-1785）

选中日历后在后台只读扫描本地库，沿用日历视图的状态判定，只保留四个计数。离开该行后停止统计，已发起的同步继续执行。
多窗口共享最近 50 条同步结果。新增结果后更新历史文本。窄窗保留各模块最近结果，按 H 查看详情。

Linux x86_64 发布版在 Xvfb 1350 × 810 窗口中使用 20 万条模拟日程。新旧版交替运行各三次，表中为中位数。

| 观测项 | 402967c | 本轮 |
|---|---:|---:|
| 在操作面板按 Enter 到同步中心背景首次出现 | 142.4 ms | 4.3 ms |
| 打开后 1.8 秒内相对按键前的进程 RSS 峰值增量 | 9.60 MiB | 2.29 MiB |

每约 3 毫秒采样一次。首帧出现后计数可以继续加载。两版最终均显示待上传 4、上传待确认 1、待处理 1、已确认 199994。
该测试没有连接微软服务。真实 Outlook 往返耗时、常驻内存和其他平台仍需独立测量。

### 日历与待办统计（LINUX-STATUS-1789）

- [未绑定日历](desktop-sync-local-calendar.png)显示仅本地的日程数。已有绑定时，仍单独统计未加入同步的日程。
- [待办](desktop-sync-todo.png)按主任务计数。暂停清单中未拿到上传回执的任务仍归入「上传待确认」。[窄窗](desktop-sync-todo-compact.png)改为两行显示。
- 选中模块后，后台只读事务读取本地状态。切换行时丢弃旧结果。测试覆盖未绑定、上传回执丢失、重新打开数据库和恢复关联。
- Linux x86_64 发布版在 Xvfb 1350 × 810 下加载 20 万条模拟待办，尚未上传 3、上传待确认 1、本地或暂停 2、已关联 199994。
- 三次测量中位数为首帧 4.5 ms，打开后 1.8 秒内进程 RSS 峰值增量 2.41 MiB。首帧只测背景出现，计数仍可在后台加载。
- 文件预览读取期间或确认前更换同代次的 SSH 连接，旧审批均无效。桌面验收使用本机模拟服务，未连接真实微软账户或外部主机。

### SSH 文件历史、日历冲突和待办反馈（LINUX-HISTORY-1791）

- [SSH 文件修改](desktop-agent-ssh-undo.png)显示主机与项目。按空格多选，Enter 核对，Ctrl+S 逐项执行。关闭会话后释放快照。
- [重做](desktop-agent-ssh-redo.png)与撤销均复核连接、远端版本、本地缓存及编辑器。主机确认后才切换方向。[冲突项](desktop-agent-ssh-history-result.png)独立跳过。
- 读取前离线或重连时停止。上传过程中断线则按原有同步日志处理，先检查远端同步状态。新文件保留，插件写入不进入对话历史。
- 日历冲突按两端是否删除说明处理结果。Y 应用当前方案，N 或 Enter 稍后处理。确认时重新核对关联记录，避免同内容的新绑定沿用旧决定。
- 待办标题栏显示[已完成](desktop-todo-completed.png)或[已重开](desktop-todo-reopened.png)的数量。点击提示，或按 4 和 1，查看相应分组。
- Linux x86_64 六个模块通过 2638 项，忽略 19 项。Xvfb 下模拟 SSH 的双文件撤销、手动修改与独立重做连续两次通过。真实微软账户和外部 SSH 主机待联调。

### Agent 本地文件撤销和重做（LINUX-HISTORY-1781）

- 右键「本地文件修改」或输入 `agent history`，查看[当前会话的差异](desktop-agent-history.png)。每条记录显示下一步是撤销、重做还是保留。
- **空格** 多选，**Ctrl+Z** 撤销勾选，**Enter** 进入[核对页](desktop-agent-history-confirm.png)。**Esc** 逐层返回，**Ctrl+S** 逐项执行。
- [重做](desktop-agent-history-redo.png)前逐项核对工作区、路径、磁盘和编辑器。跳过冲突或缺失文件，其他项继续处理。[查看结果](desktop-agent-history-result.png)。
- 当前对话每个路径保留最近一次成功写入。最多 24 个路径，前后文本共 4 MiB，单个版本最多 1 MiB。超限淘汰最早记录。快照不随会话保存，不发给模型。
- 仅支持本地 UTF-8 文本。新文件、超限文件、含未保存修改的文件及多个编辑器同时打开的文件显示为保留。本次不涉及远端写入或删除。
- Linux 九个模块共通过 2980 项测试，忽略 19 项。工作区 Clippy、格式与纯终端构建检查通过。X11 使用临时 Git 仓库和本地模拟模型。

### Agent 命令审批与操作历史（LINUX-COMMAND-1779）

- [命令审批](desktop-agent-command-review.png)直接使用执行端的主机、目录、Shell 和有效超时。多行命令按实际换行显示，按 **d** 查看只读详情。
- [窄窗](desktop-agent-command-narrow.png)保留「仅运行一次」和「拒绝」。命令不继承「全部批准」，审批后更换工作区、目标或连接时需重新审批。
- [操作历史](desktop-agent-command-history.png)按新到旧列出当前会话的决定。命令显示目标、超时、参数摘要与结果。耗时从批准至收到结果，包含传输时间。
- Linux X11 验收使用模拟模型、模拟 SSH 和临时 robotou 服务端。检查远端实际目录、拒绝后未创建文件及退出码 7。尚未验证跨机器断网和强制退出恢复。
- 九个模块共通过 2974 项测试，忽略 19 项。覆盖重复点击、长按回车、审批后替换连接、历史恢复和断线状态。Clippy、格式和纯终端构建检查通过。

### SSH 文件审批与完整差异（LINUX-SSH-REVIEW-1777）

- [SSH 审查](desktop-agent-ssh-review.png)在后台读取原文，适用于未打开的文件。读取期间允许拒绝。读取失败、离线、缓存冲突或文件不是 UTF-8 文本时停止审批。
- 审批卡最多展示 40 行。按 **d** 或右键选择「完整差异」，在只读标签内核对当时的提案。点击 Agent 面板返回，保留勾选。
- 文件和命令的审批绑定当前 SSH 连接实例及其连接代次。更换实例或重连后，即使主机、路径和内容相同，也需要重新审批。
- [确认页](desktop-agent-ssh-confirm.png)保留主机与项目路径。仅在确认后再次读取，并核对工作区、连接、磁盘和编辑器内容。上传沿用现有的版本检查，新建只允许写入不存在的路径。
- [验收结果](desktop-agent-ssh-result.png)使用临时目录和真实 robotou 服务端。模拟 SSH 传输和模型。确认前修改 main.rs，验证它保留新内容，跳过 experimental.toml，并成功写入 notes.md。
- 在确认后、主机回复前遇到连接故障时，仍沿用原有同步日志与冲突处理。真实远端的网络中断和重连恢复待验。
- 主程序、Agent、Git、编辑器、核心、文件和邮件插件共通过 2620 项测试，忽略 19 项。工作区 Clippy、格式检查和纯终端构建检查通过。

### Agent 多文件审查（LINUX-BATCH-1775）

- 同一轮全部请求都是待批准的文件写入、路径各不相同且预览有效时，显示[审查清单](desktop-agent-batch.png)。重复路径和混合工具请求沿用逐项审批。
- 初始未勾选任何文件。点击路径或按方向键看差异，按空格切换勾选，Ctrl+Z 撤销最近的选择。清单内按 Esc 回到逐项审批，可单独说明拒绝理由。
- 按 Enter 查看[处理清单](desktop-agent-batch-confirm.png)，Esc 保留勾选并返回。按 Ctrl+S 后，程序只写入勾选项，按原请求顺序返回所有结果。此操作不会授权后续请求。
- 提交前逐个核对磁盘与缓冲区。某项过期时保留其现有内容，其他文件独立处理。已打开文件可在编辑器逐个撤销并另行保存。新建文件不会自动删除。
- Linux X11 用临时仓库和回环模型修改 main.rs、新建 notes.md、拒绝 experimental.toml。检查[窄窗](desktop-agent-batch-compact.png)、[结果](desktop-agent-batch-applied.png)和人工修改。
- 七个模块通过 2614 项，忽略 19 项。覆盖重复确认、取消、空选、切换聊天、勾选撤销和文件过期。会话恢复不会重放未完成的审批。

### 草稿图片与 Git 差异（LINUX-REFERENCES-1773）

- 在只读差异页按 **a** 或用右键加入草稿。有单个选区时只取选中文字，否则取整页。多选区和超过 200 KiB 的引用会提示重新选择。
- [差异草稿](desktop-agent-diff-draft.png)保存加入时的文本，点击引用查看高亮。X11 临时仓库核对了加入前后的 Git 差异与模拟模型请求次数，均未变化。
- [图片草稿](desktop-agent-image-draft.png)在工作区显示 PNG、JPEG 和 GIF 首帧。原图标签关闭后仍可点击引用预览，重复点击保留缩放。模型仅收到路径、格式、尺寸和大小。
- 模拟 SSH 验证预览使用已同步副本，远端更新后不会自动下载。断线后停止显示。大小或修改时间发生变化时需要重新添加引用。
- 主程序、Agent、Git、编辑器、核心、文件和邮件插件通过 2609 项，忽略 19 项。真实 SSH 和外部模型待验。

### 选择文件版本（LINUX-PICKER-1771）

- Linux x86_64 GNU 隔离安装后在 X11 选择 8 个文件，只有 1 个未保存。[窄窗](desktop-picker-versions-compact.png)按 e 后，草稿用 [@editor 标记快照](desktop-picker-agent.png)。
- 直接回车默认取消并恢复清单。确认选择前校验工作区、会话和文件，快照还核对缓冲区标识、编辑版本和大小。上限为每个文件 200 KiB。
- 模拟模型核对了附件内容。选快照后继续编辑并保存，发送时仍引用确认时的文字。再次加入同一路径只保留最新选择。
- 主程序、Agent、编辑器、核心、文件和邮件插件通过 2552 项，忽略 19 项。工作区 Clippy、格式检查和纯终端构建检查通过。

### 多选文件加入 Agent 草稿（LINUX-PICKER-1769）

- 主程序、Agent、核心、文件和邮件插件通过 2357 项，忽略 19 项。工作区 Clippy、格式、纯终端构建检查通过。
- 在[筛选结果](desktop-picker-agent-filter.png)中输入完整文件名，仍可勾选。按 F6 核对全部选择，按 a 加入草稿。
- 若[文件失效](desktop-picker-agent-missing.png)，保留原草稿和清单，定位不可用项。恢复文件或移出该项后重试。
- 引用较多时，F6 向后翻页，Shift+F6 向前翻页。切换聊天保留各自的输入、引用和页码。点击引用预览，点击 × 移出。
- 模拟 SSH 工作区验证未缓存的文件不会自动下载。打开并同步后可以加入草稿。未向外部模型发送测试内容。

### 已选文件清单回归（LINUX-PICKER-1767）

- 主程序、文件、核心、Agent 和邮件插件分两批通过 2354 项，忽略 19 项。另跑格式、工作区 Clippy 和无默认特性构建检查。
- 16 项中筛选隐藏 15 项，核对移出、撤销和返回后光标位置。空清单从 1 × 1 恢复到 100 × 30，未触发打开。
- Linux x86_64 GNU 临时安装后在 X11 验证鼠标连续点撤销、宽窄切换、跨目录批量打开和分别保存。同名未选文件保持不变。
- 静态入口对照和 6 项无图形环境命令通过。强制 GUI 且无显示器时给出错误并正常结束。

### 早期全工作区检查记录

- 默认桌面构建与无默认特性检查通过。无 DISPLAY 的伪终端进入 TUI，退出后恢复原画面。
- `cargo test --workspace --all-features` 通过 3924 项，忽略 111 项，远程文件重连有 1 项超时。按顶层测试计数。
- 使用同一测试程序串行复测远程模块，128 项全部通过，包含此前超时的重连测试。
- Linux x86_64 GNU 安装包通过隔离安装。模拟收件箱验证工作区阅读和预览，未触发系统浏览器。
- `cargo test -p robotou --no-default-features` 通过 1531 项，默认忽略 62 项。调整补全计时后另跑 4 项纯终端命令补全测试，全部通过。
- 另行运行 58 项按需验收，覆盖真实 PTY、终端服务、Rust 和 Python 语言服务、GDB、本机 SSH 与 SFTP。上述批次有交集，不累加。
- Xvfb 中用实际 PTY 发送 zlib 压缩的 Kitty RGB 图，三块色块各检出 8100 个对应颜色的像素。HTML 与 PDF 标签可并存，桌面退出确认生效。
- Windows GNU 目标通过交叉检查及所选包 Clippy。格式化检查和 `git diff --check` 通过。Windows、macOS 原生界面与外部账号未验收。
