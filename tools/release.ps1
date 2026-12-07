# Publishes the version in Cargo.toml as a GitHub release, which installed copies
# then update to. Bump `version` in Cargo.toml first.
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)
$repo = (Select-String -Path src\update.rs -Pattern 'REPO: &str = "([^"]+)"').Matches[0].Groups[1].Value
$version = (Select-String -Path Cargo.toml -Pattern '^version = "([^"]+)"').Matches[0].Groups[1].Value
& "$PSScriptRoot\build-installer.ps1"
gh release create "v$version" dist\RustMedal-Setup.exe --repo $repo --title "Rust Medal $version" --notes "Rust Medal $version"
if ($LASTEXITCODE -ne 0) { throw 'Publishing failed' }
