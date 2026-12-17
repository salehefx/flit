# Builds the portable folder and then compiles the per-user Inno Setup installer.
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-installer.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'package.ps1')
    if ($LASTEXITCODE -ne 0) { throw "portable packaging failed" }

    $isccCandidates = @(
        'C:\Program Files\Inno Setup 7\ISCC.exe',
        'C:\Program Files (x86)\Inno Setup 7\ISCC.exe',
        'C:\Program Files\Inno Setup 6\ISCC.exe',
        'C:\Program Files (x86)\Inno Setup 6\ISCC.exe'
    )
    $iscc = $isccCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $iscc) {
        $found = Get-ChildItem 'C:\Program Files*\Inno Setup*\ISCC.exe' -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($found) { $iscc = $found.FullName }
    }
    if (-not $iscc) { throw "ISCC.exe (Inno Setup) was not found. Install Inno Setup first." }

    Write-Host "Using Inno Setup compiler: $iscc"
    & $iscc (Join-Path $root 'installer\flit.iss')
    if ($LASTEXITCODE -ne 0) { throw "Inno Setup compilation failed" }
    $setup = Join-Path $root 'dist\installer\Flit-Setup-0.1.0.exe'
    if (-not (Test-Path $setup)) { throw "Installer was not produced: $setup" }
    Write-Host "Installer ready: $setup"
} finally {
    Pop-Location
}
