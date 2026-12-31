# Release quality and compliance gate

Run `tools/quality/release-check.ps1` from a clean, committed checkout before
creating any release tag. The complete gate is required for a formal release;
the skip switches are only for local iteration and do not qualify a build for
publication.

## Required tools

- Python 3.9 or later for the CLI output check.
- Stable Rust with the targets needed by the selected release platform.
- `cargo-about` 0.9.2, installed with:

  ```text
  cargo install cargo-about --version 0.9.2 --locked --features cli
  ```

- `cargo-audit` 0.22.2, installed with:

  ```text
  cargo install cargo-audit --version 0.22.2 --locked
  ```

- Gitleaks 8.30.1. CI verifies the official Windows x64 archive against SHA-256
  `d29144deff3a68aa93ced33dddf84b7fdc26070add4aa0f4513094c8332afc4e`.

## Automated release checks

The complete gate enforces:

- `cargo fmt --all -- --check`.
- Locked root and SQLite extension metadata.
- Reproducible platform- and feature-specific `THIRD-PARTY-NOTICES.txt`
  generation, the tracked non-Rust distribution inventory, and the tracked
  SQLite package notice. Source-file license comments are retained without
  copying unrelated implementation bodies into the notice.
- Matching, current SQLite `.bts` packages containing BT licenses, copyright,
  SQLite/rusqlite notices, source, lockfile, manifest, bindings, and WASM.
- `tools/compliance/verify-rustsec-policy.ps1`, which requires zero
  vulnerabilities and an exact match to the reviewed informational advisory
  set, dependency paths, targets, features, review dates, and removal criteria.
- `cargo test --locked` and `cargo test --locked --features desktop`.
- `cargo check --locked --workspace --all-targets --all-features`; warnings
  are denied by workspace lint configuration.
- Debug and release CLI builds, the platform desktop release build, critical example regressions, and the performance baseline.
- `tools/quality/build-desktop-release.ps1` builds the desktop runtime with portable source locations and checks the executable for local home, checkout, build, Cargo and Rust toolchain paths. Run the same script with `-VerifyOnly <file>` to check a packaged application on its build machine without recompiling.
- A clean `git archive` public export with no Git history.
- Gitleaks scans of the exported tracked tree and of `.bts`, `.btr`, and `.zip`
  contents expanded through two archive levels.
- Release archive contents: programs plus `README.md`, `README.zh-CN.md`,
  `LICENSE-APACHE`, `LICENSE-MIT`, `COPYRIGHT`, and the generated
  `THIRD-PARTY-NOTICES.txt` for that archive.

Run the complete local gate from PowerShell:

```powershell
powershell -ExecutionPolicy Bypass -File tools/quality/release-check.ps1
```

For a local iteration only, expensive stages can be skipped explicitly:

```powershell
powershell -ExecutionPolicy Bypass -File tools/quality/release-check.ps1 -SkipDesktop -SkipBenchmarks
```

## Release artifacts

The GitHub workflow generates notices before building and produces four
verified ZIP archives:

- `bt-windows-x64.zip`: `bt.exe` and `bt-app.exe`.
- `bt-linux-x64.zip`: statically linked musl `bt` and GNU `bt-app`.
- `bt-macos-arm64.zip`: Apple Silicon `bt` and `bt-app`.
- `bt-macos-x64.zip`: Intel `bt` and `bt-app`.

Archive names include the Cargo package version before `.zip`. Each archive
contains the notice generated from exactly the target and feature graphs used
by its two programs. A manual `workflow_dispatch` run keeps the archives as
workflow artifacts for 30 days. Pushing a `v`-prefixed tag that exactly matches
the Cargo package version, such as `v1.1.3`, also builds the archives and
publishes them in a GitHub Release. Ordinary branch pushes do not trigger the
workflow.

## Long-running validation

Run at least ten minutes for a normal release window:

```powershell
powershell -ExecutionPolicy Bypass -File tools/quality/run-longrun.ps1 -Build -DurationMinutes 10
```

