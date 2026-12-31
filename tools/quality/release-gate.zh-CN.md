# 发布质量与合规门禁

创建任何发布标签前，必须在已提交且干净的工作树中运行
`tools/quality/release-check.ps1`。完整门禁才能用于正式发布；
跳过参数只用于本地迭代，不能作为发布通过证明。

## 必需工具

- Python 3.9 或更高版本，用于 CLI 输出检查。
- Stable Rust 及当前发布平台需要的 target。
- `cargo-about` 0.9.2：

  ```text
  cargo install cargo-about --version 0.9.2 --locked --features cli
  ```

- `cargo-audit` 0.22.2：

  ```text
  cargo install cargo-audit --version 0.22.2 --locked
  ```

- Gitleaks 8.30.1。CI 会使用官方 Windows x64 归档并校验 SHA-256：
  `d29144deff3a68aa93ced33dddf84b7fdc26070add4aa0f4513094c8332afc4e`。

## 自动门禁

完整门禁包含：

- `cargo fmt --all -- --check`。
- 根工作区与 SQLite 扩展的 locked metadata。
- 按平台和实际 feature 生成的 `THIRD-PARTY-NOTICES.txt`、非 Rust
  分发内容跟踪清单，以及 SQLite 扩展包内声明的可重复生成校验；源码文件中的
  许可证注释会保留，但不会把无关的实现代码复制进清单。
- 两个 SQLite `.bts` 内容完全一致且与当前源码、锁文件、manifest、
  bindings、WASM、BT 许可证与 SQLite/rusqlite 声明一致。
- `tools/compliance/verify-rustsec-policy.ps1`：必须保持零漏洞，且实际
  informational advisory 集合必须与已审查的依赖路径、target、feature、
  复核日期和移除条件完全一致。
- `cargo test --locked` 和 `cargo test --locked --features desktop`。
- `cargo check --locked --workspace --all-targets --all-features`；工作区 lint 将
  warning 视为错误。
- Debug/Release CLI、当前平台桌面 Release、关键示例回归和性能基线。
- `tools/quality/build-desktop-release.ps1` 在编译桌面运行时时映射源码路径，并检查可执行文件中是否残留本机用户目录、源码目录、构建目录、Cargo 目录和 Rust 工具链目录。可在构建机上为同一脚本传入 `-VerifyOnly <文件>` 检查已打包的应用，无需重新编译。
- 通过 `git archive` 产生不含 Git 历史的干净公开导出树。
- Gitleaks 扫描导出文件树，并将 `.bts`/`.btr`/`.zip` 递归解包两层后
  再扫描。
- 归档必须包含程序、`README.md`、`README.zh-CN.md`、`LICENSE-APACHE`、
  `LICENSE-MIT`、`COPYRIGHT` 和该归档专属的 `THIRD-PARTY-NOTICES.txt`。

运行完整本地门禁：

```powershell
powershell -ExecutionPolicy Bypass -File tools/quality/release-check.ps1
```

仅本地迭代时可显式跳过高开销阶段：

```powershell
powershell -ExecutionPolicy Bypass -File tools/quality/release-check.ps1 -SkipDesktop -SkipBenchmarks
```

## 发布产物

GitHub 流水线会先生成许可证清单，再产生四个经过校验的 ZIP：

- `bt-windows-x64.zip`：`bt.exe` 和 `bt-app.exe`。
- `bt-linux-x64.zip`：静态链接 musl 的 `bt` 和 GNU `bt-app`。
- `bt-macos-arm64.zip`：Apple Silicon `bt` 和 `bt-app`。
- `bt-macos-x64.zip`：Intel `bt` 和 `bt-app`。

实际文件名会在 `.zip` 前包含 Cargo 包版本。每个归档中的清单只覆盖该归档
两个程序实际采用的 target 和 feature 依赖图。手动通过 `workflow_dispatch`
运行时，归档会作为流水线产物保留 30 天。推送与 Cargo 包版本完全一致、以
`v` 开头的标签（例如 `v1.1.3`）时，也会构建这些归档并发布到 GitHub
Release。普通分支推送不会触发该流水线。

## 长稳验证

普通发布窗口至少运行 10 分钟：

```powershell
powershell -ExecutionPolicy Bypass -File tools/quality/run-longrun.ps1 -Build -DurationMinutes 10
```

