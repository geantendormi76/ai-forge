#Requires -Version 7
<#
.SYNOPSIS
  收敛「基础运行所需」的跨机二进制到 src-tauri/resources/bin/，供 Tauri NSIS 打包内建。

.DESCRIPTION
  幂等：目标文件已存在且体积与源一致时跳过复制/下载；-Force 可强制重刷。
  只放 CPU 必选底座：
    - pdfium.dll                        （PDF 渲染）
    - onnxruntime.dll                   （推理运行时 CPU 底座）
    - onnxruntime_providers_shared.dll  （EP 插件加载底座）
    - ffmpeg.exe / ffprobe.exe + bin\*.dll（BtbN GPL shared 构建，约 100 MB）

  另外把微软官方 VC++ CRT 的 4 个核心 DLL（vcruntime140 / vcruntime140_1 / msvcp140 / msvcp140_1）
  同时落到 src-tauri/resources/crt\ 与 src-tauri/resources/bin\。前者在 NSIS 内建到 $INSTDIR\（主程序
  ai-forge.exe 同级，Windows 优先加载 exe 同目录 DLL），后者内建到 $INSTDIR\bin\（ai-forge-translate-worker.exe
  与 onnxruntime.dll 同级）。这样干净的 Win10/11 无需管理员 UAC 装 VC++ 运行库，也彻底杜绝
  MSVCP140.dll / VCRUNTIME140_1.dll 缺失弹窗。

  明确排除 onnxruntime_providers_cuda.dll（约 474 MB）：它属于「可选 GPU 加速包」，
  不进基础安装包；用户侧可落到 %LOCALAPPDATA%\紫电AI\Data\bin\ 由寻址链兜底。

.PARAMETER Proxy
  下载走此代理（如 http://127.0.0.1:7890）。未指定时读 $env:HTTPS_PROXY / $env:HTTP_PROXY，
  都没有则直连；代理下载失败会显式告警并回退直连重试一次。

.PARAMETER OutDir
  落盘目录，默认 <repo>/src-tauri/resources/bin。

.PARAMETER Force
  忽略幂等跳过，强制重新下载/复制。

.PARAMETER SkipWorkerBuild
  跳过 ai-forge-translate-worker.exe 的 cargo 编译（默认构建并落盘到 OutDir）。

.NOTES
  环境变量 AI_FORGE_VC_CRT_DIR：覆盖 CRT 源目录（指向 x64\Microsoft.VC143.CRT）；未设置时自动扫描
  本机 VS 2022 各版本的 VC\Redist\MSVC\*\x64\Microsoft.VC143.CRT 并取版本号最新的一个。

  退出码：0 = bin 六个必备文件 + crt 四个 CRT DLL 全部就位；1 = 任一环节缺资产/网络失败（绝不静默兜底）。
#>

