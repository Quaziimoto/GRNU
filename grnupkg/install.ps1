# Installs grnupkg into ~/.cargo/bin (or $env:CARGO_INSTALL_ROOT\bin if set) on Windows.
#
#   .\install.ps1              build and install grnupkg
#   .\install.ps1 -Uninstall   remove grnupkg (your downloaded packages in ~/.grnupkg are kept)
#
# Packages that grnupkg installs are Linux programs, so on Windows only update, search,
# show, list and remove are useful. This is mainly for development.

param([switch]$Uninstall)

$ErrorActionPreference = 'Stop'
$repoUrl = 'https://github.com/Quaziimoto/GRNU.git'

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Error 'cargo was not found. Install Rust first: https://rustup.rs'
}

if ($Uninstall) {
    cargo uninstall grnupkg
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Write-Host 'grnupkg removed. Downloaded packages are still in ~/.grnupkg; delete that folder to remove them too.'
    exit 0
}

$manifest = Join-Path $PSScriptRoot 'Cargo.toml'
if ((Test-Path $manifest) -and (Select-String -Quiet -Pattern '^name = "grnupkg"' -Path $manifest)) {
    Write-Host "grnupkg: installing from $PSScriptRoot"
    cargo install --locked --force --path $PSScriptRoot
} else {
    Write-Host "grnupkg: installing from $repoUrl"
    cargo install --locked --force --git $repoUrl grnupkg
}
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

if ($env:CARGO_INSTALL_ROOT) { $binDir = Join-Path $env:CARGO_INSTALL_ROOT 'bin' }
elseif ($env:CARGO_HOME) { $binDir = Join-Path $env:CARGO_HOME 'bin' }
else { $binDir = Join-Path $HOME '.cargo\bin' }

Write-Host ''
if (Get-Command grnupkg -ErrorAction SilentlyContinue) {
    Write-Host 'grnupkg installed. Try: grnupkg apt search jq'
} else {
    Write-Host "grnupkg installed to $binDir, but that folder is not on your PATH."
    Write-Host 'Add it under Settings > System > About > Advanced system settings > Environment Variables, then open a new terminal.'
}
