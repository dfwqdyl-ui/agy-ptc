# 干净卸载 agy-ptc 插件（UTF-8 带 BOM 保存以兼容 Windows PowerShell 5.1 与 PowerShell 7）。
# 用法：
#   pwsh -File uninstall.ps1                                        # 卸载用户级插件
#   pwsh -File uninstall.ps1 -Scope Workspace -Workspace <工作区根> # 卸载工作区级插件
#   pwsh -File uninstall.ps1 -InstallTo <插件根目录>                # 显式指定插件根目录（优先级高于 -Scope）
#   pwsh -File uninstall.ps1 -CleanTemp                             # 额外清理临时目录（默认 %TEMP%\agy-ptc）
#   pwsh -File uninstall.ps1 -PurgeData                             # 额外清理临时目录与统计数据目录（默认 %LOCALAPPDATA%\agy-ptc）
#   pwsh -File uninstall.ps1 -WhatIf                                # 仅预览将删除的路径，不写入磁盘
param(
    [ValidateSet('User', 'Workspace')]
    [string]$Scope = 'User',
    [string]$Workspace,
    [string]$InstallTo,
    [switch]$CleanTemp,
    [switch]$PurgeData,
    [string]$TempDir = (Join-Path ([System.IO.Path]::GetTempPath()) 'agy-ptc'),
    [string]$DataDir = $(if ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA 'agy-ptc' } else { '' }),
    [switch]$WhatIf
)

$ErrorActionPreference = 'Stop'

function Resolve-FullPath([string]$path) {
    return $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($path)
}

function Assert-AgyPtcLeaf([string]$rawPath, [string]$label) {
    if ([string]::IsNullOrWhiteSpace($rawPath)) {
        throw "拒绝清理${label}：路径为空。"
    }
    $trimmed = $rawPath.TrimEnd('\', '/')
    if ([string]::IsNullOrWhiteSpace($trimmed)) {
        throw "拒绝清理${label}：路径不能为根目录（$rawPath）。"
    }
    $full = Resolve-FullPath $trimmed
    $fullTrimmed = $full.TrimEnd('\', '/')
    $leaf = [System.IO.Path]::GetFileName($fullTrimmed)
    $parent = [System.IO.Path]::GetDirectoryName($fullTrimmed)
    if (($leaf -cne 'agy-ptc') -or [string]::IsNullOrWhiteSpace($parent)) {
        throw "拒绝清理${label}：安全校验失败，目标目录末段名必须严格为 agy-ptc（实际：$full）。"
    }
    return $fullTrimmed
}

function Remove-ValidatedDataDir([string]$fullPath, [string]$label, [bool]$dryRun) {
    if (-not (Test-Path -LiteralPath $fullPath)) {
        Write-Host "==> 未发现${label}（无需清理）：$fullPath"
        return
    }
    if ($dryRun) {
        Write-Host "[WhatIf] 将清理${label}：$fullPath"
        return
    }
    try {
        Remove-Item -LiteralPath $fullPath -Recurse -Force
        Write-Host "==> 已清理${label}：$fullPath"
    } catch {
        throw "清理${label}失败（$fullPath）：$($_.Exception.Message)"
    }
}

# 1. 解析目标插件目录（绝不删除上层插件根目录、同级其他插件或原生客户端全局配置）。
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

# 2. 先校验待清理的数据目录路径合法性，再执行任何删除操作。
$targetsToClean = @()
try {
    if ($CleanTemp -or $PurgeData) {
        $targetsToClean += @{ Label = '临时目录'; Path = (Assert-AgyPtcLeaf $TempDir '临时目录') }
    }
    if ($PurgeData) {
        $targetsToClean += @{ Label = '统计数据目录'; Path = (Assert-AgyPtcLeaf $DataDir '统计数据目录') }
    }
} catch {
    Write-Error $_.Exception.Message
    exit 1
}

# 3. 校验并删除插件目录。
if (-not (Test-Path -LiteralPath $dest)) {
    Write-Host "==> 未发现已安装的 agy-ptc：$dest"
} else {
    $manifestPath = Join-Path $dest 'plugin.json'
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        Write-Error "拒绝删除：目标目录缺少 plugin.json，无法确认是 agy-ptc 插件（$dest）。请核对路径后再试。"
        exit 1
    }
    try {
        $raw = Get-Content -LiteralPath $manifestPath -Raw -Encoding UTF8
        $meta = $raw | ConvertFrom-Json
    } catch {
        Write-Error "拒绝删除：无法解析目标目录的 plugin.json（$manifestPath）：$($_.Exception.Message)"
        exit 1
    }
    if (($null -eq $meta) -or ($meta.name -cne 'agy-ptc')) {
        $actualName = if ($null -ne $meta) { [string]$meta.name } else { '<empty>' }
        Write-Error "拒绝删除：目标目录 plugin.json 的 name 不是 agy-ptc（实际：$actualName，路径：$dest）。"
        exit 1
    }

    if ($WhatIf) {
        Write-Host "[WhatIf] 将删除插件目录：$dest"
    } else {
        try {
            Remove-Item -LiteralPath $dest -Recurse -Force
            Write-Host "==> 已卸载 agy-ptc：$dest"
        } catch {
            Write-Error "卸载失败：请先退出 Antigravity 客户端后重试卸载（路径：$dest；详情：$($_.Exception.Message)）。"
            exit 1
        }
    }
}

# 4. 可选清理临时目录与统计数据目录。
foreach ($item in $targetsToClean) {
    try {
        Remove-ValidatedDataDir $item.Path $item.Label ([bool]$WhatIf)
    } catch {
        Write-Error $_.Exception.Message
        exit 1
    }
}

if ($WhatIf) {
    Write-Host '[WhatIf] 预览完成，未删除任何文件。'
} else {
    Write-Host '==> 说明：本脚本未修改任何 Antigravity 全局配置文件或同级其他插件。'
}
exit 0