[CmdletBinding()]
param(
    [string]$Proxy,
    [string]$OutDir,
    [switch]$Force,
    [switch]$SkipWorkerBuild
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

# ---------------------------------------------------------------- 路径与常量
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
if (-not $OutDir) { $OutDir = Join-Path $RepoRoot 'src-tauri\resources\bin' }
$CacheDir = Join-Path $env:TEMP 'ai-forge-cache'

# crt 与 bin 必须是同级兄弟目录：tauri.conf.json 把 resources/bin/* 映到 bin/、resources/crt/* 映到根目录。
# 父目录名不是 resources 说明 -OutDir 用法有误，显式阻断而不是猜一个落点。
$ResourcesRoot = Split-Path -Parent $OutDir
if ((Split-Path -Leaf $ResourcesRoot) -ne 'resources') {
    throw "-OutDir 必须落在 src-tauri\resources\* 布局下（父目录名须为 resources），当前父目录: $ResourcesRoot"
}
$CrtOutDir = Join-Path $ResourcesRoot 'crt'

$PdfiumUrl = 'https://github.com/bblanchon/pdfium-binaries/releases/latest/download/pdfium-win-x64.tgz'
$OrtRepo = 'microsoft/onnxruntime'
$OrtMinMajor = 1
$OrtMinMinor = 20
$FfmpegSharedUrl = 'https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl-shared.zip'

$RequiredFiles = @(
    'pdfium.dll',
    'onnxruntime.dll',
    'onnxruntime_providers_shared.dll',
    'ffmpeg.exe',
    'ffprobe.exe',
    'ai-forge-translate-worker.exe'
)
$OrtRequired = @('onnxruntime.dll', 'onnxruntime_providers_shared.dll')

# 微软官方 VC++ CRT 核心四件套：干净系统缺的就是这几个，缺一个就弹框
$CrtRequired = @(
    'vcruntime140.dll',
    'vcruntime140_1.dll',
    'msvcp140.dll',
    'msvcp140_1.dll'
)

# VS 2022 各 SKU 的 MSVC 可再发行根目录（只读扫描，不修改安装目录）
$VcRedistRoots = @(
    'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Redist\MSVC',
    'C:\Program Files (x86)\Microsoft Visual Studio\2022\Community\VC\Redist\MSVC',
    'C:\Program Files (x86)\Microsoft Visual Studio\2022\Professional\VC\Redist\MSVC',
    'C:\Program Files (x86)\Microsoft Visual Studio\2022\Enterprise\VC\Redist\MSVC'
)

# ---------------------------------------------------------------- 工具函数
function Write-Step { param([string]$Text) Write-Host "==> $Text" -ForegroundColor Cyan }
function Write-Ok   { param([string]$Text) Write-Host "  [ok] $Text" -ForegroundColor Green }
function Write-Warn { param([string]$Text) Write-Host "  [warn] $Text" -ForegroundColor Yellow }

function Get-SizeText {
    param([long]$Bytes)
    if ($Bytes -ge 1MB) { return ('{0:N2} MB' -f ($Bytes / 1MB)) }
    if ($Bytes -ge 1KB) { return ('{0:N2} KB' -f ($Bytes / 1KB)) }
    return "$Bytes B"
}

function Resolve-Proxy {
    param([string]$Explicit)
    if ($Explicit) { return $Explicit }
    if ($env:HTTPS_PROXY) { return $env:HTTPS_PROXY }
    if ($env:HTTP_PROXY) { return $env:HTTP_PROXY }
    return $null
}

function Invoke-Download {
    <#
      下载到一个新文件。代理不可用/超时不静默吞掉：显式告警后回退直连再试一次，
      两条路都失败则抛错中止（绝不产出半成品文件）。
    #>
    param(
        [Parameter(Mandatory)][string]$Url,
        [Parameter(Mandatory)][string]$Destination,
        [Parameter(Mandatory)][string]$Label,
        [string]$ProxyUrl
    )

    $attempts = @()
    if ($ProxyUrl) { $attempts += @{ Name = "proxy=$ProxyUrl"; Proxy = $ProxyUrl } }
    $attempts += @{ Name = 'direct'; Proxy = $null }

    $lastError = $null
    foreach ($attempt in $attempts) {
        if ($ProxyUrl -and -not $attempt.Proxy) {
            Write-Warn "代理路径已失败，回退直连重试: $Label"
        }
        $reqArgs = @{ Uri = $Url; OutFile = $Destination; TimeoutSec = 900; Headers = @{ 'User-Agent' = 'ai-forge-prepare-bins/1.0' } }
        if ($attempt.Proxy) { $reqArgs['Proxy'] = $attempt.Proxy }
        try {
            Write-Host "  [net] $($attempt.Name) <- $Url"
            Invoke-WebRequest @reqArgs
            if (-not (Test-Path -LiteralPath $Destination)) { throw "下载后文件不存在: $Destination" }
            $size = (Get-Item -LiteralPath $Destination).Length
            if ($size -le 0) { throw "下载产物为空: $Destination" }
            Write-Ok "$Label 下载完成 ($(Get-SizeText $size))"
            return
        }
        catch {
            $lastError = $_
            Write-Warn "$Label 经 $($attempt.Name) 失败: $($_.Exception.Message)"
            if (Test-Path -LiteralPath $Destination) { Remove-Item -LiteralPath $Destination -Force -ErrorAction SilentlyContinue }
        }
    }
    throw "$Label 下载失败（代理与直连均不可用）: $Url`n  末次错误: $($lastError.Exception.Message)"
}

function Copy-IfChanged {
    <#
      幂等复制：目标存在且体积一致即跳过。体积不同才覆盖，避免无谓的百兆级重拷。
      返回 $true 表示真的发生了复制。
    #>
    param(
        [Parameter(Mandatory)][string]$Source,
        [Parameter(Mandatory)][string]$Destination,
        [switch]$Required
    )

    if (-not (Test-Path -LiteralPath $Source)) {
        if ($Required) { throw "源文件不存在: $Source" }
        return $false
    }

    $srcInfo = Get-Item -LiteralPath $Source
    if ((Test-Path -LiteralPath $Destination) -and -not $Force) {
        $dstInfo = Get-Item -LiteralPath $Destination
        if ($dstInfo.Length -eq $srcInfo.Length) {
            Write-Ok "$($srcInfo.Name) 已就位且体积一致，跳过 ($(Get-SizeText $dstInfo.Length))"
            return $false
        }
    }

    Copy-Item -LiteralPath $Source -Destination $Destination -Force
    Write-Ok "$($srcInfo.Name) -> $(Split-Path $Destination -Leaf) ($(Get-SizeText $srcInfo.Length))"
    return $true
}

function Expand-ArchiveCompat {
    <#
      按扩展名分流解压：.tgz/.tar.gz 交给 tar.exe（本机是 GNU tar，能读 gzip 但不读 zip）；
      .zip 走 .NET ZipFile（比 Expand-Archive 快一个量级，缺失时回退 Expand-Archive）。
    #>
    param(
        [Parameter(Mandatory)][string]$Archive,
        [Parameter(Mandatory)][string]$Destination
    )
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null

    if ($Archive -match '\.(zip)$') {
        try {
            Add-Type -AssemblyName System.IO.Compression.FileSystem -ErrorAction SilentlyContinue
            [System.IO.Compression.ZipFile]::ExtractToDirectory($Archive, $Destination, $true)
            return
        }
        catch {
            Write-Warn "ZipFile 解压失败 ($($_.Exception.Message))，回退 Expand-Archive"
            Expand-Archive -LiteralPath $Archive -DestinationPath $Destination -Force
            return
        }
    }

    $tar = Get-Command 'tar' -ErrorAction SilentlyContinue
    if (-not $tar) { throw '缺少 tar.exe：无法解压 .tgz 归档，请手动放置资产后重跑' }
    & $tar.Source -xf $Archive -C $Destination
    if ($LASTEXITCODE -ne 0) { throw "tar 解压失败 (exit=$LASTEXITCODE): $Archive" }
}

function Find-FileRecursive {
    param(
        [Parameter(Mandatory)][string]$Root,
        [Parameter(Mandatory)][string]$Name
    )
    Get-ChildItem -LiteralPath $Root -Recurse -File -Filter $Name -ErrorAction SilentlyContinue |
        Select-Object -First 1
}

function Find-VcCrtDir {
    <#
      定位本机官方可再发行 CRT 目录：优先 AI_FORGE_VC_CRT_DIR，否则扫描 VS 2022 各 SKU 的
      VC\Redist\MSVC\<版本>\x64\Microsoft.VC143.CRT，取版本号最大的那个。
      版本号目录里混杂 v143 这类非版本名，解析失败按 0.0 处理（不参与竞争最新）。
      找不到返回 $null，由调用方决定报错文案——本函数不做静默兜底。
    #>
    param([string]$EnvOverride)

    if ($EnvOverride) {
        if (-not (Test-Path -LiteralPath $EnvOverride)) {
            throw "AI_FORGE_VC_CRT_DIR 指向的目录不存在: $EnvOverride"
        }
        return (Resolve-Path -LiteralPath $EnvOverride).Path
    }

    $candidates = @()
    foreach ($root in $VcRedistRoots) {
        if (-not (Test-Path -LiteralPath $root)) { continue }
        foreach ($verDir in (Get-ChildItem -LiteralPath $root -Directory)) {
            $crt = Join-Path $verDir.FullName 'x64\Microsoft.VC143.CRT'
            if (-not (Test-Path -LiteralPath $crt)) { continue }
            $v = [version]'0.0'
            [void][version]::TryParse($verDir.Name, [ref]$v)
            $candidates += [pscustomobject]@{ Path = (Resolve-Path -LiteralPath $crt).Path; SortKey = $v }
        }
    }

    if ($candidates.Count -eq 0) { return $null }
    return ($candidates | Sort-Object SortKey -Descending | Select-Object -First 1).Path
}

function Get-OrtFromOfficialRelease {
    <#
      从 microsoft/onnxruntime 官方 Release 拉 win-x64 CPU 包（>= v1.20），
      解压后返回含 onnxruntime.dll 与 onnxruntime_providers_shared.dll 的目录。
      失败即抛错并给出手动放置指引（AI_FORGE_ORT_BIN_DIR），不做静默兜底。
    #>
    param(
        [string]$ProxyUrl,
        [Parameter(Mandatory)][string]$CacheDir
    )

    $apiUrl = "https://api.github.com/repos/$OrtRepo/releases"
    $jsonPath = Join-Path $CacheDir 'onnxruntime-releases.json'
    Invoke-Download -Url $apiUrl -Destination $jsonPath -Label 'onnxruntime release 清单' -ProxyUrl $ProxyUrl

    $releases = Get-Content -LiteralPath $jsonPath -Raw | ConvertFrom-Json
    $chosen = $null
    foreach ($rel in $releases) {
        if ($rel.prerelease) { continue }
        $tag = [string]$rel.tag_name
        if ($tag -notmatch '^v(\d+)\.(\d+)') { continue }
        $major = [int]$Matches[1]
        $minor = [int]$Matches[2]
        if ($major -lt $OrtMinMajor) { continue }
        if ($major -eq $OrtMinMajor -and $minor -lt $OrtMinMinor) { continue }

        $asset = $rel.assets | Where-Object { $_.name -match '^onnxruntime-win-x64-[\d\.]+\.zip$' } | Select-Object -First 1
        if ($asset) {
            $chosen = [pscustomobject]@{ Tag = $tag; Name = $asset.name; Url = $asset.browser_download_url }
            break
        }
    }

    if (-not $chosen) {
        throw @"
未能从 GitHub Release 定位 win-x64 CPU 版 ORT (>= v$OrtMinMajor.$OrtMinMinor)。
请手动准备后重跑本脚本：把 onnxruntime.dll 与 onnxruntime_providers_shared.dll 放到
任一目录并设置 `$env:AI_FORGE_ORT_BIN_DIR` 指向它（或放到兄弟仓 ..\vne-sdk\bin\）。
"@
    }

    Write-Ok "选定 Release: $($chosen.Tag) / $($chosen.Name)"
    $zip = Join-Path $CacheDir $chosen.Name
    if (-not ((Test-Path -LiteralPath $zip) -and -not $Force)) {
        Invoke-Download -Url $chosen.Url -Destination $zip -Label $chosen.Name -ProxyUrl $ProxyUrl
    }

    $extract = Join-Path $CacheDir ('ort-' + $chosen.Tag)
    if (Test-Path -LiteralPath $extract) { Remove-Item -LiteralPath $extract -Recurse -Force }
    Expand-ArchiveCompat -Archive $zip -Destination $extract

    $dll = Find-FileRecursive -Root $extract -Name 'onnxruntime.dll'
    $shared = Find-FileRecursive -Root $extract -Name 'onnxruntime_providers_shared.dll'
    if (-not $dll -or -not $shared) {
        throw "$($chosen.Name) 内缺少 onnxruntime.dll / onnxruntime_providers_shared.dll"
    }
    return $dll.DirectoryName
}

# ---------------------------------------------------------------- 0. 准备目录
Write-Step "目标目录: $OutDir"
New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
New-Item -ItemType Directory -Path $CacheDir -Force | Out-Null
$proxy = Resolve-Proxy -Explicit $Proxy
Write-Ok ('下载代理: ' + $(if ($proxy) { $proxy } else { '未设置（直连）' }))

try {
    # ---------------------------------------------------------- 1. pdfium.dll
    Write-Step '准备 pdfium.dll'
    $pdfiumOut = Join-Path $OutDir 'pdfium.dll'

    if ((Test-Path -LiteralPath $pdfiumOut) -and -not $Force) {
        Write-Ok "pdfium.dll 已就位 ($(Get-SizeText (Get-Item -LiteralPath $pdfiumOut).Length))，跳过"
    }
    else {
        $pdfiumCandidates = @()
        if ($env:AI_FORGE_PDFIUM_DLL) { $pdfiumCandidates += $env:AI_FORGE_PDFIUM_DLL }
        $localBin = if ($env:AI_FORGE_LOCAL_BIN_DIR) { $env:AI_FORGE_LOCAL_BIN_DIR } else { 'C:\dev\bin' }
        $pdfiumCandidates += (Join-Path $localBin 'pdfium.dll')

        $hit = $null
        foreach ($cand in $pdfiumCandidates) {
            if ((Test-Path -LiteralPath $cand) -and -not (Split-Path -Leaf $cand).StartsWith('$')) {
                $hit = (Resolve-Path -LiteralPath $cand).Path
                break
            }
        }

        if ($hit) {
            Write-Ok "命中本地 pdfium.dll: $hit"
            Copy-Item -LiteralPath $hit -Destination $pdfiumOut -Force
        }
        else {
            Write-Warn '本地未找到 pdfium.dll，改走官方 Release 下载'
            $tgz = Join-Path $CacheDir 'pdfium-win-x64.tgz'
            Invoke-Download -Url $PdfiumUrl -Destination $tgz -Label 'pdfium-win-x64.tgz' -ProxyUrl $proxy
            $extract = Join-Path $CacheDir 'pdfium-extract'
            if (Test-Path -LiteralPath $extract) { Remove-Item -LiteralPath $extract -Recurse -Force }
            Expand-ArchiveCompat -Archive $tgz -Destination $extract
            $dll = Find-FileRecursive -Root $extract -Name 'pdfium.dll'
            if (-not $dll) { throw "pdfium-win-x64.tgz 内未找到 bin/pdfium.dll" }
            Copy-Item -LiteralPath $dll.FullName -Destination $pdfiumOut -Force
            Write-Ok "pdfium.dll <- $($dll.FullName)"
        }
    }

    # --------------------------------------------------- 2. onnxruntime CPU 底座
    Write-Step '准备 onnxruntime.dll + onnxruntime_providers_shared.dll（仅 CPU 底座）'
    $ortMissingNow = @()
    foreach ($name in $OrtRequired) {
        if (-not (Test-Path -LiteralPath (Join-Path $OutDir $name))) { $ortMissingNow += $name }
    }

    if ($ortMissingNow.Count -eq 0 -and -not $Force) {
        foreach ($name in $OrtRequired) {
            Write-Ok "$name 已就位 ($(Get-SizeText (Get-Item -LiteralPath (Join-Path $OutDir $name)).Length))，跳过"
        }
    }
    else {
        $ortDirCandidates = @()
        if ($env:AI_FORGE_ORT_BIN_DIR) { $ortDirCandidates += $env:AI_FORGE_ORT_BIN_DIR }
        $ortDirCandidates += (Join-Path (Split-Path -Parent $RepoRoot) 'vne-sdk\bin')

        $ortSrc = $null
        foreach ($dir in $ortDirCandidates) {
            if (-not (Test-Path -LiteralPath $dir)) { continue }
            $absent = @()
            foreach ($name in $OrtRequired) {
                if (-not (Test-Path -LiteralPath (Join-Path $dir $name))) { $absent += $name }
            }
            if ($absent.Count -eq 0) { $ortSrc = (Resolve-Path -LiteralPath $dir).Path; break }
            Write-Warn "候选 ORT 目录缺文件 [$($absent -join ', ')]: $dir"
        }

        if ($ortSrc) {
            Write-Ok "命中本地 ORT 目录: $ortSrc"
            foreach ($name in $OrtRequired) {
                Copy-IfChanged -Source (Join-Path $ortSrc $name) -Destination (Join-Path $OutDir $name) -Required | Out-Null
            }
            $cudaDll = Join-Path $ortSrc 'onnxruntime_providers_cuda.dll'
            if (Test-Path -LiteralPath $cudaDll) {
                Write-Warn "源目录含 onnxruntime_providers_cuda.dll ($(Get-SizeText (Get-Item -LiteralPath $cudaDll).Length))，按规范**不**进基础安装包"
            }
        }
        else {
            Write-Warn '本地未找到 ORT CPU 底座，改走 microsoft/onnxruntime 官方 Release 下载'
            $ortSrc = Get-OrtFromOfficialRelease -ProxyUrl $proxy -CacheDir $CacheDir
            foreach ($name in $OrtRequired) {
                Copy-IfChanged -Source (Join-Path $ortSrc $name) -Destination (Join-Path $OutDir $name) -Required | Out-Null
            }
        }
    }

    # 铁律校验：基础包目录内绝不允许出现 CUDA EP 巨无霸
    $strayCuda = Join-Path $OutDir 'onnxruntime_providers_cuda.dll'
    if (Test-Path -LiteralPath $strayCuda) {
        throw "检测到 $strayCuda：基础安装包禁止携带 CUDA EP，请删除（GPU 能力请落 %LOCALAPPDATA%\紫电AI\Data\bin\）"
    }

    # ------------------------------------------------------ 3. ffmpeg shared 版
    Write-Step '准备 ffmpeg.exe / ffprobe.exe + bin\*.dll（BtbN GPL shared 构建）'
    $ffmpegOut = Join-Path $OutDir 'ffmpeg.exe'
    $ffprobeOut = Join-Path $OutDir 'ffprobe.exe'
    $avDllCount = @(Get-ChildItem -LiteralPath $OutDir -File -Filter 'av*.dll' -ErrorAction SilentlyContinue).Count

    if ((Test-Path -LiteralPath $ffmpegOut) -and (Test-Path -LiteralPath $ffprobeOut) -and $avDllCount -gt 0 -and -not $Force) {
        Write-Ok "ffmpeg shared 套件已就位（ffmpeg.exe / ffprobe.exe / $avDllCount 个 av*.dll），跳过下载"
    }
    else {
        if ($env:AI_FORGE_FFMPEG_ZIP) {
            if (-not (Test-Path -LiteralPath $env:AI_FORGE_FFMPEG_ZIP)) {
                throw "AI_FORGE_FFMPEG_ZIP 指向的文件不存在: $($env:AI_FORGE_FFMPEG_ZIP)"
            }
            $zip = (Resolve-Path -LiteralPath $env:AI_FORGE_FFMPEG_ZIP).Path
            Write-Ok "使用本地 zip: $zip"
        }
        else {
            $zip = Join-Path $CacheDir 'ffmpeg-master-latest-win64-gpl-shared.zip'
            $cached = Test-Path -LiteralPath $zip
            if ($cached) { $cached = (Get-Item -LiteralPath $zip).Length -gt 0 }
            if ($cached -and -not $Force) {
                Write-Ok "命中缓存压缩包 ($(Get-SizeText (Get-Item -LiteralPath $zip).Length))，跳过下载: $zip"
            }
            else {
                Invoke-Download -Url $FfmpegSharedUrl -Destination $zip -Label 'ffmpeg-master-latest-win64-gpl-shared.zip' -ProxyUrl $proxy
            }
        }

        $extract = Join-Path $CacheDir 'ffmpeg-shared-extract'
        if (Test-Path -LiteralPath $extract) { Remove-Item -LiteralPath $extract -Recurse -Force }
        Expand-ArchiveCompat -Archive $zip -Destination $extract
        $binDir = Join-Path $extract 'bin'
        if (-not (Test-Path -LiteralPath $binDir)) {
            $hit = Get-ChildItem -LiteralPath $extract -Recurse -Directory -Filter 'bin' | Select-Object -First 1
            if (-not $hit) { throw "zip 内未找到 bin 目录: $zip" }
            $binDir = $hit.FullName
        }

        Copy-IfChanged -Source (Join-Path $binDir 'ffmpeg.exe') -Destination $ffmpegOut -Required | Out-Null
        Copy-IfChanged -Source (Join-Path $binDir 'ffprobe.exe') -Destination $ffprobeOut -Required | Out-Null

        $dllCount = 0
        foreach ($dll in (Get-ChildItem -LiteralPath $binDir -File -Filter '*.dll')) {
            Copy-IfChanged -Source $dll.FullName -Destination (Join-Path $OutDir $dll.Name) | Out-Null
            $dllCount++
        }
        if ($dllCount -eq 0) {
            throw "shared 构建必须自带 DLL（avcodec/avformat/...），实际为 0 个：$binDir"
        }
        Write-Ok "已铺开 $dllCount 个 shared DLL 到 $OutDir"
    }

    # ------------------------------------------ 4. 翻译 Worker 二进制（进程隔离）
    Write-Step '准备 ai-forge-translate-worker.exe（进程隔离 Hy-MT2 翻译 Worker）'
    if ($SkipWorkerBuild) {
        Write-Warn '-SkipWorkerBuild 指定：跳过 cargo 编译，仅校验既有产物是否落盘'
    } else {
        $srcTauri = Join-Path $RepoRoot 'src-tauri'
        Push-Location $srcTauri
        try {
            Write-Host '  [cargo] build -p service-translation --bin ai-forge-translate-worker --release'
            cargo build -p service-translation --bin ai-forge-translate-worker --release
            if ($LASTEXITCODE -ne 0) { throw "cargo build ai-forge-translate-worker 失败 (exit=$LASTEXITCODE)" }
        }
        finally {
            Pop-Location
        }
    }
    $workerSrc = Join-Path $RepoRoot 'src-tauri\target\release\ai-forge-translate-worker.exe'
    Copy-IfChanged -Source $workerSrc -Destination (Join-Path $OutDir 'ai-forge-translate-worker.exe') -Required | Out-Null

    # ---------------------------- 5. 微软官方 VC++ CRT 核心四件套（堵死 DLL 缺失弹窗）
    Write-Step '准备微软官方 VC++ CRT 核心 DLL（免管理员 UAC 装运行库）'
    $crtSrc = Find-VcCrtDir -EnvOverride $env:AI_FORGE_VC_CRT_DIR
    if (-not $crtSrc) {
        throw "未能定位本机 VS 2022 官方可再发行 CRT 目录（x64\Microsoft.VC143.CRT）。已扫描: $($VcRedistRoots -join '; ')。请设置 `$env:AI_FORGE_VC_CRT_DIR 指向该目录后重跑本脚本。"
    }

    $crtAbsent = @()
    foreach ($name in $CrtRequired) {
        if (-not (Test-Path -LiteralPath (Join-Path $crtSrc $name))) { $crtAbsent += $name }
    }
    if ($crtAbsent.Count -gt 0) {
        throw "$crtSrc 缺少 CRT 核心 DLL: $($crtAbsent -join ', ')"
    }

    Write-Ok "命中 CRT 目录: $crtSrc"
    New-Item -ItemType Directory -Path $CrtOutDir -Force | Out-Null
    foreach ($name in $CrtRequired) {
        $src = Join-Path $crtSrc $name
        # 两处都要：crt\ -> $INSTDIR\（主程序同级）；bin\ -> $INSTDIR\bin\（Worker 与 onnxruntime 同级）
        Copy-IfChanged -Source $src -Destination (Join-Path $CrtOutDir $name) -Required | Out-Null
        Copy-IfChanged -Source $src -Destination (Join-Path $OutDir $name) -Required | Out-Null
    }

    # --------------------------------------------------------- 6. 强校验
    Write-Step '强校验落盘结果'
    $missing = @()
    $verifyTargets = @(
        @{ Dir = $OutDir;    Names = ($RequiredFiles + $CrtRequired) },
        @{ Dir = $CrtOutDir; Names = $CrtRequired }
    )
    foreach ($target in $verifyTargets) {
        foreach ($name in $target.Names) {
            $path = Join-Path $target.Dir $name
            if (-not (Test-Path -LiteralPath $path)) { $missing += "$(Split-Path $target.Dir -Leaf)\$name"; continue }
            $info = Get-Item -LiteralPath $path
            if ($info.Length -le 0) { $missing += "$(Split-Path $target.Dir -Leaf)\$name(空文件)"; continue }
            Write-Host ('  {0,-34} {1,12}  {2}' -f $info.Name, (Get-SizeText $info.Length), $info.FullName)
        }
    }

    if ($missing.Count -gt 0) {
        throw "必备二进制缺失: $($missing -join ', ')"
    }

    $files = @(Get-ChildItem -LiteralPath $OutDir -Recurse -File)
    $crtFiles = @(Get-ChildItem -LiteralPath $CrtOutDir -Recurse -File)
    $total = ($files + $crtFiles | Measure-Object -Property Length -Sum).Sum
    Write-Host ''
    Write-Host ('  合计 {0} 个文件 (bin {1} + crt {2}), 总体积 {3}' -f ($files.Count + $crtFiles.Count), $files.Count, $crtFiles.Count, (Get-SizeText $total)) -ForegroundColor Green
    Write-Ok "prepare_bins 完成 -> $OutDir / $CrtOutDir"
    exit 0
}
catch {
    Write-Host ''
    Write-Host "🚨 prepare_bins 失败: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}