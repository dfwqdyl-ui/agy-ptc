# 一键安装 agy-ptc 插件（UTF-8 带 BOM 保存以兼容 Windows PowerShell 5.1 与 PowerShell 7）。
# 用法：
#   pwsh -File install.ps1                                          # 用户级安装（%USERPROFILE%\.gemini\config\plugins\agy-ptc）
#   pwsh -File install.ps1 -Scope Workspace -Workspace <工作区根>   # 工作区级安装（<工作区>\.agents\plugins\agy-ptc）
#   pwsh -File install.ps1 -InstallTo <插件根目录>                  # 显式指定插件根目录（优先级高于 -Scope）
#   pwsh -File install.ps1 -SourceDir <插件源目录>                  # 指定预编译插件源目录
#   pwsh -File install.ps1 -FromSource                             # 强制通过 package.ps1 从源码构建后安装
#   pwsh -File install.ps1 -SkipDoctor                             # 跳过安装后的 agy-ptc.exe doctor 自检
#   pwsh -File install.ps1 -WhatIf                                 # 仅预览将复制的目标路径，不写入磁盘
param(
    [ValidateSet('User', 'Workspace')]
    [string]$Scope = 'User',
    [string]$Workspace,
    [string]$InstallTo,
    [string]$SourceDir,
    [switch]$FromSource,
    [switch]$SkipDoctor,
    [switch]$WhatIf
)

$ErrorActionPreference = 'Stop'

# 与 package.ps1 的 $installFiles 保持一致（路径相对插件根目录）。
$installFiles = @(
    'plugin.json'
    'mcp_config.json'
    'INSTALL.md'
    'rules\AGENTS.md'
    'assets\logo.svg'
    'bin\agy-ptc.exe'
    'bin\agy-ptc-runtime.cjs'
)

$releaseHint = '请从 GitHub Releases 下载预编译包（https://github.com/dfwqdyl-ui/agy-ptc/releases），或安装 Rust 工具链后在仓库根目录运行 pwsh -File package.ps1 从源码构建。'

function Resolve-FullPath([string]$path) {
    return $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($path)
}

function Get-MissingManifestFiles([string]$dir) {
    $missing = @()
    foreach ($rel in $installFiles) {
        $candidate = Join-Path $dir $rel
        if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            $missing += $rel
        }
    }
    return $missing
}

function Test-HasVmServerKey([string]$mcpConfigPath) {
    if (-not (Test-Path -LiteralPath $mcpConfigPath -PathType Leaf)) {
        return $false
    }
    try {
        $raw = Get-Content -LiteralPath $mcpConfigPath -Raw -Encoding UTF8
        $cfg = $raw | ConvertFrom-Json
        if ($null -ne $cfg -and $null -ne $cfg.mcpServers) {
            $prop = $cfg.mcpServers.PSObject.Properties['vm']
            return ($null -ne $prop)
        }
    } catch {
        # 第三方或损坏的 mcp_config.json 不应阻断安装检查。
    }
    return $false
}

function Test-NameClashWarnings([string]$pluginsRoot, [string]$destDir) {
    $destMcp = Join-Path $destDir 'mcp_config.json'
    if (Test-HasVmServerKey $destMcp) {
        Write-Warning "检测到目标目录已存在含 `"vm`" 服务键的 mcp_config.json（可能是旧版同名插件 Aliothmoon/agy-ptc）。请先运行 agy plugin list 确认并卸载旧插件，避免冲突。"
    }

    if (-not (Test-Path -LiteralPath $pluginsRoot -PathType Container)) {
        return
    }

    $siblings = Get-ChildItem -LiteralPath $pluginsRoot -Directory -ErrorAction SilentlyContinue
    foreach ($dir in $siblings) {
        if ($dir.Name -ceq 'agy-ptc') {
            continue
        }
        $sibMcp = Join-Path $dir.FullName 'mcp_config.json'
        $sibMeta = Join-Path $dir.FullName 'plugin.json'
        if (Test-HasVmServerKey $sibMcp) {
            Write-Warning "检测到同级插件目录 `"$($dir.Name)`" 含 `"vm`" 服务键，可能为旧版 Aliothmoon/agy-ptc；请先卸载旧插件后再启用本插件。"
            continue
        }
        if (Test-Path -LiteralPath $sibMeta -PathType Leaf) {
            try {
                $raw = Get-Content -LiteralPath $sibMeta -Raw -Encoding UTF8
                $meta = $raw | ConvertFrom-Json
                if ($null -ne $meta -and $meta.name -ceq 'agy-ptc') {
                    Write-Warning "检测到同级插件目录 `"$($dir.Name)`" 的 plugin.json 名称同样为 `"agy-ptc`"，可能产生同名冲突；请检查并清理旧版本。"
                }
            } catch {
                # 忽略无法解析的同级插件清单。
            }
        }
    }
}

