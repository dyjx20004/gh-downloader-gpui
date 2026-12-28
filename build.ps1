$ErrorActionPreference = "Stop"
$proj = Split-Path -Parent $MyInvocation.MyCommand.Path
$rtBin = "$HOME\.rustup\toolchains\stable-x86_64-pc-windows-gnu\bin"
$tc = "$HOME\.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin"

if (!(Test-Path "$proj\tools\llvm-dlltool.exe")) {
    New-Item -ItemType Directory -Force -Path "$proj\tools" | Out-Null
    Copy-Item "$tc\llvm-ar.exe" "$proj\tools\llvm-dlltool.exe" -Force
}

$env:PATH = "$HOME\.cargo\bin;$rtBin;$tc;$tc\gcc-ld;$proj\tools;" + $env:PATH
$env:RUSTFLAGS = "-C dlltool=$proj\tools\llvm-dlltool.exe"
$env:GPUI_SHADERS_DIR = "$proj\shaders_cso"

Set-Location $proj
cargo rustc --release -- -C "linker=$tc\gcc-ld\ld.lld.exe" -C linker-flavor=ld
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$exe = "$proj\target\release\gh-downloader-gpui.exe"
$manifest = "$proj\app.manifest"
$ico = "$proj\assets\app.ico"
if (!(Test-Path $manifest)) {
    throw "Missing manifest file: $manifest"
}
if (!(Test-Path $ico)) {
    throw "Missing icon file: $ico (refusing to build release exe without app icon)"
}
python "$proj\tools\embed_manifest.py" "$exe" "$manifest" "$ico"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host ""
Write-Host "Build succeeded: $exe" -ForegroundColor Green
