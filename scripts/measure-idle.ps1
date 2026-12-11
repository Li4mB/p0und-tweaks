<#
.SYNOPSIS
  Measure the p0und agent's idle footprint against the budget.

.DESCRIPTION
  Finds the running p0und-agent process and samples its private bytes,
  working set and total CPU time every -IntervalSeconds for -Minutes.
  Each sample is appended to
    %LOCALAPPDATA%\p0und\results\idle-<yyyyMMdd-HHmmss>.csv
  (or <P0UND_DATA_DIR>\local\results\... when P0UND_DATA_DIR is set AND the agent
  was built with --features dev-data-dir or is a debug build; a normal release
  build ignores the variable). At the end it prints max private memory, CPU seconds used
  over the window, projected CPU seconds per hour and PASS/FAIL against the
  idle budget: private memory under 10 MB and under 1 s CPU per hour.

  Read-only: it only reads process counters of the agent and writes the CSV.

.EXAMPLE
  .\scripts\measure-idle.ps1 -Minutes 10
#>
[CmdletBinding()]
param(
    [ValidateRange(1, 1440)][int]$Minutes = 10,
    [ValidateRange(1, 3600)][int]$IntervalSeconds = 5
)

$ErrorActionPreference = 'Stop'
$inv = [System.Globalization.CultureInfo]::InvariantCulture
$budgetPrivateBytes = 10MB
$budgetCpuPerHour = 1.0

$procs = @(Get-Process -Name 'p0und-agent' -ErrorAction SilentlyContinue)
if ($procs.Count -eq 0) {
    Write-Error 'p0und-agent is not running.'
    exit 1
}
if ($procs.Count -gt 1) {
    Write-Warning ("{0} p0und-agent processes found; measuring PID {1}." -f $procs.Count, $procs[0].Id)
}
$p = $procs[0]

if ($env:P0UND_DATA_DIR) {
    $resultsDir = Join-Path (Join-Path $env:P0UND_DATA_DIR 'local') 'results'
} else {
    $resultsDir = Join-Path (Join-Path $env:LOCALAPPDATA 'p0und') 'results'
}
New-Item -ItemType Directory -Force -Path $resultsDir | Out-Null
$csv = Join-Path $resultsDir ('idle-{0}.csv' -f (Get-Date -Format 'yyyyMMdd-HHmmss'))
'timestamp,private_bytes,working_set,cpu_seconds_total' | Out-File -FilePath $csv -Encoding ascii

Write-Host ("Measuring p0und-agent PID {0} for {1} min every {2} s -> {3}" -f $p.Id, $Minutes, $IntervalSeconds, $csv)

$start = Get-Date
$end = $start.AddMinutes($Minutes)
$maxPrivate = [long]0
$firstCpu = $null
$lastCpu = $null
$firstTime = $null
$lastTime = $null
$samples = 0
$exited = $false

while ($true) {
    $p.Refresh()
    if ($p.HasExited) {
        $exited = $true
        Write-Warning 'p0und-agent exited during the measurement.'
        break
    }
    $now = Get-Date
    $private = [long]$p.PrivateMemorySize64
    $ws = [long]$p.WorkingSet64
    $cpu = $p.TotalProcessorTime.TotalSeconds
    $line = '{0},{1},{2},{3}' -f $now.ToString('o', $inv), $private, $ws, $cpu.ToString('0.000', $inv)
    $line | Out-File -FilePath $csv -Encoding ascii -Append

    if ($private -gt $maxPrivate) { $maxPrivate = $private }
    if ($null -eq $firstCpu) { $firstCpu = $cpu; $firstTime = $now }
    $lastCpu = $cpu
    $lastTime = $now
    $samples++

    if ($now -ge $end) { break }
    $sleepMs = [Math]::Min($IntervalSeconds * 1000, [Math]::Max(1, ($end - $now).TotalMilliseconds))
    Start-Sleep -Milliseconds ([int]$sleepMs)
}

if ($samples -lt 2) {
    Write-Error 'Not enough samples to compute CPU use.'
    exit 1
}

$elapsedHours = ($lastTime - $firstTime).TotalHours
$cpuUsed = $lastCpu - $firstCpu
$cpuPerHour = if ($elapsedHours -gt 0) { $cpuUsed / $elapsedHours } else { 0 }
$maxPrivateMb = $maxPrivate / 1MB

$memOk = $maxPrivate -lt $budgetPrivateBytes
$cpuOk = $cpuPerHour -lt $budgetCpuPerHour
$pass = $memOk -and $cpuOk -and -not $exited

Write-Host ''
Write-Host ('Samples:                   {0} over {1:N1} min' -f $samples, ($elapsedHours * 60))
Write-Host ('Max private memory:        {0:N2} MB (budget < 10 MB) {1}' -f $maxPrivateMb, $(if ($memOk) { 'ok' } else { 'OVER' }))
Write-Host ('CPU used over window:      {0:N3} s' -f $cpuUsed)
Write-Host ('Projected CPU per hour:    {0:N3} s (budget < 1 s) {1}' -f $cpuPerHour, $(if ($cpuOk) { 'ok' } else { 'OVER' }))
Write-Host ('CSV:                       {0}' -f $csv)
if ($pass) {
    Write-Host 'RESULT: PASS'
    exit 0
} else {
    Write-Host 'RESULT: FAIL'
    exit 1
}
