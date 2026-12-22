# TUI 独立预览窗

Opus 与 agy 分别建议采用可复用的独立窗口。窗口组件在单独的进程中运行。

| 入口 | 行为 |
| --- | --- |
| 文件面板右键、视图菜单、操作面板 | 在独立窗口预览，重复调用时更新同一窗口 |
| `file preview_window [path]` | 省略路径时读取当前文件或单选项，动作名为 `file.preview_window`，可自行绑键 |
| `file preview_follow` | 固定或恢复跟随。跳过目录、勾选项和不支持的格式。关闭窗口后停止跟随。 |
| 终端 **Ctrl+单击** 图片路径 | 独立窗口固定预览。键盘可用 `file preview_window 路径`，也可选中路径后使用右键菜单或操作面板 |
| 原有 `p` 和 `P` | 分别保留文本预览和浏览器入口 |
| Linux 窗口 | 加减号或 Ctrl 加滚轮缩放，0 重置，PgUp、PgDn 翻页，Esc 关闭 |

支持 Linux 和 Windows 图形桌面，依赖见 [使用说明](../usage.md)。无桌面时提示文本预览。从文件面板打开后，单选停留约 150 毫秒会更新原窗口。通过编辑器或指定路径打开时默认固定。

## 文件和窗口的生命周期

- TUI 使用已有工作区读取接口，优先传入当前 HTML 编辑缓冲区。远端路径必须属于当前工作区。
- 只向子进程标准输入发送文件名、类型、长度和内容。上限 16 MiB。读取与传输在后台执行，忙时拒绝重复请求。
- Linux 窗口使用临时 WebKit 上下文。HTML 禁脚本、跳转和外链，只呈现内联样式和嵌入资源。浏览器入口保留复杂页面能力。
- Pillow 解码常用位图。Poppler 在内存中按页渲染 PDF，单次转换限时 12 秒。后台结果只允许更新当前请求。
- 子进程读到 EOF 时退出。切换工作区、断开 SSH、终端分离或应用退出时回收预览窗。
- 回归测试运行 `xvfb-run -a python3 -I crates/robotou/tests/preview_window.py`，覆盖窄窗、切页、缩放和连续切换。

## Windows 窗口

- 主进程以 `CREATE_NO_WINDOW` 运行自身的 `__preview_window_v1` 入口。入口在启动工作区前分派，使用当前界面语言。
- Win32 窗口使用 WebView2 的 InPrivate 模式。每帧只接受文件名、匹配的 MIME 类型和指定长度的字节，按序号分配虚拟地址。
- 仅当前虚拟地址可读取内存快照。禁用脚本、下载、弹窗和外部协议。HTML 响应额外限制资源、表单和嵌套浏览上下文。
- Ctrl 加滚轮或 Ctrl 加减号缩放，Ctrl+0 重置。PDF 使用内置控件。Esc 或关闭按钮退出。
- MSVC 发布构建静态链接加载器。GNU 试用构建需要同目录的对应架构 `WebView2Loader.dll`。

### Windows 桌面渲染回归

在已登录且未锁屏的 Windows 桌面运行，保持预览窗口中央无遮挡。使用 GNU 构建时将对应的加载器放在应用旁。
两项测试分别运行，避免窗口互相遮挡。测试只读取合成文档中央的单个像素，不保存截图或模拟键盘输入。

自动检查依次发送红色 HTML、蓝色 BMP 和绿色 PDF，核对内容颜色、窗口复用和输入关闭后的退出状态。

```sh
cargo test --locked -p robotou --test windows_preview -- --ignored --exact renders_three_formats_in_one_window_then_closes_on_eof --nocapture
```

交互检查每步最多等待 60 秒。请保持窗口大小不变，按以下顺序操作。

1. 点击红色页面，用 Ctrl 加加号放大到青色。按 Ctrl+0 复位，页面恢复红色后自动打开 PDF。
2. 用 PDF 工具栏从绿色第一页切到品红色第二页，停留一秒，再切回第一页。
3. 点击绿色页面后按 Esc 关闭。检查会等待子进程退出，关闭按钮也会导致退出，需人工确认使用了 Esc。

```sh
cargo test --locked -p robotou --test windows_preview -- --ignored --exact guided_zoom_and_pdf_controls --nocapture
```
