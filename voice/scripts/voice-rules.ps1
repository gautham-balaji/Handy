<#
.SYNOPSIS
  Turns the handy-voice rules, hands-free session mode, or Jarvis voice
  commands on or off in Handy's settings file.

.DESCRIPTION
  Sets settings.voice_rules_enabled (or, with -Session,
  settings.session_mode_enabled; with -Jarvis, settings.jarvis_enabled) in
  %APPDATA%\com.pais.handy\settings_store.json.
  Handy must not be running (it would overwrite the file). Makes a timestamped
  backup first, keeps every other key, and writes UTF-8 without a BOM.
  Stock Handy never writes either key. If it is missing, -On adds it (Handy
  reads a missing key as false) and -Off changes nothing.
  Session mode only starts with Toggle activation; -Session -On warns (and
  changes nothing else) when activation is set to something else.
  Jarvis commands send real keystrokes and mouse-wheel events; -Jarvis -On
  prints a reminder to follow the manual test plan first.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -On
.EXAMPLE
  powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Off
.EXAMPLE
  powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Session -On
.EXAMPLE
  powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Session -Off
.EXAMPLE
  powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Jarvis -On
.EXAMPLE
  powershell -ExecutionPolicy Bypass -File voice\scripts\voice-rules.ps1 -Jarvis -Off
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, ParameterSetName = 'On')]
    [switch]$On,

    [Parameter(Mandatory = $true, ParameterSetName = 'Off')]
    [switch]$Off,

    # Flip session_mode_enabled instead of voice_rules_enabled.
    [switch]$Session,

    # Flip jarvis_enabled (Jarvis voice commands) instead of voice_rules_enabled.
    [switch]$Jarvis,

    # Settings file to edit. Defaults to Handy's; override only for testing.
    [string]$SettingsPath = (Join-Path $env:APPDATA 'com.pais.handy\settings_store.json')
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if ($Session -and $Jarvis) {
    throw "Use -Session or -Jarvis, not both. Nothing changed."
}

$want = [bool]$On
$key = if ($Session) {
    'session_mode_enabled'
} elseif ($Jarvis) {
    'jarvis_enabled'
} else {
    'voice_rules_enabled'
}

# 1. Handy rewrites this file while running, so refuse instead of racing it.
$running = @(Get-Process -Name 'handy' -ErrorAction SilentlyContinue)
if ($running.Count -gt 0) {
    $ids = ($running | ForEach-Object { $_.Id }) -join ', '
    throw "Handy is running (handy.exe, PID $ids). Quit it from the tray icon (right-click > Quit), then run this again."
}

if (-not (Test-Path -LiteralPath $SettingsPath -PathType Leaf)) {
    throw "Settings file not found: $SettingsPath"
}

# 2. Parse and validate before touching anything.
$utf8NoBom = New-Object System.Text.UTF8Encoding $false
$raw = [System.IO.File]::ReadAllText($SettingsPath, $utf8NoBom)
try {
    $doc = $raw | ConvertFrom-Json
} catch {
    throw "Settings file is not valid JSON, nothing changed: $SettingsPath ($($_.Exception.Message))"
}

if ($null -eq $doc -or -not ($doc.PSObject.Properties.Name -contains 'settings')) {
    throw "Key path 'settings' not found in $SettingsPath. Nothing changed."
}
$settings = $doc.settings
if ($null -eq $settings -or $settings -isnot [System.Management.Automation.PSCustomObject]) {
    throw "'settings' in $SettingsPath is not a JSON object. Nothing changed."
}
# Session mode only starts with Toggle activation. Only a warning: this
# script never changes any key but $key.
if ($Session -and $want) {
    $activation = if ($settings.PSObject.Properties.Name -contains 'shortcut_activation') {
        $settings.shortcut_activation
    } else {
        '(missing, which Handy reads as hold_or_toggle)'
    }
    if ($activation -ne 'toggle') {
        Write-Warning "Activation is $activation. Session mode starts only with Toggle: set it in Handy's settings, then use the hotkey."
    }
}

if ($Jarvis -and $want) {
    Write-Warning "Jarvis commands send real keystrokes and mouse-wheel events. Test them as docs\JARVIS-TEST-PLAN.md says (a new Notepad window and a blank browser tab only). To turn them off, quit Handy and run this script with -Jarvis -Off."
}

$hasKey = $settings.PSObject.Properties.Name -contains $key
if ($hasKey) {
    $before = $settings.$key
    if ($before -isnot [bool]) {
        throw "settings.$key is '$before', not true/false. Nothing changed."
    }
    Write-Host "$key before: $($before.ToString().ToLower())"
    if ($before -eq $want) {
        Write-Host "$key after:  $($want.ToString().ToLower()) (already set, file not modified)"
        return
    }
} else {
    # Stock Handy never writes this key; a missing key means off.
    Write-Host "$key before: (missing, which Handy reads as false)"
    if (-not $want) {
        Write-Host "$key after:  false (already off: key missing, file not modified)"
        return
    }
}

# 3. Back up, then write.
$backup = "$SettingsPath.bak-$(Get-Date -Format 'yyyyMMdd-HHmmss')"
Copy-Item -LiteralPath $SettingsPath -Destination $backup
Write-Host "Backup: $backup"

if ($hasKey) {
    $settings.$key = $want
} else {
    $settings | Add-Member -NotePropertyName $key -NotePropertyValue $want
}
$json = ConvertTo-Json -InputObject $doc -Depth 100

# Re-read what is about to be written: it must still parse and hold the new value.
$check = $json | ConvertFrom-Json
if ($check.settings.$key -ne $want) {
    throw "Internal check failed; settings file left unchanged (backup at $backup)."
}

[System.IO.File]::WriteAllText($SettingsPath, $json, $utf8NoBom)
if (-not $hasKey) {
    Write-Host "Added missing key settings.$key = true"
}

# 4. Report the value as read back from disk.
$after = ([System.IO.File]::ReadAllText($SettingsPath, $utf8NoBom) | ConvertFrom-Json).settings.$key
Write-Host "$key after:  $($after.ToString().ToLower())"
