$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
if (-not $root) { $root = (Get-Location).Path }
$pre = Join-Path $root 'pre_deploy.ps1'
if (-not (Test-Path -LiteralPath $pre)) { throw 'pre_deploy.ps1 is missing' }
& powershell.exe -NoProfile -ExecutionPolicy Bypass -File $pre
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$bin = Join-Path $root 'bin'
$releaseCandidates = @(
    (Join-Path $root 'src-tauri\target-agent\release'),
    (Join-Path $root 'src-tauri\target\release')
)
$release = $releaseCandidates |
    Where-Object { Test-Path -LiteralPath (Join-Path $_ 'agent-cockpit.exe') } |
    Sort-Object { (Get-Item -LiteralPath (Join-Path $_ 'agent-cockpit.exe')).LastWriteTime } -Descending |
    Select-Object -First 1
if (-not $release) { Write-Error 'build output missing: neither target-agent\release nor target\release contains agent-cockpit.exe'; exit 1 }
$src = Join-Path $release 'agent-cockpit.exe'
Write-Host ("release: {0}" -f $release)

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$target = Join-Path $bin 'AgentCockpit.exe'
if (Test-Path $target) {
    $bak = Join-Path $bin ("AgentCockpit.exe.bak-{0}-pre-astudio" -f $stamp)
    Move-Item -Path $target -Destination $bak -Force
}
Copy-Item -Path $src -Destination $target -Force
$adapterSource = Join-Path $release 'codex-shared-resume.exe'
if (-not (Test-Path -LiteralPath $adapterSource)) { throw 'Shared resume adapter build is missing' }
$triple = (& rustc -vV 2>$null | Select-String '^host:' | ForEach-Object { ($_ -split '\s+')[1] } | Select-Object -First 1)
if (-not $triple) { $triple = 'x86_64-pc-windows-msvc' }
$sidecarDir = Join-Path $root 'src-tauri\binaries'
New-Item -ItemType Directory -Path $sidecarDir -Force | Out-Null
$sidecar = Join-Path $sidecarDir ("codex-shared-resume-{0}.exe" -f $triple)
Copy-Item -LiteralPath $adapterSource -Destination $sidecar -Force
Write-Host ("sidecar: {0}" -f $sidecar)
foreach ($directory in @($bin, (Join-Path $env:USERPROFILE '.agent-cockpit\bin'))) {
    New-Item -ItemType Directory -Path $directory -Force | Out-Null
    $adapterTarget = Join-Path $directory 'codex-shared-resume.exe'
    if (Test-Path -LiteralPath $adapterTarget) { Move-Item -LiteralPath $adapterTarget -Destination ($adapterTarget + '.bak-' + $stamp) }
    Copy-Item -LiteralPath $adapterSource -Destination $adapterTarget
}

Get-Process -Name AgentCockpit -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 400
# The deploy shell can belong to Codex's Store package. Ask the existing desktop
# shell to launch our portable app so it does not inherit that package identity.
$desktopShell = New-Object -ComObject Shell.Application
$desktopHwnd = 0
$desktop = $desktopShell.Windows().FindWindowSW(0, 0, 8, [ref]$desktopHwnd, 1)
if (-not $desktop -or -not $desktopHwnd -or [IO.Path]::GetFileName($desktop.FullName) -ine 'explorer.exe') {
    throw 'The existing Explorer desktop broker could not be confirmed'
}
# A newly created Shell.Application object can retain the caller's Store token.
# The desktop view's Application is the automation proxy of the existing shell.
$desktop.Document.Application.ShellExecute($target, '', $bin, 'open', 0)
$deadline = [DateTime]::UtcNow.AddSeconds(12)
do {
    Start-Sleep -Milliseconds 300
    $p = Get-Process -Name AgentCockpit -ErrorAction SilentlyContinue
} while (-not $p -and [DateTime]::UtcNow -lt $deadline)
if (-not $p) { Write-Error 'new instance did not start'; exit 1 }
Write-Host ("deployed: {0} (pid {1})" -f $target, ($p.Id -join ','))