高风险 I/O、Web、网络、进程、Bytes 或桌面改动建议运行：

```powershell
powershell -ExecutionPolicy Bypass -File tools/quality/run-longrun.ps1 -Build -DurationMinutes 60 -IncludeNet
```

`target/quality/` 下的 JSON 只用作本地证据或 CI artifact，不得提交。

[English](release-gate.md)

## 语言回归检查

在 Windows 上运行 `python tools/quality/verify-language.py --bt target/perf/bt.exe` 检查指定的可执行文件。Linux 和 macOS 使用 `python3` 并去掉 `.exe`。本地发布门禁和各平台构建都会用实际发布的 CLI 执行这项检查，即使跳过示例或性能测试也会执行。

`tests/test.bt` 使用固定输入和本地加载文件测试语言语法及核心方法。检查器会将标准输出与 `tests/test.expected.txt`（UTF-8、LF）逐字节比较，遇到标准错误输出、非零退出码或超时会失败，也会对照虚拟机的方法清单检查用例遗漏。输出一致只能说明已执行的用例通过，错误场景和外部资源仍需独立测试。主动调整行为时应审核两个文件的对应行并一起提交。检查器不会自动更新预期输出。

## 本地性能迭代

### 桌面运行时

明确需要对比桌面程序体积或性能时，可使用可选的 `desktop-perf` 配置构建 `bt-app`。该配置使用 4 个代码生成单元，BT 和 JSON 处理优先优化速度，其余依赖优先优化体积。它关闭增量编译，采用与打包发布版一致的 panic 处理方式，Rust 出现意外 panic 时进程会终止。正式版的完整 LTO 保持关闭。日常开发仍使用默认开发配置，对外分发仍须经过正式发布门禁。

在 Windows 上，重新构建前先将基线运行时保存到独立目录，两侧使用相同的功能开关。使用 Node.js 20 或更高版本运行打包后的 WebView2 基准。常规测试使用 1,000 行表格和 10 万次循环，`--stress` 将负载提升至 10,000 行和 200 万次循环。第 0 轮（`round = 0`）用于预热。比较其余轮次时，按是否模拟后端等待（`heavy`）分别统计启动数据。对比不同编译配置时，应同时说明编译参数与源码变化。

```powershell
cargo build --locked --profile desktop-perf --features desktop,tauri/custom-protocol --bin bt-app
node tools/quality/benchmark-desktop.mjs baseline/bt-app.exe target/desktop-perf/bt-app.exe 8
node tools/quality/benchmark-desktop.mjs baseline/bt-app.exe target/desktop-perf/bt-app.exe 8 --stress
```

### 命令行和 Web

运行 `cargo build --locked --profile perf --bin bt` 构建优化后的性能测试 CLI，向基准脚本传入 `-BtPath target/perf/bt.exe`。这个增量配置对虚拟机优先优化速度，对依赖优先优化体积。release 配置仅用于正式发布。对照必须使用同一构建配置、机器、负载和并发数，并保留两个可执行文件的哈希及 JSON 报告。开发构建耗时不能推算生产吞吐量。基准脚本默认使用 `target/perf/bt`，`-Build` 执行 `cargo build --locked --profile perf --bin bt`；正式发布门禁仍显式传入 release 可执行文件。

```powershell
tools/quality/run-benchmarks.ps1 -SelfTest
tools/quality/run-benchmarks.ps1 -Build -Iterations 7 -WebConcurrency 1 -Output target/quality/performance-serial.json
tools/quality/run-benchmarks.ps1 -Iterations 7 -WebConcurrency 16 -WebRequests 1000 -Output target/quality/performance-concurrent.json
python tools/quality/verify-web-deadlines.py --bt target/perf/bt.exe
```

Unix 的验收可执行文件路径为 `target/perf/bt`。`WebConcurrency` 默认为 `1`，范围为 `1..256`；`WebRequests` 是全部并发请求的总数。Web 延迟样本记录单次请求，吞吐量使用完成请求数除以包含客户端测试开销的整个测量窗口耗时；CLI 耗时包含启动、编译和执行。`total_operations`、`total_elapsed_ms`、`web_concurrency` 和 `bt_sha256` 用于复核结果。任何 HTTP 错误都会让基准失败，不计入成功吞吐量。旧版 Web 吞吐计算会把结果乘以请求数，因此不能直接对比旧吞吐数值。
