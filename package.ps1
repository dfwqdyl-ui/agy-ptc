# 打包 agy-ptc 插件：release 构建 exe，连同运行时单文件放进 plugin\bin\，可选地装到某个插件根目录下。
# 可重复执行。用法（在仓库根目录）：
#   pwsh -File package.ps1                       # 只打包到 plugin\
#   pwsh -File package.ps1 -InstallTo <目录>      # 打包后复制到 <目录>\agy-ptc\（例如 <工作区>\.agents\plugins）
param(
    [string]$InstallTo
)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$plugin = Join-Path $root 'plugin'
$bin = Join-Path $plugin 'bin'

function Invoke-Step([string]$what, [scriptblock]$block) {
    Write-Host "==> $what"
    & $block
    if ($LASTEXITCODE -ne 0) { throw "$what 失败（退出码 $LASTEXITCODE）" }
}

function Resolve-BuildId([string]$repoRoot) {
    $pattern = '^[A-Za-z0-9.+_-]{1,64}$'
    if ($env:AGY_PTC_BUILD_ID -and ($env:AGY_PTC_BUILD_ID -cmatch $pattern)) {
        return $env:AGY_PTC_BUILD_ID
    }
    $cargoToml = Get-Content -Path (Join-Path $repoRoot 'Cargo.toml') -Raw
    $verMatch = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
    if (-not $verMatch.Success) { throw '无法从 Cargo.toml 解析 package.version' }
    $pkgVer = $verMatch.Groups[1].Value

    if (Get-Command git -ErrorAction SilentlyContinue) {
        $shortHash = (& git -C $repoRoot --no-optional-locks rev-parse --short HEAD 2>$null | Out-String).Trim()
        $revOk = ($LASTEXITCODE -eq 0) -and (-not [string]::IsNullOrEmpty($shortHash))
        if ($revOk) {
            $porcelain = (& git -C $repoRoot --no-optional-locks status --porcelain -uno 2>$null | Out-String).Trim()
            if ($LASTEXITCODE -eq 0) {
                $candidate = if ([string]::IsNullOrEmpty($porcelain)) { "$pkgVer+$shortHash" } else { "$pkgVer+$shortHash-dirty" }
                if ($candidate -cmatch $pattern) {
                    return $candidate
                }
            }
        }
    }
    return $pkgVer
}

# 1. 运行时单文件：提交入库的产物必须与 runtime\src 一致（不一致时先 npm run build 并提交）。
#    npm run check 不依赖 node_modules（在 require('esbuild') 之前退出），所以打包不跑 npm ci。
Push-Location (Join-Path $root 'runtime')
try {
    Invoke-Step '检查运行时单文件与源码一致' { npm run check }
} finally {
    Pop-Location
}

# 2. 先过 fmt / clippy 门槛，再 release 构建 exe 并放进 plugin\bin\
Push-Location $root
try {
    Invoke-Step 'cargo fmt --check' { cargo fmt --check }
    Invoke-Step 'cargo clippy' { cargo clippy --all-targets --locked -- -D warnings }
    # exe 路径取自本次构建的产物消息，不写死 target\release（CARGO_TARGET_DIR、build.target-dir 都可能改它）
    $buildId = Resolve-BuildId $root
    Write-Host "==> 构建标识：$buildId"
    $prevBuildId = $env:AGY_PTC_BUILD_ID
    try {
        $env:AGY_PTC_BUILD_ID = $buildId
        Invoke-Step 'cargo build --release' {
            $script:exe = cargo build --release --locked --message-format=json-render-diagnostics |
                ForEach-Object { $_ | ConvertFrom-Json } |
                Where-Object { $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'agy-ptc' -and $_.executable } |
                Select-Object -Last 1 -ExpandProperty executable
        }
    } finally {
        if ($null -eq $prevBuildId) {
            Remove-Item Env:AGY_PTC_BUILD_ID -ErrorAction SilentlyContinue
        } else {
            $env:AGY_PTC_BUILD_ID = $prevBuildId
        }
    }
} finally {
    Pop-Location
}
if (-not $exe) { throw 'cargo build 的产物消息里没有 agy-ptc.exe' }
Write-Host "==> 本次构建的 exe：$exe"
Copy-Item $exe (Join-Path $bin 'agy-ptc.exe') -Force
Invoke-Step '自检版本号' { & (Join-Path $bin 'agy-ptc.exe') --version }

# 3. 可选：安装到插件根目录（只复制插件需要的文件）
# 安装清单：路径相对 plugin\，每行一项（不写逗号），测试 plugin_delivery::install_list_matches_tracked_plugin_files 会读这个数组，
# 要求它等于 git ls-files plugin 加上 bin\agy-ptc.exe。新增或删除插件文件时只改这里；目录从文件路径推导。
$installFiles = @(
    'plugin.json'
    'mcp_config.json'
    'INSTALL.md'
    'rules\AGENTS.md'
    'assets\logo.svg'
    'bin\agy-ptc.exe'
    'bin\agy-ptc-runtime.cjs'
)
if ($InstallTo) {
    $dest = Join-Path $InstallTo 'agy-ptc'
    foreach ($f in $installFiles) {
        $target = Join-Path $dest $f
        New-Item -ItemType Directory -Force (Split-Path $target -Parent) | Out-Null
        Copy-Item (Join-Path $plugin $f) $target -Force
    }
    Write-Host "==> 已安装到 $dest"
}
Write-Host "==> 完成：$bin"
