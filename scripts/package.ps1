# Builds release binaries and assembles a portable Flit folder under dist\Flit.
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File scripts\package.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    cargo build --release -p flit-app -p flit-host
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    foreach ($exe in 'flit.exe','flit-host.exe') {
        $exePath = Join-Path $root "target\release\$exe"
        $bytes = [IO.File]::ReadAllBytes($exePath)
        $text = [Text.Encoding]::ASCII.GetString($bytes)
        foreach ($dll in 'VCRUNTIME140.dll','VCRUNTIME140_1.dll','MSVCP140.dll') {
            if ($text.IndexOf($dll, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
                throw "$exe still links the dynamic CRT ($dll); crt-static is not taking effect"
            }
        }
    }
    $dist = Join-Path $root 'dist\Flit'
    if (Test-Path $dist) { Remove-Item -Recurse -Force $dist }
    New-Item -ItemType Directory -Path $dist | Out-Null
    Copy-Item (Join-Path $root 'target\release\flit.exe') $dist
    Copy-Item (Join-Path $root 'target\release\flit-host.exe') $dist
    Copy-Item (Join-Path $root 'LICENSE') $dist
    Copy-Item (Join-Path $root 'THIRD_PARTY_NOTICES.md') $dist
    Copy-Item (Join-Path $root 'README.md') $dist
    Copy-Item (Join-Path $root 'extension') (Join-Path $dist 'extension') -Recurse
    Write-Host "Portable build ready: $dist"
    Write-Host "Run: $dist\flit.exe"
} finally {
    Pop-Location
}
