# Guided browser-extension setup for Flit.
#
# Registers Flit's native-messaging host for its stable, pinned extension ID, opens the extension
# folder in Explorer, copies its path to the clipboard, and opens chrome://extensions in the
# selected browser(s). You only need to turn on Developer mode and click "Load unpacked" once.
#
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-browser-extension.ps1
#   ... -Browser chrome | brave | edge | all
param(
    [ValidateSet('chrome', 'brave', 'edge', 'all')]
    [string]$Browser = 'all'
)
$ErrorActionPreference = 'Stop'

function Find-FlitFolder {
    $candidates = @()
    if ($env:ProgramFiles) { $candidates += (Join-Path $env:ProgramFiles 'Flit') }
    if ($env:LOCALAPPDATA) { $candidates += (Join-Path $env:LOCALAPPDATA 'Programs\Flit') }
    $scriptDir = Split-Path -Parent $PSScriptRoot
    $candidates += (Join-Path $scriptDir 'dist\Flit')
    foreach ($dir in $candidates) {
        $exe = Join-Path $dir 'flit.exe'
        $ext = Join-Path $dir 'extension'
        if ((Test-Path $exe) -and (Test-Path (Join-Path $dir 'flit-host.exe')) -and (Test-Path $ext)) {
            return @{ Exe = $exe; Extension = $ext }
        }
    }
    throw "Flit was not found. Install Flit first or run scripts\package.ps1 so dist\Flit exists."
}

$flit = Find-FlitFolder
$flitExe = $flit.Exe
$extDir = (Resolve-Path $flit.Extension).Path

Write-Host "Registering the Flit browser host for the pinned extension ID..."
$register = Start-Process -FilePath $flitExe -ArgumentList '--register-browser-host' -Wait -PassThru -WindowStyle Hidden
if ($register.ExitCode -ne 0) { throw "Could not register the browser host (exit code $($register.ExitCode))." }

$extId = (Get-Content (Join-Path $extDir 'extension-id.txt') -ErrorAction SilentlyContinue | Select-Object -First 1)
if ($extId) { Write-Host "Pinned extension ID: $($extId.Trim())" }

# Make the folder easy to pick in the browser's folder chooser.
try { Set-Clipboard -Value $extDir } catch { }
Start-Process explorer.exe -ArgumentList "`"$extDir`""

$browsers = @{
    chrome = @(
        (Join-Path $env:LOCALAPPDATA 'Google\Chrome\Application\chrome.exe'),
        'C:\Program Files\Google\Chrome\Application\chrome.exe',
        'C:\Program Files (x86)\Google\Chrome\Application\chrome.exe'
    )
    brave = @(
        (Join-Path $env:LOCALAPPDATA 'BraveSoftware\Brave-Browser\Application\brave.exe'),
        'C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe',
        'C:\Program Files (x86)\BraveSoftware\Brave-Browser\Application\brave.exe'
    )
    edge = @(
        (Join-Path $env:LOCALAPPDATA 'Microsoft\Edge\Application\msedge.exe'),
        'C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe',
        'C:\Program Files\Microsoft\Edge\Application\msedge.exe'
    )
}
$targets = if ($Browser -eq 'all') { @('chrome', 'brave', 'edge') } else { @($Browser) }
$launched = 0
foreach ($name in $targets) {
    $exe = $browsers[$name] | Where-Object { Test-Path $_ } | Select-Object -First 1
    if ($exe) {
        Start-Process -FilePath $exe -ArgumentList 'chrome://extensions/'
        $launched++
        Write-Host "Opened $name extensions page."
    }
}
if ($launched -eq 0) {
    Write-Host "No selected browser was found. Open chrome://extensions (or brave://extensions) manually."
}

Write-Host ""
Write-Host "Finish in the browser (one time):" -ForegroundColor Cyan
Write-Host "  1. Turn on 'Developer mode' (top right)."
Write-Host "  2. Click 'Load unpacked'."
Write-Host "  3. Choose this folder (opened in Explorer and copied to your clipboard):"
Write-Host "     $extDir"
Write-Host ""
Write-Host "Flit's extension ID is fixed, so no ID needs to be copied into Flit. The native host is already registered."