For high-risk I/O, web, networking, process, bytes, or desktop changes:

```powershell
powershell -ExecutionPolicy Bypass -File tools/quality/run-longrun.ps1 -Build -DurationMinutes 60 -IncludeNet
```

Generated quality JSON under `target/quality/` is local evidence or a CI
artifact and must not be committed.

[Simplified Chinese](release-gate.zh-CN.md)

## Language regression check

Run `python tools/quality/verify-language.py --bt target/perf/bt.exe` to check a specific Windows binary. On Linux and macOS use `python3` and omit `.exe`. Both the local release gate and each platform build run this check with the actual release CLI, even if examples or benchmarks are skipped.

`tests/test.bt` exercises language syntax and core methods using fixed inputs and local include fixtures. The checker compares stdout byte for byte against `tests/test.expected.txt` (UTF-8, LF), rejects stderr, nonzero status and timeouts, and checks the VM method lists for missing cases. A matching transcript only covers the cases exercised. Keep error tests and integration tests for external resources separate. When behavior changes intentionally, review the affected lines in both files and commit them together. The checker never updates expected output.

## Local performance iteration

### Desktop runtime

For an explicit desktop size or performance comparison, build `bt-app` with the optional `desktop-perf` profile. It uses four code generation units, optimizes BT and JSON processing for speed, and prioritizes size for other dependencies. It disables incremental compilation and uses the same abort-on-panic behavior as packaged releases. An unexpected Rust panic ends the process. The full release LTO pass remains disabled. Keep using the default development build for normal edits and the release gate for distribution.

On Windows, save the baseline runtime in a separate directory before rebuilding. Use the same features on both sides. Run the packaged WebView2 benchmarks with Node.js 20 or newer. The normal run uses 1,000 rows and 100,000 loop iterations. `--stress` increases these to 10,000 rows and 2,000,000 iterations. The first round (`round = 0`) warms up the applications. Compare the remaining rounds, splitting startup results by the simulated backend delay (`heavy`). If comparing different profiles, report the compiler changes alongside the source changes.

```powershell
cargo build --locked --profile desktop-perf --features desktop,tauri/custom-protocol --bin bt-app
node tools/quality/benchmark-desktop.mjs baseline/bt-app.exe target/desktop-perf/bt-app.exe 8
node tools/quality/benchmark-desktop.mjs baseline/bt-app.exe target/desktop-perf/bt-app.exe 8 --stress
```

### CLI and Web

Build the optimized performance CLI with `cargo build --locked --profile perf --bin bt` and pass `-BtPath target/perf/bt.exe` to the benchmark script. This incremental profile optimizes the VM for speed and dependencies for size. Keep the release profile for formal releases. Compare the same profile, machine, workload and concurrency, and keep both executable hashes and JSON reports. Development timings do not predict production throughput. The benchmark script defaults to `target/perf/bt`; `-Build` runs `cargo build --locked --profile perf --bin bt`. Formal release gates continue to pass the release executable explicitly.

```powershell
tools/quality/run-benchmarks.ps1 -SelfTest
tools/quality/run-benchmarks.ps1 -Build -Iterations 7 -WebConcurrency 1 -Output target/quality/performance-serial.json
tools/quality/run-benchmarks.ps1 -Iterations 7 -WebConcurrency 16 -WebRequests 1000 -Output target/quality/performance-concurrent.json
python tools/quality/verify-web-deadlines.py --bt target/perf/bt.exe
```

Use `target/perf/bt` for the acceptance executable on Unix. `WebConcurrency` defaults to `1` and accepts `1..256`; `WebRequests` counts all requests across workers. Web latency samples measure individual requests; throughput divides completed requests by the complete measured wall-time window, including client harness overhead. CLI timings include startup, compilation and execution. `total_operations`, `total_elapsed_ms`, `web_concurrency` and `bt_sha256` make reports auditable. Any HTTP error fails the benchmark instead of being counted as successful throughput. The old Web throughput calculation multiplied results by the request count; older throughput values are not comparable.
