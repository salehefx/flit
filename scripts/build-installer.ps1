# Builds the portable folder and then compiles the per-user Inno Setup installer.
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-installer.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    $cargoToml = Join-Path $root 'Cargo.toml'
    $inWorkspacePackage = $false
    $appVersion = $null
    foreach ($line in Get-Content $cargoToml) {
        if ($line -match '^\s*\[(.+)\]\s*$') {
            $inWorkspacePackage = ($Matches[1].Trim() -eq 'workspace.package')
            continue
        }
        if ($inWorkspacePackage -and $line -match '^\s*version\s*=\s*"([^"]+)"\s*$') {
            $appVersion = $Matches[1]
            break
        }
    }
    if (-not $appVersion) {
        throw "Could not read [workspace.package] version from $cargoToml"
    }
    if ($appVersion -notmatch '^\d+\.\d+\.\d+$') {
        throw "Workspace version '$appVersion' must be three numeric components (major.minor.patch) to build the installer."
    }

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

    # ISCC.exe carries no useful file version info, so read the installed Inno Setup version
    # from the uninstall registry entries. The ISPP #error in flit.iss is the authoritative guard.
    $innoVersion = $null
    $uninstallRoots = @(
        'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*'
    )
    try {
        $foundVersions = Get-ItemProperty $uninstallRoots -ErrorAction SilentlyContinue |
            Where-Object { $_.DisplayName -like 'Inno Setup*' -and $_.DisplayVersion } |
            ForEach-Object {
                $raw = [string]$_.DisplayVersion
                $match = [regex]::Match($raw, '^\d+(\.\d+){1,2}')
                if ($match.Success) { [version]$match.Value }
            } | Sort-Object -Descending
        $innoVersion = $foundVersions | Select-Object -First 1
    } catch {
        $innoVersion = $null
    }
    if ($innoVersion -and (($innoVersion.Major -lt 6) -or (($innoVersion.Major -eq 6) -and ($innoVersion.Minor -lt 3)))) {
        throw "Inno Setup 6.3 or newer is required (found $innoVersion). The installer uses runasoriginaluser, which needs 6.3+."
    }

    Write-Host "Using Inno Setup compiler: $iscc ($innoVersion)"
    Write-Host "Building installer for Flit $appVersion"
    & $iscc "/DMyAppVersion=$appVersion" (Join-Path $root 'installer\flit.iss')
    if ($LASTEXITCODE -ne 0) { throw "Inno Setup compilation failed" }
    $setup = Join-Path $root "dist\installer\Flit-Setup-$appVersion.exe"
    if (-not (Test-Path $setup)) { throw "Installer was not produced: $setup" }
    $portableZip = Join-Path $root "dist\Flit-$appVersion-portable.zip"
    Compress-Archive -Path (Join-Path $root 'dist\Flit\*') -DestinationPath $portableZip -Force
    $checksumPath = Join-Path $root 'dist\SHA256SUMS.txt'
    $checksumLines = foreach ($file in @($setup, $portableZip)) {
        $hash = (Get-FileHash -Path $file -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $(Split-Path -Leaf $file)"
    }
    Set-Content -Path $checksumPath -Value $checksumLines -Encoding ascii
    Write-Host "Installer ready: $setup"
    Write-Host "Portable zip ready: $portableZip"
    Write-Host "Checksums ready: $checksumPath"
} finally {
    Pop-Location
}
