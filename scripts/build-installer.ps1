<#
.SYNOPSIS
  Builds target\installer\p0undUI-setup-<version>.exe.

  Needs Inno Setup 6 (winget install JRSoftware.InnoSetup --scope user) and
  the Rust toolchain. It builds; it does not install anything.
#>
param([switch]$SkipBuild)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
try {
    if (-not $SkipBuild) {
        cargo build --release -p p0und-ui -p p0und-agent -p p0und-cli
        if ($LASTEXITCODE -ne 0) { throw 'the release build failed (is p0undUI still open from target\release?)' }
    }
    foreach ($f in 'p0und-ui.exe', 'p0und-agent.exe', 'p0und.exe') {
        if (-not (Test-Path "target\release\$f")) { throw "target\release\$f is missing" }
    }
    $meta = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
    $version = ($meta.packages | Where-Object { $_.name -eq 'p0und-ui' }).version
    if (-not $version) { throw 'could not read the version' }

    $ico = Join-Path $root 'target\p0undui.ico'
    cargo run --quiet --release -p p0und-icon --example write_ico -- $ico
    if ($LASTEXITCODE -ne 0) { throw 'could not write the icon' }

    $iscc = @(
        "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe",
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
    ) | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $iscc) { throw 'Inno Setup 6 was not found. Install it with: winget install JRSoftware.InnoSetup --scope user' }

    & $iscc /Qp "/DAppVersion=$version" "/DSourceDir=$root\target\release" "/DIconFile=$ico" "$root\installer\p0undui.iss"
    if ($LASTEXITCODE -ne 0) { throw 'the installer did not compile' }

    $setup = Get-Item "target\installer\p0undUI-setup-$version.exe"
    $hash = (Get-FileHash $setup.FullName -Algorithm SHA256).Hash
    Write-Host ("Built {0} ({1:N0} bytes)" -f $setup.FullName, $setup.Length)
    Write-Host "SHA-256: $hash"
} finally {
    Pop-Location
}
