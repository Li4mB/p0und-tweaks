<#
.SYNOPSIS
  Installs p0und tweaks to C:\Program Files\p0und and registers the logon task.
  Self-elevates (UAC prompt). Use -Uninstall to remove everything it created.
#>
param([switch]$Uninstall, [switch]$NoStart)
$ErrorActionPreference = 'Stop'
$dest   = Join-Path $env:ProgramFiles 'p0und'
$src    = Join-Path $PSScriptRoot '..\target\release'
$taskName = 'p0und-agent'

$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole('Administrators')
if (-not $admin) {
    $argList = @('-NoProfile','-ExecutionPolicy','Bypass','-File',"`"$PSCommandPath`"")
    if ($Uninstall) { $argList += '-Uninstall' }
    if ($NoStart)   { $argList += '-NoStart' }
    Start-Process powershell -Verb RunAs -ArgumentList $argList
    return
}

try {
    if ($Uninstall) {
        & "$dest\p0und.exe" revert --all
        & "$dest\p0und.exe" uninstall --yes
        schtasks /End /TN $taskName 2>$null | Out-Null  # stops the agent; close the p0und window yourself first
        Remove-Item $dest -Recurse -Force -ErrorAction SilentlyContinue
        Write-Host 'Uninstalled. Per-user data in %LOCALAPPDATA%\p0und is kept.'
    } else {
        foreach ($f in 'p0und.exe','p0und-agent.exe','p0und-ui.exe') {
            if (-not (Test-Path (Join-Path $src $f))) { throw "Missing $f. Run: cargo build --release" }
        }
        schtasks /End /TN $taskName 2>$null | Out-Null  # stops the agent; close the p0und window yourself first
        New-Item -ItemType Directory -Force $dest | Out-Null
        foreach ($f in 'p0und.exe','p0und-agent.exe','p0und-ui.exe') { Copy-Item (Join-Path $src $f) $dest -Force }
        # Program Files is admin-writable only; keep it that way.
        & "$dest\p0und.exe" install --yes
        if ($LASTEXITCODE -ne 0) { throw 'p0und install failed' }
        if (-not $NoStart) { schtasks /Run /TN $taskName | Out-Null }
        Write-Host "Installed to $dest. Agent starts at every logon."
        & "$dest\p0und.exe" status
    }
} catch { Write-Host "ERROR: $_" -ForegroundColor Red }
Read-Host 'Press Enter to close'
