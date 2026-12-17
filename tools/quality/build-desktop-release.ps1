# Build the desktop runtime with portable source locations on every release platform.
[CmdletBinding()]
param(
    # Check an existing runtime or a packaged application without running Cargo build.
    [string]$VerifyOnly
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$previous = $env:CARGO_ENCODED_RUSTFLAGS
if ($VerifyOnly) { $VerifyOnly = (Resolve-Path -LiteralPath $VerifyOnly).Path }

# Search the raw image byte-for-byte, including unaligned Windows wide strings.
# Latin-1 preserves each byte as one character without decoding arbitrary binary data.
function Assert-PortableDesktopImage {
    param([string]$Path, [System.Collections.IDictionary]$Prefixes)
    $bytes = [Text.Encoding]::GetEncoding(28591)
    $image = $bytes.GetString([IO.File]::ReadAllBytes($Path)).Replace('\', '/')
    foreach ($prefix in $Prefixes.Keys) {
        foreach ($encoding in @([Text.Encoding]::UTF8, [Text.Encoding]::Unicode)) {
            $needle = $bytes.GetString($encoding.GetBytes($prefix)).Replace('\', '/')
            if ($image.Contains($needle)) {
                throw "The desktop image still contains a local build path ($($Prefixes[$prefix]))."
            }
        }
    }
    Write-Host "Verified portable source paths in $([IO.Path]::GetFileName($Path))."
}

Push-Location $root
try {
    $metadata = cargo metadata --locked --format-version 1 --no-deps | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw 'Cannot resolve Cargo output directories.' }
    $sysroot = rustc --print sysroot
    if ($LASTEXITCODE -ne 0) { throw 'Cannot resolve the active Rust toolchain.' }
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
    $target = $metadata.target_directory
    $exe = if ($env:OS -eq 'Windows_NT') { 'bt-app.exe' } else { 'bt-app' }
    $binary = Join-Path $target "release/$exe"

    # The last matching prefix wins. Cover dependencies, generated code and
    # imported standard library locations, including paths with spaces.
    $prefixes = [ordered]@{}
    $prefixes[$HOME] = '/home'
    $prefixes[$root] = '/bt'
    $prefixes[$target] = '/build'
    $prefixes[[IO.Path]::GetFullPath($cargoHome)] = '/cargo'
    $prefixes[$sysroot] = '/rust'
    if ($VerifyOnly) {
        Assert-PortableDesktopImage $VerifyOnly $prefixes
        return
    }
    $flags = @()
    if ($previous) { $flags += $previous.Split([char]31) }
    elseif ($env:RUSTFLAGS) { $flags += $env:RUSTFLAGS.Split(' ', [StringSplitOptions]::RemoveEmptyEntries) }
    foreach ($prefix in $prefixes.Keys) {
        $flags += "--remap-path-prefix=$prefix=$($prefixes[$prefix])"
    }
    $env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]31
    # Tauri's development context embeds the absolute configuration directory.
    cargo build --locked --release --features desktop,tauri/custom-protocol --bin bt-app
    if ($LASTEXITCODE -ne 0) { throw 'Desktop release build failed.' }

    Assert-PortableDesktopImage $binary $prefixes
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previous
    Pop-Location
}
