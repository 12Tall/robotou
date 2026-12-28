# 夸克网盘内置插件

[使用说明](../usage.md#quark-drive) · [文件接口](../usage.md#quark-plugin-files)

## 启停

[插件注册](../../crates/robotou-quark-addon/src/lib.rs)沿用插件 ID `quark` 和命令 `drive.quark`。
默认关闭。内置插件管理和「设置 → 附加组件」共用 `addons.quark.enabled`。

插件启动后，本机为当前配置维护一个工作队列。已登录时，空闲五分钟后检查一次会话。
网络故障时延长检查间隔。若登录失效，停止保活，等待用户重新打开网盘。
关闭插件会停止工作进程。活动挂载需先卸载。

## 登录

1. 列目录或打开 `quark:/` 路径时，若缺少有效登录，插件调用内置的 `QuarkClient.login`。
2. [工作进程](../../crates/robotou-quark-addon/python/worker.py)通过本机管道返回扫码地址。
3. [插件客户端](../../crates/robotou-quark-addon/src/client.rs)检查扫码地址。[终端](../../crates/robotou/src/quark/web_qr.rs)只显示当前二维码。
4. 夸克返回过期状态时，工作进程申请新码替换旧码。用户按 Esc 后，旧窗口无法再确认登录。
5. 手机确认且服务端验证通过后，工作进程等待当前窗口应答，再保存本机登录信息。随后继续列目录或打开原路径。

扫码等待约五分钟。超时后重新打开网盘。登录期间拒绝新的后台文件调用。写操作不会在重新登录后自动重放。

## 本机数据和依赖

- 插件内置来自 `yapp/quark-webapi` 的 [quarkpan 模块](../../crates/robotou-quark-addon/python/quarkpan)。该模块使用非官方网页接口。
- Linux 客户端使用 Python 3 和 requests。工作进程在权限为 0700 的临时目录加载随程序分发的代码。
- 登录文件位于当前数据目录的 `quark/session.json`，以 0600 权限原子写入。配置导出排除该文件。停用插件保留登录。
- 成功调用网盘接口（含保活）后，若 Cookie 或其有效期有变化，插件更新已有登录文件。取消重新扫码会保留原凭证。
- 登录信息只留在客户端。SSH 主机通过已有传输或挂载通道访问选中的内容。

## 文件访问

[文件适配层](../../crates/robotou/src/quark/drive/webapi.rs)提供列目录、下载、上传、新建目录、移动和重命名。
[应用和插件](../../crates/robotou/src/quark/files.rs)使用相同的本地连接。外部插件需单独获得 `quark-read` 或 `quark-write`。
更新时核对版本。覆盖及删除使用 `Robotou-Recovery`，操作仍占用网盘空间。

本机和 SSH 工作区可直接访问网盘。可选的 Linux FUSE 挂载仅公开指定子树。
双端读写共用本机缓存，同一个文件同时只允许一个写入端。

## 工作区目录

登录状态可用且 `addons.quark.auto_mount` 未关闭时，客户端尝试挂载当前工作区的 `.drive`。
远程主机执行固定的 `__quark_workspace_v1` 命令。客户端通过标准输入发送四字节大端长度及绝对根路径，最长 4096 字节。
助手检查目标目录后返回读写握手，客户端随后在写锁内创建或复用网盘目录，再发送该目录的清单。
同名工作区对应同一目录。切换工作区会停止原助手。独立的 F6 手动挂载仍使用旧协议。
网盘窗口的跨目录移动复用挂载的写锁和移动逻辑，确认前后检查源目录、目标目录和文件标识。

## 验证

- `cargo test -p robotou-quark-addon` 使用模拟响应验证扫码过期、登录确认、取消、读写和保活。
- `cargo test -p robotou --bin robotou -- quark` 覆盖插件入口、二维码解码、文件操作和挂载。真实 FUSE 测试另行运行。
- 真实账号验收需要用户在手机确认。测试时使用临时文件，核对两端读写后再卸载。
