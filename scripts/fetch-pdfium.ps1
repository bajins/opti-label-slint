<#
.SYNOPSIS
  下载开发/测试用的 pdfium 动态库（不提交仓库）。
.DESCRIPTION
  从 bblanchon/pdfium-binaries 下载与 pdfium-render 0.9.8 计划分发版本对齐的
  Chromium 8179 Windows x64 构建，解压后把 pdfium.dll 放到 data\pdfium。
  data\ 已在 .gitignore 中；脚本只用于本机开发，不参与构建与发布。
  下载 URL 未在本仓库自动化验证，首次使用请确认网络可达与版本存在。
  脚本兼容 Windows PowerShell 5.1（依赖系统自带 tar.exe 解压 tgz）。
.PARAMETER Version
  pdfium-binaries 的 Chromium 版本标签，默认 8179。
.PARAMETER TargetDir
  输出目录，默认 <仓库>\data\pdfium。
.PARAMETER KeepTemp
  保留 %TEMP%\ol-pdfium-<pid> 目录以便排查（默认清理）。
#>
[CmdletBinding()]
param(
    [string]$Version = '8179',
    [string]$TargetDir = '',
    [switch]$KeepTemp
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$repoRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($TargetDir)) {
    $TargetDir = Join-Path $repoRoot 'data\pdfium'
}
$TargetDir = [System.IO.Path]::GetFullPath($TargetDir)

$url = "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium%2F$Version/pdfium-win-x64.tgz"
$tempDir = Join-Path $env:TEMP "ol-pdfium-$PID"
$archive = Join-Path $tempDir 'pdfium-win-x64.tgz'
$extractDir = Join-Path $tempDir 'extract'

# Windows PowerShell 5.1 默认 TLS 1.0，GitHub 要求 TLS 1.2。
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

try {
    New-Item -ItemType Directory -Force -Path $tempDir | Out-Null
    New-Item -ItemType Directory -Force -Path $extractDir | Out-Null
    Write-Host "下载 $url"
    Invoke-WebRequest -Uri $url -OutFile $archive -UseBasicParsing
    if ((Get-Item -LiteralPath $archive).Length -le 0) {
        throw "下载文件为空：$archive"
    }

    $tar = Get-Command tar.exe -ErrorAction SilentlyContinue
    if ($null -eq $tar) {
        throw '缺少 tar.exe（Windows 10 1803+ 自带）'
    }
    & $tar.Source -xzf $archive -C $extractDir
    if ($LASTEXITCODE -ne 0) {
        throw "解压失败，tar 退出码 $LASTEXITCODE"
    }

    $dll = Get-ChildItem -LiteralPath $extractDir -Recurse -Filter 'pdfium.dll' |
        Select-Object -First 1
    if ($null -eq $dll) {
        throw "解压目录中未找到 pdfium.dll：$extractDir"
    }

    New-Item -ItemType Directory -Force -Path $TargetDir | Out-Null
    Copy-Item -LiteralPath $dll.FullName -Destination (Join-Path $TargetDir 'pdfium.dll') -Force
    Write-Host "已写入 $(Join-Path $TargetDir 'pdfium.dll')（Chromium $Version）"
    Write-Host '提示：设置 OL_PDFIUM_DIR 或直接运行 cargo test -p ol-print --test source_golden 启用 PDF 光源用例。'
} finally {
    if (-not $KeepTemp) {
        Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
