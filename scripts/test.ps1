# Run the GPU library tests without inheriting runtime benchmark switches.
[CmdletBinding()]
param(
    [string]$Filter = '',
    [switch]$Exact,
    [ValidateRange(0, 1024)][int]$TestThreads = 0,
    [ValidateRange(1, 1000)][int]$Repeat = 1,
    [switch]$NoCapture
)

$ErrorActionPreference = 'Stop'
# Cargo's nonzero status is collected below rather than thrown by PowerShell 7.
$PSNativeCommandUseErrorActionPreference = $false
if ($Exact -and [string]::IsNullOrWhiteSpace($Filter)) {
    throw '-Exact requires -Filter.'
}

$root = Split-Path -Parent $PSScriptRoot
if (-not (Test-Path -LiteralPath (Join-Path $root 'Cargo.toml') -PathType Leaf)) {
    throw 'Install this script as scripts/test.ps1 inside the repository.'
}

$saved = @(Get-ChildItem Env: | Where-Object { $_.Name -like 'VICTORY_*' } | Select-Object Name, Value)
$cargoArgs = @('test', '--locked', '-p', 'victory-gpu', '--features', 'diagnostics', '--lib')
if ($Filter) { $cargoArgs += $Filter }
$cargoArgs += '--'
if ($Exact) { $cargoArgs += '--exact' }
if ($TestThreads -gt 0) { $cargoArgs += "--test-threads=$TestThreads" }
if ($NoCapture) { $cargoArgs += '--nocapture' }

$failed = 0
$exitCode = 0
Push-Location -LiteralPath $root
try {
    foreach ($entry in $saved) {
        Remove-Item -LiteralPath "Env:$($entry.Name)"
    }
    if (@(Get-ChildItem Env: | Where-Object { $_.Name -like 'VICTORY_*' }).Count -ne 0) {
        throw 'Could not clear all VICTORY_* variables.'
    }
    Write-Host "Clean GPU test environment: $($saved.Count) VICTORY_* variables temporarily removed."
    for ($i = 1; $i -le $Repeat; $i++) {
        Write-Host "CLEAN run $i/$Repeat"
        & cargo @cargoArgs
        $code = $LASTEXITCODE
        if ($code -ne 0) {
            $failed++
            if ($exitCode -eq 0) { $exitCode = $code }
        }
        Write-Host "Cargo exit code: $code"
    }
    Write-Host "Failed runs: $failed/$Repeat"
}
finally {
    try {
        foreach ($entry in $saved) {
            Set-Item -LiteralPath "Env:$($entry.Name)" -Value $entry.Value
        }
    }
    finally { Pop-Location }
}
exit $exitCode
