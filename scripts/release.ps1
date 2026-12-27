<#
.SYNOPSIS
  Build and package all hush Rust release zip archives (Full + Lite/nomcp across Windows, Linux, macOS) using cargo zigbuild.
.EXAMPLE
  pwsh -File scripts/release.ps1
  pwsh -File scripts/release.ps1 -OutDir dist -Version 2.0.0
#>
param(
    [string]$Version = "",
    [string]$OutDir  = "dist"
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot

try {
    # Ensure cargo and zig are on PATH (avoid rustup self-contained MinGW dlltool)
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    if (Test-Path $cargoBin) { $env:PATH = "$cargoBin;$env:PATH" }
    if (-not (Get-Command zig -ErrorAction SilentlyContinue)) {
        $zigDir = (Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet\Packages\zig.zig*\zig-x86_64-windows-*" -Directory -ErrorAction SilentlyContinue | Select-Object -First 1).FullName
        if ($zigDir) { $env:PATH = "$zigDir;$env:PATH" }
    }
    if (-not $env:CFLAGS) { $env:CFLAGS = "-Oz" }

    if (-not $Version) {
        $cargoToml = Get-Content -Raw (Join-Path $RepoRoot "Cargo.toml")
        if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
            $Version = $Matches[1]
        } else {
            $Version = "dev"
        }
    }

    $absOut = if ([System.IO.Path]::IsPathRooted($OutDir)) { $OutDir } else { Join-Path $RepoRoot $OutDir }
    if (Test-Path $absOut) { Remove-Item $absOut -Recurse -Force }
    New-Item -ItemType Directory -Path $absOut | Out-Null

    $targets = @(
        @{ OS = "windows"; Arch = "amd64"; RustTarget = "x86_64-pc-windows-gnu";       ZigTarget = "x86_64-pc-windows-gnu";          Ext = ".exe" },
        @{ OS = "windows"; Arch = "arm64"; RustTarget = "aarch64-pc-windows-gnullvm";  ZigTarget = "aarch64-pc-windows-gnullvm";     Ext = ".exe" },
        @{ OS = "linux";   Arch = "amd64"; RustTarget = "x86_64-unknown-linux-gnu";    ZigTarget = "x86_64-unknown-linux-gnu.2.28";  Ext = "" },
        @{ OS = "linux";   Arch = "arm64"; RustTarget = "aarch64-unknown-linux-gnu";   ZigTarget = "aarch64-unknown-linux-gnu.2.28"; Ext = "" },
        @{ OS = "darwin";  Arch = "amd64"; RustTarget = "x86_64-apple-darwin";         ZigTarget = "x86_64-apple-darwin";            Ext = "" },
        @{ OS = "darwin";  Arch = "arm64"; RustTarget = "aarch64-apple-darwin";        ZigTarget = "aarch64-apple-darwin";           Ext = "" }
    )
    $editions = @(
        @{ Suffix = "";       NoDefault = $false; Label = "http (full MCP)" },
        @{ Suffix = "-stdio"; NoDefault = $true;  Label = "stdio (local MCP)" }
    )

    $checksumLines = New-Object System.Collections.Generic.List[string]
    $summary = New-Object System.Collections.Generic.List[object]
    $skipped = New-Object System.Collections.Generic.List[string]

    foreach ($t in $targets) {
        foreach ($ed in $editions) {
            $stageName = "hush-v$Version-$($t.OS)-$($t.Arch)$($ed.Suffix)"
            $stageDir  = Join-Path $absOut $stageName
            $zipPath   = Join-Path $absOut "$stageName.zip"
            $binName   = "hush" + $t.Ext
            $binPath   = Join-Path $stageDir $binName

            New-Item -ItemType Directory -Path $stageDir | Out-Null

            $buildArgs = @("zigbuild", "--release", "--target", $t.ZigTarget)
            if ($ed.NoDefault) {
                $buildArgs += "--no-default-features"
            }

            Write-Host "Building $stageName ($($t.ZigTarget))..."
            & cargo @buildArgs
            if ($LASTEXITCODE -ne 0) {
                Write-Warning "Skipping $stageName (cargo zigbuild exited $LASTEXITCODE)"
                Remove-Item $stageDir -Recurse -Force -ErrorAction SilentlyContinue
                $skipped.Add("$stageName ($($t.ZigTarget))")
                continue
            }

            $builtBin = Join-Path $RepoRoot "target\$($t.RustTarget)\release\$binName"
            if (-not (Test-Path $builtBin)) {
                throw "expected binary not found: $builtBin"
            }

            Copy-Item $builtBin $binPath
            $binSize = (Get-Item $binPath).Length
            Copy-Item (Join-Path $RepoRoot "README.md") $stageDir
            Copy-Item (Join-Path $RepoRoot "AGENT_USAGE.md") $stageDir
            Copy-Item (Join-Path $RepoRoot "filters") (Join-Path $stageDir "filters") -Recurse

            Compress-Archive -Path (Join-Path $stageDir "*") -DestinationPath $zipPath -CompressionLevel Optimal
            Remove-Item $stageDir -Recurse -Force

            $zipItem = Get-Item $zipPath
            $hash = (Get-FileHash -Algorithm SHA256 -Path $zipPath).Hash.ToLowerInvariant()
            $checksumLines.Add("$hash  $stageName.zip")
            $summary.Add([PSCustomObject]@{
                Archive  = "$stageName.zip"
                Edition  = $ed.Label
                BinaryMB = [Math]::Round($binSize / 1MB, 2)
                ZipMB    = [Math]::Round($zipItem.Length / 1MB, 2)
            })
        }
    }

    $sumPath = Join-Path $absOut "SHA256SUMS.txt"
    Set-Content -Path $sumPath -Value ($checksumLines -join "`n") -Encoding UTF8

    Write-Output ""
    Write-Output "Packaged $($summary.Count) release archives into: $absOut"
    $summary | Format-Table -AutoSize
    if ($skipped.Count -gt 0) {
        Write-Output "Skipped ($($skipped.Count)): $($skipped -join ', ')"
    }
} finally {
    Pop-Location
}
