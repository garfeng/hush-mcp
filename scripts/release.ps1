<#
.SYNOPSIS
  Build and package all lsh release zip archives (Full + Lite/nomcp across Windows, Linux, macOS).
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
    if (-not $Version) {
        $clientText = Get-Content -Raw (Join-Path $RepoRoot "client.go")
        if ($clientText -match 'cliVersion\s*=\s*"([^"]+)"') {
            $Version = $Matches[1]
        } else {
            $Version = "dev"
        }
    }

    $absOut = if ([System.IO.Path]::IsPathRooted($OutDir)) { $OutDir } else { Join-Path $RepoRoot $OutDir }
    if (Test-Path $absOut) { Remove-Item $absOut -Recurse -Force }
    New-Item -ItemType Directory -Path $absOut | Out-Null

    $targets = @(
        @{ GOOS = "windows"; GOARCH = "amd64"; Ext = ".exe" },
        @{ GOOS = "windows"; GOARCH = "arm64"; Ext = ".exe" },
        @{ GOOS = "linux";   GOARCH = "amd64"; Ext = "" },
        @{ GOOS = "linux";   GOARCH = "arm64"; Ext = "" },
        @{ GOOS = "darwin";  GOARCH = "amd64"; Ext = "" },
        @{ GOOS = "darwin";  GOARCH = "arm64"; Ext = "" }
    )
    $editions = @(
        @{ Suffix = "";       Tags = "";      Label = "full (with MCP)" },
        @{ Suffix = "-nomcp"; Tags = "nomcp"; Label = "lite (no MCP)" }
    )

    $checksumLines = New-Object System.Collections.Generic.List[string]
    $summary = New-Object System.Collections.Generic.List[object]

    $env:CGO_ENABLED = "0"
    foreach ($t in $targets) {
        foreach ($ed in $editions) {
            $env:GOOS   = $t.GOOS
            $env:GOARCH = $t.GOARCH

            $stageName = "lsh-v$Version-$($t.GOOS)-$($t.GOARCH)$($ed.Suffix)"
            $stageDir  = Join-Path $absOut $stageName
            $zipPath   = Join-Path $absOut "$stageName.zip"
            $binPath   = Join-Path $stageDir ("lsh" + $t.Ext)

            New-Item -ItemType Directory -Path $stageDir | Out-Null

            $buildArgs = @("build", "-trimpath", "-ldflags", "-s -w")
            if ($ed.Tags) {
                $buildArgs += @("-tags", $ed.Tags)
            }
            $buildArgs += @("-o", $binPath, ".")

            & go @buildArgs
            if ($LASTEXITCODE -ne 0) {
                throw "go build failed for $stageName"
            }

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
                Archive    = "$stageName.zip"
                Edition    = $ed.Label
                BinaryMB   = [Math]::Round($binSize / 1MB, 2)
                ZipMB      = [Math]::Round($zipItem.Length / 1MB, 2)
            })
        }
    }

    $env:GOOS = ""
    $env:GOARCH = ""

    $sumPath = Join-Path $absOut "SHA256SUMS.txt"
    Set-Content -Path $sumPath -Value ($checksumLines -join "`n") -Encoding UTF8

    Write-Output ""
    Write-Output "Packaged $($summary.Count) release archives into: $absOut"
    $summary | Format-Table -AutoSize
} finally {
    Pop-Location
}
