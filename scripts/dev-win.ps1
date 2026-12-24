<#
.SYNOPSIS
  Fast local Windows-only build script for lsh (builds only x86_64-pc-windows-gnu full + nomcp).
.EXAMPLE
  pwsh -NoProfile -File scripts/dev-win.ps1
  pwsh -NoProfile -File scripts/dev-win.ps1 -Test -Install
#>
param(
    [switch]$Test,
    [switch]$Install
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot

try {
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    if (Test-Path $cargoBin) { $env:PATH = "$cargoBin;$env:PATH" }
    if (-not (Get-Command zig -ErrorAction SilentlyContinue)) {
        $zigDir = (Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet\Packages\zig.zig*\zig-x86_64-windows-*" -Directory -ErrorAction SilentlyContinue | Select-Object -First 1).FullName
        if ($zigDir) { $env:PATH = "$zigDir;$env:PATH" }
    }
    if (-not $env:CFLAGS) { $env:CFLAGS = "-Oz" }

    $target = "x86_64-pc-windows-gnu"
    $binPath = Join-Path $RepoRoot "target\$target\release\lsh.exe"
    $rows = New-Object System.Collections.Generic.List[object]

    if ($Test) {
        Write-Host "Running Windows tests (full mcp)..."
        $bins = cargo zigbuild --tests --target $target --message-format=json |
            ConvertFrom-Json -ErrorAction SilentlyContinue |
            Where-Object { $_.reason -eq 'compiler-artifact' -and $_.executable -and $_.target.kind -contains 'test' } |
            Select-Object -ExpandProperty executable
        foreach ($b in $bins) {
            & $b
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        }

        Write-Host "Running Windows tests (nomcp)..."
        $bins2 = cargo zigbuild --tests --no-default-features --target $target --message-format=json |
            ConvertFrom-Json -ErrorAction SilentlyContinue |
            Where-Object { $_.reason -eq 'compiler-artifact' -and $_.executable -and $_.target.kind -contains 'test' } |
            Select-Object -ExpandProperty executable
        foreach ($b in $bins2) {
            & $b
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        }
    }

    # Build nomcp first, then full last so target/.../release/lsh.exe ends up as the full mcp build
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    Write-Host "Building windows-amd64-nomcp ($target)..."
    cargo zigbuild --release --target $target --no-default-features
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $nomcpSize = (Get-Item $binPath).Length
    $rows.Add([pscustomobject]@{
        Edition  = "lite (nomcp)"
        BinaryMB = [math]::Round($nomcpSize / 1MB, 2)
        Bytes    = $nomcpSize
        ElapsedS = [math]::Round($sw.Elapsed.TotalSeconds, 1)
    })

    $sw.Restart()
    Write-Host "Building windows-amd64 ($target)..."
    cargo zigbuild --release --target $target
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $fullSize = (Get-Item $binPath).Length
    $rows.Add([pscustomobject]@{
        Edition  = "full (mcp)"
        BinaryMB = [math]::Round($fullSize / 1MB, 2)
        Bytes    = $fullSize
        ElapsedS = [math]::Round($sw.Elapsed.TotalSeconds, 1)
    })

    Write-Host ""
    $rows | Format-Table -AutoSize

    if ($Install) {
        $dstDir = Join-Path $env:USERPROFILE ".local\bin"
        $dstFilters = Join-Path $dstDir "filters"
        New-Item -ItemType Directory -Force -Path $dstDir | Out-Null
        New-Item -ItemType Directory -Force -Path $dstFilters | Out-Null
        $dstBin = Join-Path $dstDir "lsh.exe"
        Copy-Item -Force $binPath $dstBin
        Copy-Item -Force (Join-Path $RepoRoot "filters\*.js") $dstFilters
        Write-Host ("Installed full build to {0} ({1:N2} MB) and filters to {2}" -f $dstBin, ($fullSize / 1MB), $dstFilters)
        & $dstBin version
    }
} finally {
    Pop-Location
}
