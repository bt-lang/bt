# Pending release notes

This file is the source of truth for user-visible changes that have not been published in a numbered BT release. Keep the English and Simplified Chinese sections equivalent. During a release, move every dated entry into the matching official website update page, then restore this file to this empty template.

## English

### 2026-12-31

- Desktop apps start faster by reusing URL matchers across commands with the same window permissions. The main window and screen overlay keep their separate access rules. Large tables passed to `bt.call()` and `bt.call_batch()` no longer require a full JSON copy on the window thread. The optional `desktop-perf` Cargo profile builds a smaller local desktop runtime than `perf` on Windows, while retaining the default extensions and FFI.

### 2026-12-30

- Reduced execution time for loops over JSON records, array callbacks with captured values, and small integer recursions. Repeated subproblems in eligible pure recursive functions can reuse results within a single call. Dynamic cases keep normal execution and error reporting.
- Reduced per-request setup and response copying for Web services. Entry files are still checked on each request, and session data remains isolated between requests.
- Static desktop apps can initialize their BT backend while the window is created. Opaque windows reveal content at page load. Packaged single-instance apps on Windows and Linux forward subsequent launches before running startup scripts. Repeated frontend asset reads use a bounded in-memory package cache.
- Desktop window commands remain responsive during slow `bt.call()` requests. Large text replies avoid redundant conversion, and incoming table rows can share column names in memory. Use `await window.bt.call_batch([{name: 'add', args: [1, 2]}])` to send 1–128 ordered calls in one trip. Execution stops at the first failure without rolling back earlier calls.

## 简体中文

### 2026-12-31

- 桌面应用启动时，具有相同窗口权限的命令复用网址匹配规则，缩短启动时间。主窗口与截屏遮罩仍各自保留独立的访问限制。向 `bt.call()` 和 `bt.call_batch()` 传入大表格时，窗口线程不再复制整份 JSON 数据。在 Windows 上，可选的 Cargo 配置 `desktop-perf` 可构建比 `perf` 更小的本地桌面运行时，保留默认的扩展和 FFI 功能。

### 2026-12-30

- 缩短了 JSON 对象数组遍历、带捕获变量的数组回调和小型整数递归的执行时间。符合条件的纯递归函数可在单次调用内复用重复子问题的计算结果。动态情况仍按常规方式执行并报告错误。
- 减少了 Web 服务每次请求的初始化开销和响应复制。每次请求仍会检查入口文件，会话数据继续按请求隔离。
- 静态桌面应用可在创建窗口时并行初始化 BT 后端。非透明窗口在页面加载完成时展示内容。Windows 和 Linux 单实例打包应用的后续启动在执行启动脚本之前转发参数。重复读取包内前端资源时使用有容量上限的内存缓存。
- 耗时的 `bt.call()` 不再阻塞桌面窗口命令。大段文本返回时减少了重复转换，传入的表格行可在内存中共享列名。使用 `await window.bt.call_batch([{name: 'add', args: [1, 2]}])` 可一次发送 1–128 个按顺序执行的调用。遇到首个错误时停止执行，之前已执行的调用不会回滚。
