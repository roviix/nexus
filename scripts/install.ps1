<#
.SYNOPSIS
  Roviix Nexus Windows 一行安装脚本。

.DESCRIPTION
  从 GitHub Releases 自动拉取最新版 Nexus Windows 64 位安装包，校验 SHA256 后启动安装程序。

.EXAMPLE
  irm https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.ps1 | iex

.EXAMPLE
  & ([scriptblock]::Create((irm https://raw.githubusercontent.com/roviix/nexus/main/scripts/install.ps1))) -Version v0.10.2 -Silent
#>
[CmdletBinding()]
param(
  [string]$Version = $env:NEXUS_VERSION,
  [string]$Repo = $(if ($env:NEXUS_REPO) { $env:NEXUS_REPO } else { "roviix/nexus" }),
  [string]$Mirror = $env:NEXUS_MIRROR,
  [switch]$Silent,
  [switch]$DryRun
)

$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

function Resolve-DownloadUrl([string]$RawUrl) {
  if ([string]::IsNullOrWhiteSpace($Mirror)) {
    return $RawUrl
  }
  return "{0}/{1}" -f $Mirror.TrimEnd('/'), $RawUrl
}

function Resolve-ReleaseVersion {
  if (-not [string]::IsNullOrWhiteSpace($Version)) {
    return $Version.Trim().TrimStart('v')
  }
  $headers = @{
    "Accept"     = "application/vnd.github+json"
    "User-Agent" = "Nexus-Installer"
  }
  try {
    $latest = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers $headers
    if ($latest.tag_name) {
      return ([string]$latest.tag_name).TrimStart('v')
    }
  } catch {
    # 最新可能仅有 prerelease，回退查列表第一条。
  }
  $list = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases?per_page=1" -Headers $headers
  if ($list -and $list.Count -gt 0 -and $list[0].tag_name) {
    return ([string]$list[0].tag_name).TrimStart('v')
  }
  throw "无法从 GitHub 获取 $Repo 的最新版本号，请通过 -Version v0.10.2 手动指定。"
}

$ver = Resolve-ReleaseVersion
$tag = "v$ver"
$installerName = "Nexus_${ver}_Windows_x64-setup.exe"
$baseUrl = "https://github.com/$Repo/releases/download/$tag"
$installerUrl = Resolve-DownloadUrl "$baseUrl/$installerName"
$sumsUrl = Resolve-DownloadUrl "$baseUrl/SHA256SUMS"

Write-Host "Roviix Nexus Windows 安装器" -ForegroundColor Cyan
Write-Host "  版本：$tag（Windows x64）"
Write-Host "  下载地址：$installerUrl"

if ($DryRun) {
  Write-Host "（DryRun 模式：未实际下载与安装）" -ForegroundColor Yellow
  return
}

$tempDir = Join-Path ([IO.Path]::GetTempPath()) ("nexus-install-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tempDir -Force | Out-Null

try {
  $installerPath = Join-Path $tempDir $installerName
  $sumsPath = Join-Path $tempDir "SHA256SUMS"

  Write-Host "▶ 正在下载安装包..."
  Invoke-WebRequest -Uri $installerUrl -OutFile $installerPath -UseBasicParsing

  $verified = $false
  try {
    Invoke-WebRequest -Uri $sumsUrl -OutFile $sumsPath -UseBasicParsing
    $expected = $null
    foreach ($line in (Get-Content -Path $sumsPath)) {
      if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
        if ($Matches[2] -eq $installerName) {
          $expected = $Matches[1].ToLowerInvariant()
          break
        }
      }
    }
    if ($expected) {
      $actual = (Get-FileHash -Path $installerPath -Algorithm SHA256).Hash.ToLowerInvariant()
      if ($actual -ne $expected) {
        throw "SHA256 校验失败！预期 $expected，实际 $actual。"
      }
      $verified = $true
      Write-Host "✔ SHA256 校验通过" -ForegroundColor Green
    }
  } catch {
    if ($_.Exception.Message -like "SHA256 校验失败*") {
      throw
    }
    Write-Host "· 未找到 SHA256SUMS，跳过校验" -ForegroundColor DarkGray
  }

  Write-Host "▶ 启动安装程序..."
  if ($Silent) {
    $proc = Start-Process -FilePath $installerPath -ArgumentList "/S" -Wait -PassThru
    if ($proc.ExitCode -ne 0) {
      throw "静默安装退出码异常：$($proc.ExitCode)"
    }
    Write-Host "✔ Roviix Nexus $tag 安装完成！" -ForegroundColor Green
  } else {
    Start-Process -FilePath $installerPath -Wait
    Write-Host "✔ 安装流程已结束。" -ForegroundColor Green
  }
} finally {
  Remove-Item -Path $tempDir -Recurse -Force -ErrorAction SilentlyContinue
}
