param(
    [string]$Root = "$env:USERPROFILE\UVC Lab AI",
    [string]$GpuPython = "$env:USERPROFILE\develop\uvc-lab-gpu-runtime\Scripts\python.exe",
    [switch]$Cuda, [switch]$Launch
)
$ErrorActionPreference = 'Stop'
$files = @('servers\text_encoder\.venv\Scripts\python.exe',
           'servers\text_encoder\mobileclip2_b.ts',
           'servers\text_encoder\yoloe-26s-seg.pt',
           'apps\annotator\assets\models\yoloe-26s-seg-text.onnx') | ForEach-Object { Join-Path $Root $_ }
if ($Cuda) { $files += $GpuPython }
$missing = @($files | Where-Object { !(Test-Path -LiteralPath $_ -PathType Leaf) })
if ($missing.Count) { $missing | ForEach-Object { Write-Output "Missing: $_" }; throw 'Supply the missing files before starting YOLOE.' }
Write-Output 'Files present. Python packages, tokenizer and inference have not been tested.'
if ($Launch) {
    $before = $env:UVC_SORTING_ROOT
    $beforeGpu = $env:UVC_GPU_PYTHON
    try {
        $env:UVC_SORTING_ROOT = (Resolve-Path -LiteralPath $Root).Path
        if ($Cuda) { $env:UVC_GPU_PYTHON = (Resolve-Path -LiteralPath $GpuPython).Path }
        Start-Process -FilePath "$PSScriptRoot\uvc-lab.exe" -WorkingDirectory $PSScriptRoot
    } finally {
        $env:UVC_SORTING_ROOT = $before
        $env:UVC_GPU_PYTHON = $beforeGpu
    }
}
