<#
.SYNOPSIS
  生成 P3c 线协议 Java Golden 夹具（只读源项目，临时产物仅写 %TEMP%）。
.DESCRIPTION
  从源项目未混淆的 target\classes 与 fat jar 的 BOOT-INF/lib 解压依赖，
  编译 tools\java-golden\PrintWireGoldenGen.java，用 Spring Boot 自动配置的
  tools.jackson.databind.ObjectMapper 序列化 ConnectTestResult、PrintTaskResult、
  PrintRequest 样例并调用 ContentCodec.decodeText。运行两次比较输出树，
  结果写入 crates\ol-print\tests\fixtures\wire 并生成 MANIFEST.sha256。
  使用 -Verify 时只校验（不改写仓库 fixtures）：比较两次输出、与仓库夹具/MANIFEST
  的一致性。脚本兼容 Windows PowerShell 5.1。
.PARAMETER SourceRoot
  源 Java 项目根目录（只读），默认 E:\projects\opti-label。
.PARAMETER OutDir
  输出目录，默认 <仓库>\crates\ol-print\tests\fixtures\wire。
.PARAMETER Verify
  只校验不覆盖仓库文件。
.PARAMETER KeepTemp
  保留 %TEMP%\ol-p3c-golden-<pid> 目录以便排查（默认清理）。
#>
[CmdletBinding()]
param(
    [string]$SourceRoot = 'E:\projects\opti-label',
    [string]$OutDir = '',
    [switch]$Verify,
    [switch]$KeepTemp
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0

$repoRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $repoRoot 'crates\ol-print\tests\fixtures\wire'
}
$SourceRoot = [System.IO.Path]::GetFullPath($SourceRoot)
$OutDir = [System.IO.Path]::GetFullPath($OutDir)
$manifestPath = Join-Path $OutDir 'MANIFEST.sha256'
$javaSource = Join-Path $repoRoot 'tools\java-golden\PrintWireGoldenGen.java'
$sourceClasses = Join-Path $SourceRoot 'target\classes'
$shadedJar = Join-Path $SourceRoot 'target\opti-label-1.0.0-shaded.jar'

# 仓库夹具目录内不参与生成与哈希比对的说明文档
$nonFixtureFiles = @('README.md', 'MANIFEST.sha256')

