<#
.SYNOPSIS
  Measures what Handy costs while it idles: CPU, memory and battery.

.DESCRIPTION
  Samples a running process every few seconds, writes the samples to a CSV file
  and prints a summary (min, avg, p95, max). It only reads: no settings, no
  history, no audio, and it starts and stops nothing.

  It works on any Handy session, so it can measure today's floor cost: start a
  hands-free session in an empty Notepad window, stay silent, and run this from
  another window.

  CPU is a percentage of the whole machine (100 = every logical processor busy);
  the summary also gives it as a percentage of one core. Memory is the process's
  working set and private bytes. Only the named process is measured: the overlay
  and the settings window draw in separate msedgewebview2.exe processes, which
  are not included.

  Ctrl+C stops early; the samples taken so far stay in the CSV file.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File voice\scripts\standby-cost.ps1 -Label silence -Minutes 10 -IntervalSeconds 5
#>
[CmdletBinding()]
param(
    # Names the run in the summary and the CSV file name: silence, podcast, ...
    [ValidatePattern('^[A-Za-z0-9_-]+$')]
    [string]$Label = 'run',

    # How long to sample.
    [ValidateRange(0.1, 1440)]
    [double]$Minutes = 10,

    # Time between samples. Reading the system CPU takes about a second of it.
    [ValidateRange(2, 300)]
    [int]$IntervalSeconds = 5,

    # The process to measure, without .exe. Every process with this name counts.
    [string]$ProcessName = 'handy',

    # Measure this one process instead of looking it up by name.
    [int]$ProcessId = 0,

    # Folder for the CSV file.
    [string]$OutDir = $env:TEMP
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$inv = [Globalization.CultureInfo]::InvariantCulture
$cores = [Environment]::ProcessorCount

function Format-Number($value, [string]$format) {
    if ($null -eq $value) { return '' }
    return ([double]$value).ToString($format, $inv)
}

# The processes measured: fixed at the start, so a restart ends the run instead
# of mixing two processes.
try {
    $targets = if ($ProcessId -gt 0) {
        @(Get-Process -Id $ProcessId)
    } else {
        @(Get-Process -Name $ProcessName)
    }
} catch {
    $what = if ($ProcessId -gt 0) { "process id $ProcessId" } else { "$ProcessName.exe" }
    throw "$what is not running. Start it first, then run this again."
}
$ids = @($targets | ForEach-Object { $_.Id })
$name = $targets[0].ProcessName

# Total CPU seconds and memory of the measured processes, or $null once one has
# exited.
function Read-Target {
    $cpu = 0.0; $workingSet = 0.0; $private = 0.0
    foreach ($id in $ids) {
        $p = Get-Process -Id $id -ErrorAction SilentlyContinue
        if ($null -eq $p) { return $null }
        if ($null -eq $p.TotalProcessorTime) {
            throw "Cannot read the CPU time of process $id. If it runs as administrator, run this as administrator too."
        }
        $cpu += $p.TotalProcessorTime.TotalSeconds
        $workingSet += $p.WorkingSet64 / 1MB
        $private += $p.PrivateMemorySize64 / 1MB
    }
    return [pscustomobject]@{ Cpu = $cpu; WorkingSet = $workingSet; Private = $private }
}

# Whole-machine CPU %. The counter name is localized, so on a Windows in another
# language this is skipped.
$script:counterWorks = $true
function Read-SystemCpu {
    if (-not $script:counterWorks) { return $null }
    try {
        return (Get-Counter '\Processor(_Total)\% Processor Time').CounterSamples[0].CookedValue
    } catch {
        $script:counterWorks = $false
        Write-Warning 'No system CPU counter on this Windows; that column stays empty.'
        return $null
    }
}

# Charge in percent and whether the laptop is plugged in; $null without a battery.
function Read-Battery {
    $b = Get-CimInstance Win32_Battery -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -eq $b) { return $null }
    return [pscustomobject]@{
        Percent = $b.EstimatedChargeRemaining
        OnAc    = $b.BatteryStatus -eq 2
    }
}

