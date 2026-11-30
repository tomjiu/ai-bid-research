# package-mang-bid-full.ps1 -- 单一分发包：GUI + MCP + Skill + 预置配置
#
# 产出：dist-pkg/mang-bid-portable-<version>.zip
#
# 与 package-mang-app.ps1 的分工：
#   该脚本只打 GUI；本脚本追加 MCP 可执行、Skill、契约文档与**开箱配置**，
#   让用户解压即用，不再手工设置 BID_WS / BID_FS_ROOT。
#
# 用法（仓库根）：
#   pwsh -NoProfile -File scripts\package-mang-bid-full.ps1 -Release
#
# 参数：
#   -SkipBuild    跳过 cargo 构建（已有 release 产物时）
#   -SkipUiBuild  跳过 UI 构建（web-ui\dist 已存在时）
#   -Release      发行档：UI minify + 发行校验门
#
# 预置策略（不硬编码绝对路径）：
#   · 包根 data\workspace 作为默认工作区
#   · 包根 data\dropbox   作为默认导入围栏根
#   · 启动器 mang-bid.cmd / mang-mcp.cmd 在运行时以 %~dp0 推导包根，
#     再导出 BID_WS / BID_FS_ROOT 后调用对应 exe
#   · MCP 客户端配置模板里的路径由 bid-mcp --init 在用户机器上生成，
#     脚本只用占位说明，不写死本机构建路径

param(
    [switch]$SkipBuild,
    [switch]$SkipUiBuild,
    [switch]$Release,
    [string]$OutDir
)

$ErrorActionPreference = 'Stop'
$repo    = Split-Path -Parent $PSScriptRoot
$appDir  = Join-Path $repo 'bidcore\crates\mang-app'
$mcpDir  = Join-Path $repo 'bidcore\crates\bid-mcp'
$webUi   = Join-Path $repo 'web-ui'
$dist    = Join-Path $webUi 'dist'
$relDir  = Join-Path $repo 'bidcore\target\release'
if (-not $OutDir) { $OutDir = Join-Path $repo 'dist-pkg' }

$version = (Select-String -Path (Join-Path $appDir 'Cargo.toml') -Pattern '^version = "(.+)"' |
    Select-Object -First 1).Matches.Groups[1].Value
$isRelease = ($Release -or $env:MANG_RELEASE -eq '1')
$mode = if ($isRelease) { '发行' } else { '开发' }
Write-Host "== mang-bid 完整包 v$version [$mode] =="

# ---- 1. UI ----
if (-not $SkipUiBuild) {
    if (-not (Test-Path (Join-Path $webUi 'node_modules'))) {
        Push-Location $webUi; npm install; Pop-Location
    }
    if ($isRelease) { $env:MANG_RELEASE = '1' }
    Push-Location $webUi; node mang-build.mjs; Pop-Location
} else { Write-Host '[1/6] 跳过 UI 构建' }

# ---- 2. 可执行 ----
if (-not $SkipBuild) {
    cargo build --release --manifest-path (Join-Path $appDir 'Cargo.toml')
    cargo build --release --manifest-path (Join-Path $mcpDir 'Cargo.toml') --bins
} else { Write-Host '[2/6] 跳过构建' }

# ---- 3. 校验门 ----
Write-Host '[3/6] 校验产物'
$required = @(
    @{ Path = (Join-Path $relDir 'mang-app.exe');        Desc = 'mang-app.exe' },
    @{ Path = (Join-Path $relDir 'bid-mcp.exe');         Desc = 'bid-mcp.exe 启动器' },
    @{ Path = (Join-Path $relDir 'bid-mcp-server.exe');  Desc = 'bid-mcp-server.exe 标准 MCP' },
    @{ Path = (Join-Path $relDir 'bid-mcp-stdio.exe');   Desc = 'bid-mcp-stdio.exe 行协议' },
    @{ Path = (Join-Path $relDir 'tool-surface.exe');    Desc = 'tool-surface.exe' },
    @{ Path = (Join-Path $dist    'mang\index.html');     Desc = 'UI 入口页' },
    @{ Path = (Join-Path $dist    'mang\docx_view.js');   Desc = 'docx 渲染器' },
    @{ Path = (Join-Path $dist    'mang\xlsx_view.js');   Desc = 'xlsx 渲染器' },
    @{ Path = (Join-Path $dist    'mang\pdf_view.js');    Desc = 'pdf 渲染器' },
    @{ Path = (Join-Path $dist    'mang\pdf.worker.min.mjs'); Desc = 'pdf.js worker' },
    @{ Path = (Join-Path $dist    'mang\cmaps');          Desc = 'pdf.js cmaps' },
    @{ Path = (Join-Path $dist    'mang\standard_fonts'); Desc = 'pdf.js 字体' },
    @{ Path = (Join-Path $dist    'mang\wasm');           Desc = 'pdf.js wasm' },
    @{ Path = (Join-Path $repo    'sdk\skill\bid-response-pipeline\SKILL.md'); Desc = 'Skill 定义' }
)
$failed = $false
foreach ($c in $required) {
    if (Test-Path $c.Path) { Write-Host ("  OK   {0}" -f $c.Desc) }
    else { Write-Host ("  FAIL {0} -> {1}" -f $c.Desc, $c.Path) -ForegroundColor Red; $failed = $true }
}
if ($failed) { Write-Host '缺件不打包。' -ForegroundColor Red; exit 1 }