function Get-TreeHashes {
    param(
        [string]$Root,
        [string[]]$Exclude = @()
    )
    $result = @{}
    if (-not (Test-Path -LiteralPath $Root)) {
        return $result
    }
    $base = [System.IO.Path]::GetFullPath($Root).TrimEnd('\') + '\'
    $files = Get-ChildItem -LiteralPath $Root -Recurse -File | Sort-Object FullName
    foreach ($file in $files) {
        $full = [System.IO.Path]::GetFullPath($file.FullName)
        $rel = $full.Substring($base.Length).Replace('\', '/')
        if ($Exclude -contains $rel) {
            continue
        }
        $hash = (Get-FileHash -LiteralPath $full -Algorithm SHA256).Hash.ToLowerInvariant()
        $result[$rel] = $hash
    }
    return $result
}

function Assert-TreeEqual {
    param(
        [string]$Label,
        [hashtable]$Expected,
        [hashtable]$Actual
    )
    $problems = New-Object System.Collections.Generic.List[string]
    foreach ($key in ($Expected.Keys | Sort-Object)) {
        if (-not $Actual.ContainsKey($key)) {
            $problems.Add("缺少文件: $key")
        } elseif ($Actual[$key] -ne $Expected[$key]) {
            $problems.Add("哈希不一致: $key ($($Expected[$key]) != $($Actual[$key]))")
        }
    }
    foreach ($key in ($Actual.Keys | Sort-Object)) {
        if (-not $Expected.ContainsKey($key)) {
            $problems.Add("多余文件: $key")
        }
    }
    if ($problems.Count -gt 0) {
        $detail = ($problems | Select-Object -First 30) -join "`n"
        throw "$Label 不一致（共 $($problems.Count) 项）:`n$detail"
    }
}

function Get-ManifestMap {
    param(
        [string]$ManifestFile
    )
    $map = @{}
    foreach ($line in (Get-Content -LiteralPath $ManifestFile -Encoding UTF8)) {
        if ([string]::IsNullOrWhiteSpace($line)) {
            continue
        }
        $match = [regex]::Match($line, '^([0-9a-f]{64})  (.+)$')
        if (-not $match.Success) {
            throw "MANIFEST 行格式非法: $line"
        }
        $rel = $match.Groups[2].Value
        if ($map.ContainsKey($rel)) {
            throw "MANIFEST 路径重复: $rel"
        }
        $map[$rel] = $match.Groups[1].Value
    }
    return $map
}

function Test-PathWithin {
    param(
        [string]$Path,
        [string]$Root
    )
    $rootFull = [System.IO.Path]::GetFullPath($Root).TrimEnd('\') + '\'
    $pathFull = [System.IO.Path]::GetFullPath($Path).TrimEnd('\') + '\'
    return $pathFull.StartsWith($rootFull, [System.StringComparison]::OrdinalIgnoreCase)
}

function Get-SourceGitStatus {
    param(
        [string]$Root,
        [string]$Phase
    )
    $output = ''
    try {
        $output = & git -C $Root status --porcelain 2>$null
    } catch {
        throw "读取源项目 git status 失败（$Phase）: $($_.Exception.Message)"
    }
    if ($LASTEXITCODE -ne 0) {
        throw "读取源项目 git status 失败（$Phase，exit $LASTEXITCODE）: $Root"
    }
    return (@($output) -join "`n")
}

if (-not (Test-Path -LiteralPath $sourceClasses -PathType Container)) {
    throw "源项目缺少 target\classes: $sourceClasses"
}
if (-not (Test-Path -LiteralPath $shadedJar -PathType Leaf)) {
    throw "源项目缺少 shaded jar: $shadedJar"
}
if (-not (Test-Path -LiteralPath $javaSource -PathType Leaf)) {
    throw "缺少 Java 生成器源文件: $javaSource"
}
if ($Verify) {
    if (-not (Test-Path -LiteralPath $OutDir -PathType Container)) {
        throw "wire 夹具目录不存在: $OutDir"
    }
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        throw "MANIFEST 不存在: $manifestPath"
    }
}

# 源项目只读证据：记录脚本开始前的 git status（非 git 项目跳过并告警）
$sourceIsGit = Test-Path -LiteralPath (Join-Path $SourceRoot '.git')
$gitBefore = ''
if ($sourceIsGit) {
    $gitBefore = Get-SourceGitStatus -Root $SourceRoot -Phase '执行前'
}

$temp = Join-Path $env:TEMP ("ol-p3c-golden-{0}" -f $PID)
$tempFull = [System.IO.Path]::GetFullPath($temp)
$tempBase = [System.IO.Path]::GetFullPath($env:TEMP).TrimEnd('\') + '\'
if (-not $tempFull.StartsWith($tempBase, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "临时目录不在 %TEMP% 下: $tempFull"
}
# 生成模式写盘白名单：OutDir 只允许位于本仓库 wire fixtures 或 %TEMP%
if (-not $Verify) {
    $repoFixture = Join-Path $repoRoot 'crates\ol-print\tests\fixtures\wire'
    $outAllowed = (Test-PathWithin -Path $OutDir -Root $repoFixture) -or
                  (Test-PathWithin -Path $OutDir -Root $env:TEMP)
    if (-not $outAllowed) {
        throw "拒绝写入允许范围之外的 OutDir: $OutDir"
    }
}
if (Test-Path -LiteralPath $temp) {
    Remove-Item -LiteralPath $temp -Recurse -Force
}
$depsDir = Join-Path $temp 'deps'
$genClasses = Join-Path $temp 'classes'
$out1 = Join-Path $temp 'out1'
$out2 = Join-Path $temp 'out2'
New-Item -ItemType Directory -Path $temp, $depsDir, $genClasses | Out-Null

$failed = $true
try {
    # 1) 从 fat jar 的 BOOT-INF/lib 解压依赖到 %TEMP%（优先系统 tar，回退 ZipFile）
    #    优先使用 System32 的 bsdtar，避免从 Git Bash 继承 PATH 时命中 GNU tar（不识别 E:\ 盘符路径）。
    $extracted = $false
    $tarPath = Join-Path $env:SystemRoot 'System32\tar.exe'
    if (-not (Test-Path -LiteralPath $tarPath -PathType Leaf)) {
        $tarCmd = Get-Command tar.exe -ErrorAction SilentlyContinue
        if ($null -ne $tarCmd) {
            $tarPath = $tarCmd.Source
        }
    }
    if (Test-Path -LiteralPath $tarPath -PathType Leaf) {
        try {
            & $tarPath -xf $shadedJar -C $temp 'BOOT-INF/lib' 2>$null
        } catch {
            $LASTEXITCODE = 1
        }
        if ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath (Join-Path $temp 'BOOT-INF\lib') -PathType Container)) {
            $jars = @(Get-ChildItem -LiteralPath (Join-Path $temp 'BOOT-INF\lib') -Filter '*.jar' -File)
            if ($jars.Count -gt 0) {
                foreach ($j in $jars) {
                    Copy-Item -LiteralPath $j.FullName -Destination (Join-Path $depsDir $j.Name) -Force
                }
                $extracted = $true
            }
        }
    }
    if (-not $extracted) {
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $zip = [System.IO.Compression.ZipFile]::OpenRead($shadedJar)
        try {
            foreach ($entry in $zip.Entries) {
                if ($entry.FullName -match '^BOOT-INF/lib/[^/]+\.jar$') {
                    $leaf = Split-Path -Leaf $entry.FullName
                    $dest = Join-Path $depsDir $leaf
                    [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $dest, $true)
                }
            }
        } finally {
            $zip.Dispose()
        }
    }
    $depJars = @(Get-ChildItem -LiteralPath $depsDir -Filter '*.jar' -File)
    if ($depJars.Count -eq 0) {
        throw "未能从 shaded jar 解压任何依赖 jar: $shadedJar"
    }
    Write-Host ("依赖 jar 数量: {0}" -f $depJars.Count)

    # 2) 编译生成器：只使用源项目 target\classes 与解压依赖，禁止依赖 fat jar 应用类
    $compileCp = "$sourceClasses;$depsDir\*"
    & javac -encoding 'UTF-8' -cp $compileCp -d $genClasses $javaSource
    if ($LASTEXITCODE -ne 0) {
        throw "javac 编译 PrintWireGoldenGen.java 失败（exit $LASTEXITCODE）"
    }

    # 3) 运行两次，输出树必须一致（确定性）
    $runCp = "$genClasses;$sourceClasses;$depsDir\*"
    $javaArgs = @('-Dfile.encoding=UTF-8', "-Djava.io.tmpdir=$temp", '-cp', $runCp, 'PrintWireGoldenGen')
    & java @javaArgs $out1
    if ($LASTEXITCODE -ne 0) {
        throw "PrintWireGoldenGen 第一次运行失败（exit $LASTEXITCODE）"
    }
    & java @javaArgs $out2
    if ($LASTEXITCODE -ne 0) {
        throw "PrintWireGoldenGen 第二次运行失败（exit $LASTEXITCODE）"
    }
    $hash1 = Get-TreeHashes -Root $out1
    $hash2 = Get-TreeHashes -Root $out2
    if ($hash1.Count -eq 0) {
        throw "生成结果为空: $out1"
    }
    Assert-TreeEqual -Label '两次运行输出树' -Expected $hash1 -Actual $hash2
    Write-Host ("生成 wire 夹具文件数: {0}" -f $hash1.Count)

    if ($Verify) {
        # 4a) 校验模式：不改写仓库，核对仓库夹具与 MANIFEST
        $repoHashes = Get-TreeHashes -Root $OutDir -Exclude $nonFixtureFiles
        Assert-TreeEqual -Label 'wire 夹具树' -Expected $hash1 -Actual $repoHashes
        $manifestMap = Get-ManifestMap -ManifestFile $manifestPath
        Assert-TreeEqual -Label 'MANIFEST 与夹具' -Expected $hash1 -Actual $manifestMap
        Write-Host 'VERIFY PASS: wire 夹具与 MANIFEST 全部一致（未改写仓库文件）'
    } else {
        # 4b) 生成模式：清理旧夹具（保留 README），写入新夹具与 MANIFEST
        if (-not (Test-Path -LiteralPath $OutDir)) {
            New-Item -ItemType Directory -Path $OutDir | Out-Null
        }
        foreach ($existing in @(Get-ChildItem -LiteralPath $OutDir -File)) {
            if ($nonFixtureFiles -notcontains $existing.Name) {
                Remove-Item -LiteralPath $existing.FullName -Force
            }
        }
        Copy-Item -Path (Join-Path $out1 '*') -Destination $OutDir -Recurse -Force
        # 写入 MANIFEST.sha256：<sha256小写>  <相对 wire 目录的路径>（按路径排序、LF 换行）
        $lines = New-Object System.Collections.Generic.List[string]
        foreach ($key in ($hash1.Keys | Sort-Object)) {
            $lines.Add(("{0}  {1}" -f $hash1[$key], $key))
        }
        $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
        [System.IO.File]::WriteAllText($manifestPath, (($lines -join "`n") + "`n"), $utf8NoBom)
        Write-Host ("已写入 wire 夹具与 MANIFEST: {0}" -f $manifestPath)
    }

    # 5) 源项目只读断言（前后 git status 完全一致）
    if ($sourceIsGit) {
        $gitAfter = Get-SourceGitStatus -Root $SourceRoot -Phase '执行后'
        if ($gitAfter -ne $gitBefore) {
            throw "源项目 git status 在脚本执行前后发生变化（源项目必须只读）"
        }
        Write-Host '源项目 git status 前后一致（只读校验通过）'
    } else {
        Write-Warning '源项目不是 git 仓库，跳过 git status 前后一致断言'
    }
    $failed = $false
} finally {
    if (-not $KeepTemp -and (Test-Path -LiteralPath $temp)) {
        Remove-Item -LiteralPath $temp -Recurse -Force -ErrorAction SilentlyContinue
    } elseif ($KeepTemp) {
        Write-Host "保留临时目录: $temp"
    }
}

if ($failed) {
    exit 1
}
exit 0
