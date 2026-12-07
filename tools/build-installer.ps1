# Builds dist\RustMedal-Setup.exe. Run from anywhere.
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)
$cargo = if (Get-Command cargo -ErrorAction SilentlyContinue) { 'cargo' } else { "$env:USERPROFILE\.cargo\bin\cargo.exe" }
& $cargo build --release
if ($LASTEXITCODE -ne 0) { throw 'Build failed' }
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target\release\rust_medal.exe dist\RustMedal-Setup.exe -Force
Get-Item dist\RustMedal-Setup.exe | ForEach-Object { "{0}  ({1:N1} MB)" -f $_.FullName, ($_.Length / 1MB) }