# ---- 4. 组装 ----
Write-Host '[4/6] 组装目录'
$stage = Join-Path $OutDir 'stage-bid'
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
$root = Join-Path $stage 'mang-bid'
foreach ($d in @('bin', 'skill', 'docs', 'data\workspace', 'data\dropbox', 'ui')) {
    New-Item -ItemType Directory -Force -Path (Join-Path $root $d) | Out-Null
}

# GUI + UI
Copy-Item (Join-Path $relDir 'mang-app.exe') (Join-Path $root 'mang-app.exe')
Copy-Item (Join-Path $dist '*') (Join-Path $root 'ui') -Recurse

# MCP 可执行
foreach ($n in @('bid-mcp.exe', 'bid-mcp-server.exe', 'bid-mcp-stdio.exe', 'tool-surface.exe')) {
    Copy-Item (Join-Path $relDir $n) (Join-Path $root "bin\$n")
}

# Skill
Copy-Item (Join-Path $repo 'sdk\skill\bid-response-pipeline') (Join-Path $root 'skill') -Recurse

# 契约文档
foreach ($d in @('bid-mcp-contract.md', 'agent-integration.md', 'DEPLOYMENT.md')) {
    $p = Join-Path $repo "docs\$d"
    if (Test-Path $p) { Copy-Item $p (Join-Path $root "docs\$d") }
}
Copy-Item (Join-Path $repo 'README.md') (Join-Path $root 'README.md')

# 启动器：运行时用 %~dp0 推导包根，不硬编码任何绝对路径
$launcher = @'
@echo off
setlocal
set "ROOT=%~dp0"
set "ROOT=%ROOT:~0,-1%"
if not defined BID_WS       set "BID_WS=%ROOT%\data\workspace"
if not defined BID_FS_ROOT  set "BID_FS_ROOT=%ROOT%\data\dropbox"
chcp 65001 >nul
start "" "%ROOT%\mang-app.exe" %*
'@
Set-Content -Path (Join-Path $root 'mang-bid.cmd') -Value $launcher -Encoding ASCII

$mcpLauncher = @'
@echo off
setlocal
set "ROOT=%~dp0"
set "ROOT=%ROOT:~0,-1%"
if not defined BID_WS       set "BID_WS=%ROOT%\data\workspace"
if not defined BID_FS_ROOT  set "BID_FS_ROOT=%ROOT%\data\dropbox"
chcp 65001 >nul
"%ROOT%\bin\bid-mcp.exe" --doctor
echo.
echo 已预置：BID_WS=%BID_WS%
echo 已预置：BID_FS_ROOT=%BID_FS_ROOT%
echo 生成 MCP 客户端配置： bin\bid-mcp.exe --init --client claude
'@
Set-Content -Path (Join-Path $root 'mcp-check.cmd') -Value $mcpLauncher -Encoding ASCII

if (-not (Test-Path (Join-Path $root 'data\workspace\.keep'))) {
    Set-Content -Path (Join-Path $root 'data\workspace\.keep') -Value '' -Encoding ASCII
}
if (-not (Test-Path (Join-Path $root 'data\dropbox\.keep'))) {
    Set-Content -Path (Join-Path $root 'data\dropbox\.keep') -Value '' -Encoding ASCII
}

# ---- 5. 压缩 ----
Write-Host '[5/6] 压缩'
$zip = Join-Path $OutDir "mang-bid-portable-$version.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path (Join-Path $stage 'mang-bid') -DestinationPath $zip -CompressionLevel Optimal

# ---- 6. 哈希与元数据 ----
Write-Host '[6/6] 校验与元数据'
$verify = Join-Path $OutDir 'verify-bid'
if (Test-Path $verify) { Remove-Item $verify -Recurse -Force }
Expand-Archive -Path $zip -DestinationPath $verify
$base = Join-Path $verify 'mang-bid'
$sums = Get-ChildItem $base -Recurse -File | Sort-Object FullName | ForEach-Object {
    $h = (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower()
    $rel = $_.FullName.Substring($base.Length + 1)
    "$h  $rel"
}
$sumsFile = Join-Path $base 'SHA256SUMS.txt'
$sums | Set-Content $sumsFile -Encoding ascii
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path (Join-Path $verify 'mang-bid') -DestinationPath $zip -CompressionLevel Optimal
$zipHash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
Remove-Item $verify -Recurse -Force
Remove-Item $stage -Recurse -Force

$commit = (git -C $repo rev-parse HEAD 2>$null)
if (-not $commit) { $commit = 'unknown' }
$manifest = [ordered]@{
    product   = 'mang-bid'
    version   = $version
    mode      = $(if ($isRelease) { 'release' } else { 'dev' })
    commit    = $commit
    rust      = (rustc --version)
    files     = (Get-ChildItem $base -Recurse -File -ErrorAction SilentlyContinue).Count
    zip       = (Split-Path $zip -Leaf)
    zip_sha256= $zipHash
    built_at  = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
    signed    = $false
    preset    = @{
        BID_WS      = 'data\workspace（由 mang-bid.cmd 运行时填入绝对路径）'
        BID_FS_ROOT = 'data\dropbox（同上）'
    }
}
$manifest | ConvertTo-Json -Depth 5 | Set-Content (Join-Path $OutDir "build-manifest-$version.json") -Encoding utf8

$mb = '{0:N1}' -f ((Get-Item $zip).Length / 1MB)
Write-Host ""
Write-Host "产出：$zip ($mb MB)"
Write-Host "SHA256：$zipHash"
Write-Host "布局：mang-bid\{mang-app.exe, bin\, skill\, docs\, ui\, data\, *.cmd}"
