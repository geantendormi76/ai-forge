# pack_cuda_runtime.ps1 —— 把 ORT 引擎 + CUDA 12/cuDNN 9 运行库打成 cuda12-ort-pack.zip。
#
# 包内顶层结构直接为 onnxruntime*.dll + cuda12/*.dll，
# 解压目标即 Data\bin\（便携 ./Data/bin 或 %LOCALAPPDATA%\紫电AI\Data\bin），
# 与 shared_contracts::paths::resolve_cuda_runtime_dir()（Data/bin/cuda12）及
# resolve_ort_dylib()（exe_dir/bin/onnxruntime.dll）的寻址口径对齐。
#
# 压缩算法：.NET ZipArchive 仅提供 Deflate（Optimal 级别）——这正好是
# core-models-download 里 Rust `zip` crate（features = ["deflate", "lzma"]）
# 声明支持的最常用算法；Deflate 解压端零成本，实测压后约为原始体积的 68%。
#
# 用法：
#   pwsh -File scripts/pack_cuda_runtime.ps1 [-SourceDir <bin 目录>] -OutFile <zip 路径>
# 源目录优先级：-SourceDir 显式传入 > 环境变量 AI_FORGE_CUDA_BIN_SOURCE > ..\vne-sdk\bin。

[CmdletBinding()]
param(
    [string]$SourceDir = '',
    [string]$OutFile = ''
)

$ErrorActionPreference = 'Stop'

if (-not $SourceDir) {
    $SourceDir = $env:AI_FORGE_CUDA_BIN_SOURCE
}
if (-not $SourceDir) {
    $SourceDir = Join-Path (Split-Path -Parent $PSScriptRoot) '..\vne-sdk\bin'
}
$SourceDir = (Resolve-Path $SourceDir).Path

if (-not (Test-Path (Join-Path $SourceDir 'onnxruntime.dll'))) {
    throw "源目录缺少 onnxruntime.dll：$SourceDir"
}

if (-not $OutFile) {
    $OutFile = Join-Path (Split-Path -Parent $PSScriptRoot) 'cuda12-ort-pack.zip'
}
$OutDir = Split-Path -Parent $OutFile
if ($OutDir -and -not (Test-Path $OutDir)) {
    New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
}
if (Test-Path $OutFile) {
    Remove-Item $OutFile -Force
}

Add-Type -AssemblyName System.IO.Compression
$fs = [System.IO.File]::Open($OutFile, [System.IO.FileMode]::Create)
$zip = New-Object System.IO.Compression.ZipArchive($fs, [System.IO.Compression.ZipArchiveMode]::Create)
try {
    $ortFiles = @('onnxruntime.dll', 'onnxruntime_providers_shared.dll', 'onnxruntime_providers_cuda.dll')
    foreach ($name in $ortFiles) {
        $path = Join-Path $SourceDir $name
        if (-not (Test-Path $path)) { throw "缺少必需文件：$path" }
        $entry = $zip.CreateEntry($name, [System.IO.Compression.CompressionLevel]::Optimal)
        $in = [System.IO.File]::OpenRead($path)
        $out = $entry.Open()
        $in.CopyTo($out, 262144)
        $out.Close(); $in.Close()
        Write-Host ("  + {0}" -f $name)
    }

    $cudaDir = Join-Path $SourceDir 'cuda12'
    if (-not (Test-Path $cudaDir)) { throw "缺少 CUDA 依赖目录：$cudaDir" }
    Get-ChildItem $cudaDir -Filter *.dll | ForEach-Object {
        $entry = $zip.CreateEntry(('cuda12/' + $_.Name), [System.IO.Compression.CompressionLevel]::Optimal)
        $in = $_.OpenRead()
        $out = $entry.Open()
        $in.CopyTo($out, 262144)
        $out.Close(); $in.Close()
        Write-Host ("  + cuda12/{0}" -f $_.Name)
    }
}
finally {
    $zip.Dispose()
    $fs.Dispose()
}

$sizeBytes = (Get-Item $OutFile).Length
$sha256 = (Get-FileHash $OutFile -Algorithm SHA256).Hash.ToLowerInvariant()

Write-Host ''
Write-Host '=== cuda12-ort-pack.zip 实测打包信息（回填 get_cuda_pack_item 用） ==='
Write-Host ("size_bytes = {0}" -f $sizeBytes)
Write-Host ("size_formatted = {0:N1} MB" -f ($sizeBytes / 1MB))
Write-Host ("sha256 = {0}" -f $sha256)
Write-Host ("out_file = {0}" -f (Resolve-Path $OutFile).Path)