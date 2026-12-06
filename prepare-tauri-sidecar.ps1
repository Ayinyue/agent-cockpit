$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
if (-not $root) { $root = (Get-Location).Path }

$releaseCandidates = @(
    (Join-Path $root 'src-tauri\target-agent\release'),
    (Join-Path $root 'src-tauri\target\release')
)
$release = $releaseCandidates |
    Where-Object { Test-Path -LiteralPath (Join-Path $_ 'codex-shared-resume.exe') } |
    Sort-Object { (Get-Item -LiteralPath (Join-Path $_ 'codex-shared-resume.exe')).LastWriteTime } -Descending |
    Select-Object -First 1

if (-not $release) {
    $targetDir = $env:CARGO_TARGET_DIR
    if (-not $targetDir) { $targetDir = Join-Path $root 'src-tauri\target' }
    Push-Location (Join-Path $root 'src-tauri')
    try {
        cargo build --release --locked --bin codex-shared-resume --target-dir $targetDir
    } finally {
        Pop-Location
    }
    $release = Join-Path $targetDir 'release'
}

$adapter = Join-Path $release 'codex-shared-resume.exe'
if (-not (Test-Path -LiteralPath $adapter)) {
    throw "codex-shared-resume.exe not found after build: $adapter"
}

$triple = (& rustc -vV 2>$null | Select-String '^host:' | ForEach-Object { ($_ -split '\s+')[1] } | Select-Object -First 1)
if (-not $triple) { $triple = 'x86_64-pc-windows-msvc' }
$sidecarDir = Join-Path $root 'src-tauri\binaries'
New-Item -ItemType Directory -Path $sidecarDir -Force | Out-Null
$sidecar = Join-Path $sidecarDir ("codex-shared-resume-{0}.exe" -f $triple)
Copy-Item -LiteralPath $adapter -Destination $sidecar -Force
Write-Host ("tauri sidecar ready: {0}" -f $sidecar)