function Write-Stat([string]$title, [double[]]$values, [string]$format, [string]$unit) {
    $sorted = @($values | Sort-Object)
    $p95 = $sorted[[int][Math]::Ceiling(0.95 * $sorted.Count) - 1]
    $avg = ($sorted | Measure-Object -Average).Average
    '  {0,-22} {1,9} {2,9} {3,9} {4,9}  {5}' -f $title,
        (Format-Number $sorted[0] $format), (Format-Number $avg $format),
        (Format-Number $p95 $format), (Format-Number $sorted[-1] $format), $unit
}

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$csv = Join-Path $OutDir "standby-cost-$Label-$stamp.csv"
Set-Content -LiteralPath $csv -Encoding ASCII `
    -Value 'time,elapsed_s,cpu_percent_machine,cpu_percent_one_core,working_set_mb,private_mb,system_cpu_percent,battery_percent,on_ac'

"Measuring $name (PID $($ids -join ', ')) for $(Format-Number $Minutes '0.##') min, every $IntervalSeconds s. Ctrl+C stops early."
"CSV: $csv"

$samples = New-Object System.Collections.Generic.List[object]
$clock = [Diagnostics.Stopwatch]::StartNew()
$firstBattery = Read-Battery
$battery = $firstBattery
$before = Read-Target
$beforeAt = $clock.Elapsed.TotalSeconds
$ended = $null -eq $before
$count = [Math]::Max(1, [int][Math]::Floor($Minutes * 60 / $IntervalSeconds))

for ($i = 1; $i -le $count -and -not $ended; $i++) {
    # Sleep first, then read the system counter in the second before the sample.
    $due = $i * $IntervalSeconds
    $lead = if ($script:counterWorks) { 1.1 } else { 0 }
    $wait = $due - $lead - $clock.Elapsed.TotalSeconds
    if ($wait -gt 0) { Start-Sleep -Milliseconds ([int]($wait * 1000)) }
    $system = Read-SystemCpu
    $rest = $due - $clock.Elapsed.TotalSeconds
    if ($rest -gt 0) { Start-Sleep -Milliseconds ([int]($rest * 1000)) }

    $now = Read-Target
    $at = $clock.Elapsed.TotalSeconds
    if ($null -eq $now) { $ended = $true; break }
    $oneCore = 100 * ($now.Cpu - $before.Cpu) / ($at - $beforeAt)
    $battery = Read-Battery
    $sample = [pscustomobject]@{
        Machine = $oneCore / $cores; OneCore = $oneCore
        WorkingSet = $now.WorkingSet; Private = $now.Private; System = $system
    }
    $samples.Add($sample)
    Add-Content -LiteralPath $csv -Encoding ASCII -Value (@(
            (Get-Date).ToString('yyyy-MM-ddTHH:mm:ss', $inv)
            (Format-Number $at '0.0')
            (Format-Number $sample.Machine '0.000')
            (Format-Number $sample.OneCore '0.00')
            (Format-Number $sample.WorkingSet '0.0')
            (Format-Number $sample.Private '0.0')
            (Format-Number $sample.System '0.0')
            $(if ($battery) { $battery.Percent })
            $(if ($battery) { [int]$battery.OnAc })
        ) -join ',')
    $before = $now
    $beforeAt = $at
}

if ($ended) { Write-Warning "$name exited before the end; the summary covers the samples until then." }
if ($samples.Count -eq 0) { throw 'No samples were taken.' }

''
"Summary: $Label, $name, $($samples.Count) samples over $(Format-Number ($beforeAt / 60) '0.0') min, $cores logical processors"
'  {0,-22} {1,9} {2,9} {3,9} {4,9}' -f '', 'min', 'avg', 'p95', 'max'
Write-Stat 'CPU, whole machine' @($samples | ForEach-Object { $_.Machine }) '0.00' '%'
Write-Stat 'CPU, of one core' @($samples | ForEach-Object { $_.OneCore }) '0.0' '%'
Write-Stat 'Working set' @($samples | ForEach-Object { $_.WorkingSet }) '0.0' 'MB'
Write-Stat 'Private memory' @($samples | ForEach-Object { $_.Private }) '0.0' 'MB'
$systemValues = @($samples | Where-Object { $null -ne $_.System } | ForEach-Object { $_.System })
if ($systemValues.Count -gt 0) { Write-Stat 'System CPU (all apps)' $systemValues '0.0' '%' }
if ($firstBattery -and $battery) {
    $power = if ($battery.OnAc) { 'plugged in' } else { 'on battery' }
    "  Battery: $($firstBattery.Percent)% at the start, $($battery.Percent)% at the end ($power)"
}
"CSV: $csv"
