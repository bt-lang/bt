param(
    [string]$TargetDirectory = ""
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = "Stop"
if ($env:OS -ne "Windows_NT") {
    throw "This isolated registry acceptance test requires Windows."
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
if ([string]::IsNullOrWhiteSpace($TargetDirectory)) {
    if ([string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
        $TargetDirectory = Join-Path $repoRoot "target"
    } else {
        $TargetDirectory = $env:CARGO_TARGET_DIR
    }
}
if (-not [System.IO.Path]::IsPathRooted($TargetDirectory)) {
    $TargetDirectory = Join-Path $repoRoot $TargetDirectory
}
# Cargo must select host and target artifacts itself. A package ID can
# represent multiple feature sets and build contexts in the same graph.
& cargo run --manifest-path (Join-Path $repoRoot "Cargo.toml") --locked --no-default-features --example verify-user-install-windows --target-dir $TargetDirectory
if ($LASTEXITCODE -ne 0) { throw "Windows installer acceptance harness failed." }
