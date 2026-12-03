# Runs grnupkg's tests on Windows.
#
#   .\scripts\test.ps1           unit tests for apt, dnf and aur, then the CLI tests
#   .\scripts\test.ps1 -Online   also runs update/search/show against the real mirrors
#
# The online checks use a temporary home folder, so your real ~/.grnupkg is untouched.
# install and run are not checked here: the packages are Linux programs. Use test.sh
# on Linux or WSL for those.

param([switch]$Online)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$failures = @()

function Invoke-Step($name, [scriptblock]$body) {
    Write-Host "`n=== $name ===" -ForegroundColor Cyan
    & $body
    if ($LASTEXITCODE -ne 0) {
        Write-Host "FAILED: $name" -ForegroundColor Red
        $script:failures += $name
    } else {
        Write-Host "ok: $name" -ForegroundColor Green
    }
}

foreach ($backend in 'apt', 'dnf', 'aur') {
    Invoke-Step "$backend unit tests" {
        Push-Location (Join-Path $root "third_repos\$backend")
        try { cargo test --quiet } finally { Pop-Location }
    }
}

Invoke-Step 'CLI tests' {
    Push-Location $root
    try { cargo test --quiet } finally { Pop-Location }
}

if ($Online) {
    Push-Location $root
    try { cargo build --quiet } finally { Pop-Location }
    $exe = Join-Path $root 'target\debug\grnupkg.exe'

    $home_dir = Join-Path ([IO.Path]::GetTempPath()) "grnupkg-online-$PID"
    New-Item -ItemType Directory -Force $home_dir | Out-Null
    $oldHome = $env:HOME
    $oldProfile = $env:USERPROFILE
    $env:HOME = $home_dir
    $env:USERPROFILE = $home_dir

    # Each check: arguments, and text the output must contain.
    $checks = @(
        @(@('apt', 'update'), 'done'),
        @(@('apt', 'search', 'jq'), 'jq'),
        @(@('apt', 'show', 'jq'), 'Package: jq'),
        @(@('dnf', 'update'), 'done'),
        @(@('dnf', 'search', 'htop'), 'htop'),
        @(@('dnf', 'show', 'htop'), 'Package: htop'),
        @(@('aur', 'update'), 'done'),
        @(@('aur', 'search', 'yay'), 'yay'),
        @(@('aur', 'show', 'yay'), 'Package: yay')
    )

    try {
        foreach ($check in $checks) {
            $cmdArgs = $check[0]
            $expect = $check[1]
            Invoke-Step "grnupkg $($cmdArgs -join ' ')" {
                $out = & $exe @cmdArgs | Out-String
                $code = $LASTEXITCODE
                if ($code -eq 0 -and -not $out.Contains($expect)) {
                    Write-Host "output did not contain '$expect':`n$out"
                    $global:LASTEXITCODE = 1
                } else {
                    $out -split "`n" | Select-Object -First 5 | Write-Host
                    $global:LASTEXITCODE = $code
                }
            }
        }
    } finally {
        $env:HOME = $oldHome
        $env:USERPROFILE = $oldProfile
        Remove-Item -Recurse -Force $home_dir -ErrorAction SilentlyContinue
    }
}

Write-Host ''
if ($failures.Count -gt 0) {
    Write-Host "$($failures.Count) step(s) failed:" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host "  - $_" -ForegroundColor Red }
    exit 1
}
Write-Host 'All steps passed.' -ForegroundColor Green
exit 0