function Invoke-PackageBuild([string]$packageScript) {
    $pwshCmd = Get-Command pwsh -ErrorAction SilentlyContinue
    if ($null -ne $pwshCmd) {
        $shellExe = $pwshCmd.Source
    } else {
        $shellExe = (Get-Process -Id $PID).Path
    }
    Write-Host "==> 正在调用 package.ps1 从源码构建：$packageScript"
    & $shellExe -NoProfile -File $packageScript
    if ($LASTEXITCODE -ne 0) {
        throw "源码构建失败（退出码 $LASTEXITCODE）。$releaseHint"
    }
}

# 1. 解析目标插件根目录与最终安装目录（绝不修改任何原生客户端全局配置）。
if (-not [string]::IsNullOrWhiteSpace($InstallTo)) {
    $pluginsRoot = Resolve-FullPath $InstallTo
} elseif ($Scope -eq 'Workspace') {
    if ([string]::IsNullOrWhiteSpace($Workspace)) {
        Write-Error '使用 -Scope Workspace 时必须指定 -Workspace <工作区根目录>。'
        exit 1
    }
    $wsRoot = Resolve-FullPath $Workspace
    $pluginsRoot = Join-Path (Join-Path $wsRoot '.agents') 'plugins'
} else {
    if ([string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
        Write-Error '无法确定 %USERPROFILE%，请改用 -InstallTo 显式指定插件根目录。'
        exit 1
    }
    $pluginsRoot = Join-Path (Join-Path (Join-Path $env:USERPROFILE '.gemini') 'config') 'plugins'
}
$dest = Join-Path $pluginsRoot 'agy-ptc'

# 2. 解析插件源目录：优先 $SourceDir，其次 $PSScriptRoot\plugin，最后直接识别解压后的插件目录 $PSScriptRoot。
$scriptRoot = $PSScriptRoot
$packageScript = Join-Path $scriptRoot 'package.ps1'
$hasPackageScript = Test-Path -LiteralPath $packageScript -PathType Leaf
$explicitSource = -not [string]::IsNullOrWhiteSpace($SourceDir)

if ($explicitSource) {
    $resolvedSource = Resolve-FullPath $SourceDir
} else {
    $repoPlugin = Join-Path $scriptRoot 'plugin'
    $directManifest = Join-Path $scriptRoot 'plugin.json'
    $directExe = Join-Path (Join-Path $scriptRoot 'bin') 'agy-ptc.exe'
    if (Test-Path -LiteralPath $repoPlugin -PathType Container) {
        $resolvedSource = $repoPlugin
    } elseif ((Test-Path -LiteralPath $directManifest -PathType Leaf) -and (Test-Path -LiteralPath $directExe -PathType Leaf)) {
        $resolvedSource = $scriptRoot
    } else {
        $resolvedSource = $repoPlugin
    }
}

# 3. 检查是否需要从源码构建。
$missing = if (Test-Path -LiteralPath $resolvedSource -PathType Container) {
    Get-MissingManifestFiles $resolvedSource
} else {
    $installFiles
}

$needBuild = $FromSource -or ((-not $explicitSource) -and ($missing.Count -gt 0) -and $hasPackageScript)

if ($needBuild) {
    if (-not $hasPackageScript) {
        Write-Error "未找到构建脚本 $packageScript，无法从源码构建。$releaseHint"
        exit 1
    }
    if ($WhatIf) {
        Write-Host "[WhatIf] 将先执行源码构建：$packageScript"
        $resolvedSource = Join-Path $scriptRoot 'plugin'
    } else {
        try {
            Invoke-PackageBuild $packageScript
        } catch {
            Write-Error $_.Exception.Message
            exit 1
        }
        $resolvedSource = Join-Path $scriptRoot 'plugin'
        $missing = Get-MissingManifestFiles $resolvedSource
        if ($missing.Count -gt 0) {
            Write-Error ("构建后仍缺少清单文件：{0}。{1}" -f ($missing -join ', '), $releaseHint)
            exit 1
        }
    }
} elseif ($missing.Count -gt 0) {
    Write-Error ("源目录 `"$resolvedSource`" 缺少插件清单文件：{0}。{1}" -f ($missing -join ', '), $releaseHint)
    exit 1
}

# 4. 安装前检查同名冲突。
Test-NameClashWarnings $pluginsRoot $dest

# 5. 预览或复制安装清单文件（幂等覆盖，绝不改动全局配置或同级其他插件）。
Write-Host "==> 源目录：$resolvedSource"
Write-Host "==> 安装目标：$dest"
Write-Host '==> 说明：本脚本仅写入上述 agy-ptc 目录，不会修改任何 Antigravity 全局配置文件。'

function Resolve-CanonicalDir([string]$Path) {
    $full = [System.IO.Path]::GetFullPath($Path).TrimEnd('\', '/')
    $cur = $full
    for ($depth = 0; $depth -lt 8; $depth++) {
        if (-not (Test-Path -LiteralPath $cur)) { break }
        try {
            $item = Get-Item -LiteralPath $cur -Force -ErrorAction Stop
            $target = $item.Target
            if ($target -is [array]) { $target = $target[0] }
            if ([string]::IsNullOrWhiteSpace($target)) { break }
            if (-not [System.IO.Path]::IsPathRooted($target)) {
                $target = Join-Path (Split-Path -Parent $cur) $target
            }
            $next = [System.IO.Path]::GetFullPath($target).TrimEnd('\', '/')
            if ([string]::Equals($next, $cur, [System.StringComparison]::OrdinalIgnoreCase)) { break }
            $cur = $next
        } catch {
            break
        }
    }
    return $cur
}

$normSource = Resolve-CanonicalDir $resolvedSource
$normDest = Resolve-CanonicalDir $dest
$isSameDir = [string]::Equals($normSource, $normDest, [System.StringComparison]::OrdinalIgnoreCase)

if ($WhatIf) {
    if ($isSameDir) {
        Write-Host "[WhatIf] 源目录与目标目录相同，将跳过复制：$dest"
    } else {
        foreach ($rel in $installFiles) {
            $srcFile = Join-Path $resolvedSource $rel
            $dstFile = Join-Path $dest $rel
            Write-Host "[WhatIf] 将复制：$srcFile -> $dstFile"
        }
    }
    Write-Host '[WhatIf] 预览完成，未写入任何文件。'
    exit 0
}

if ($isSameDir) {
    Write-Host "==> 源目录与目标目录相同，已就位，跳过复制：$dest"
} else {
    try {
        foreach ($rel in $installFiles) {
            $srcFile = Join-Path $resolvedSource $rel
            $dstFile = Join-Path $dest $rel
            $parent = Split-Path -Path $dstFile -Parent
            if (-not (Test-Path -LiteralPath $parent -PathType Container)) {
                New-Item -ItemType Directory -Path $parent -Force | Out-Null
            }
            Copy-Item -LiteralPath $srcFile -Destination $dstFile -Force
        }
    } catch {
        Write-Error "复制插件文件失败（若 agy-ptc.exe 正在被占用，请先退出 Antigravity 客户端后重试）：$($_.Exception.Message)"
        exit 1
    }
    Write-Host "==> 已成功安装 agy-ptc（共 $($installFiles.Count) 个文件）到：$dest"
}

# 6. 可选运行 doctor 自检。
if ($SkipDoctor) {
    Write-Host '==> 已跳过 doctor 自检（-SkipDoctor）。请重启 Antigravity 客户端使插件生效。'
    exit 0
}

$doctorExe = Join-Path (Join-Path $dest 'bin') 'agy-ptc.exe'
Write-Host "==> 正在运行环境自检：$doctorExe doctor"
$prevErrorAction = $ErrorActionPreference
try {
    # Windows PowerShell 5.1 在 Stop 下会将原生命令 stderr 转为终止性 RemoteException，需临时降级以便输出诊断指引。
    $ErrorActionPreference = 'Continue'
    $doctorOutput = @(& $doctorExe doctor 2>&1)
    $doctorExit = $LASTEXITCODE
} finally {
    $ErrorActionPreference = $prevErrorAction
}
foreach ($line in $doctorOutput) {
    Write-Host "    $line"
}

if ($doctorExit -ne 0) {
    Write-Warning "环境自检（agy-ptc.exe doctor）未通过（退出码 $doctorExit）。"
    Write-Warning '排查提示：请确认已安装 Node.js 24+ 并加入 PATH（或设置 AGY_PTC_NODE 指向 node.exe），然后检查上方标记为 MISSING/FAIL 的项目；修复后可重新运行 doctor 验证。'
    exit $doctorExit
}

Write-Host '==> 环境自检通过！请重启 Antigravity 客户端使插件生效。'
exit 0
