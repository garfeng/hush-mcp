# hush-filter: cargo
<#
.SYNOPSIS
  Fast local Windows-only build script for hush (builds x86_64-pc-windows-gnu stdio + http).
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
    $binPath = Join-Path $RepoRoot "target\$target\release\hush.exe"
    $rows = New-Object System.Collections.Generic.List[object]

    if ($Test) {
        function Invoke-CargoTestBuild([string[]]$ExtraArgs) {
            $raw = & cargo zigbuild --tests --target $target --message-format=json @ExtraArgs
            $buildExit = $LASTEXITCODE
            $msgs = $raw | ConvertFrom-Json -ErrorAction SilentlyContinue
            $diagnostics = $msgs |
                Where-Object { $_.reason -eq 'compiler-message' -and $_.message.rendered } |
                ForEach-Object { $_.message.rendered }
            if ($buildExit -ne 0) {
                if ($diagnostics) {
                    $diagnostics | ForEach-Object { Write-Host $_ }
                } else {
                    $raw | ForEach-Object { Write-Host $_ }
                }
                exit $buildExit
            }
            if ($diagnostics) {
                $diagnostics | ForEach-Object { Write-Host $_ }
            }
            $bins = $msgs |
                Where-Object { $_.reason -eq 'compiler-artifact' -and $_.executable -and $_.target.kind -contains 'test' } |
                Select-Object -ExpandProperty executable
            if (-not $bins) {
                Write-Error "cargo zigbuild produced no test binaries."
                exit 1
            }
            return $bins
        }

        # Prune stale hashed test binaries from previous version bumps to keep target/ compact
        $debugDeps = Join-Path $RepoRoot "target\$target\debug\deps"
        if (Test-Path $debugDeps) {
            Get-ChildItem -Path $debugDeps -File -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -match '^(core_tests|mcp_tests|property_tests|hush)-[0-9a-f]+\.(exe|d|pdb)$' } |
                Remove-Item -Force -ErrorAction SilentlyContinue
        }

        $prevStatsFile = $env:HUSH_STATS_FILE
        $tmpStatsFile = Join-Path $env:TEMP "hush_test_stats_$PID.jsonl"
        $env:HUSH_STATS_FILE = $tmpStatsFile
        try {
            Write-Host "Running Windows tests (http full)..."
            $bins = Invoke-CargoTestBuild @()
            $failedExit = 0
            foreach ($b in $bins) {
                & $b
                if ($LASTEXITCODE -ne 0 -and $failedExit -eq 0) { $failedExit = $LASTEXITCODE }
            }
            if ($failedExit -ne 0) { exit $failedExit }

            Write-Host "Running Windows tests (stdio local)..."
            $bins2 = Invoke-CargoTestBuild @("--no-default-features")
            $failedExit = 0
            foreach ($b in $bins2) {
                & $b
                if ($LASTEXITCODE -ne 0 -and $failedExit -eq 0) { $failedExit = $LASTEXITCODE }
            }
            if ($failedExit -ne 0) { exit $failedExit }
        } finally {
            if ($null -eq $prevStatsFile) { Remove-Item Env:HUSH_STATS_FILE -ErrorAction SilentlyContinue }
            else { $env:HUSH_STATS_FILE = $prevStatsFile }
            Remove-Item -Force $tmpStatsFile -ErrorAction SilentlyContinue
        }
    }

    # Build stdio (local) first, then http (full) last so target/.../release/hush.exe ends up as the full http build
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    Write-Host "Building windows-amd64-stdio ($target)..."
    cargo zigbuild --release --target $target --no-default-features
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $stdioSize = (Get-Item $binPath).Length
    $rows.Add([pscustomobject]@{
        Edition  = "stdio (local)"
        BinaryMB = [math]::Round($stdioSize / 1MB, 2)
        Bytes    = $stdioSize
        ElapsedS = [math]::Round($sw.Elapsed.TotalSeconds, 1)
    })

    $sw.Restart()
    Write-Host "Building windows-amd64 ($target)..."
    cargo zigbuild --release --target $target
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $fullSize = (Get-Item $binPath).Length
    $rows.Add([pscustomobject]@{
        Edition  = "http (full)"
        BinaryMB = [math]::Round($fullSize / 1MB, 2)
        Bytes    = $fullSize
        ElapsedS = [math]::Round($sw.Elapsed.TotalSeconds, 1)
    })

    Write-Host ""
    $rows | Format-Table -AutoSize

    if ($Install) {
        $dstDir = Join-Path $env:USERPROFILE ".local\bin"
        New-Item -ItemType Directory -Force -Path $dstDir | Out-Null
        $dstBin = Join-Path $dstDir "hush.exe"
        Get-ChildItem -Path $dstDir -Filter "hush.exe.old*" -ErrorAction SilentlyContinue |
            Remove-Item -Force -ErrorAction SilentlyContinue
        $oldBin = "$dstBin.old.$PID"
        if (Test-Path $dstBin) {
            try { Copy-Item -Force $binPath $dstBin -ErrorAction Stop } catch {
                Move-Item -Force $dstBin $oldBin
                Copy-Item -Force $binPath $dstBin
                Remove-Item -Force $oldBin -ErrorAction SilentlyContinue
            }
        } else {
            Copy-Item -Force $binPath $dstBin
        }
        Write-Host ("Installed single-file build to {0} ({1:N2} MB)" -f $dstBin, ($fullSize / 1MB))
        & $dstBin version
    }
} finally {
    Pop-Location
}
