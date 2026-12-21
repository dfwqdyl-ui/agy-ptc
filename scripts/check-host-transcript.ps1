<#
.SYNOPSIS
  解析 Antigravity 会话的 transcript_full.jsonl，列出所有 agy-ptc 的 MCP 工具调用，供手工验收判定。只读，不修改任何文件。

.DESCRIPTION
  兼容两种 agy-ptc MCP 工具调用形态（大小写敏感匹配，排除旧同名插件如 agy-ptc_vm / exec）：
  1. Eager 预加载形态：mcp_<Server>_<Tool>，其中 Server 匹配 agy-ptc_<任意>，Tool 严格为 run 或 run_code；
  2. Legacy 懒加载形态：call_mcp_tool，ServerName 匹配 agy-ptc_* 且 ToolName 严格为 run 或 run_code。
  外层逐行与内层字符串化 JSON 均以哈希表（-AsHashtable）反序列化，避免大小写重复键或空键跳过整批调用；
  中间损坏 JSON 行单独累计并在汇总段输出诊断计数（末尾半写残行不计入）。
  每次调用输出一行：序号、步骤号、工具名、参数摘要、状态、正文字节数、是否内联、耗时、标记与落盘路径；最后给汇总。
  正文字节数：结果 content 去掉开头的 Created At / Completed At 两行后的 UTF-8 字节数；
  当正文为空或纯空白且 error 为字符串时，标记与落盘路径回退扫描 error（正文字节数仍按正文计算）。
  配对规则：每条 PLANNER_RESPONSE 里的 tool_calls 与随后的非 PLANNER_RESPONSE 的 MODEL 步骤按顺序一一对应。

.PARAMETER Conversation
  会话 ID（brain 目录名）。
.PARAMETER Latest
  取最新的会话：transcript_full.jsonl 修改时间最晚的那个 brain 子目录。
.PARAMETER Path
  直接指定 transcript_full.jsonl（用来检查副本）。
.PARAMETER Client
  desktop（%USERPROFILE%\.gemini\antigravity\brain）或 cli（%USERPROFILE%\.gemini\antigravity-cli\brain）。默认 desktop。
.PARAMETER PidFile
  可选。文件里记录的进程号（可多个，按非数字字符分隔）必须都已退出，否则退出码为 1。

.EXAMPLE
  pwsh -File scripts\check-host-transcript.ps1 -Latest
  pwsh -File scripts\check-host-transcript.ps1 -Conversation <id> -PidFile E:\tmp\ptc-gc.pid
  pwsh -File scripts\check-host-transcript.ps1 -Path .\transcript_full-xxxx.jsonl
#>
[CmdletBinding(DefaultParameterSetName = 'Latest')]
param(
    [Parameter(ParameterSetName = 'Conversation', Mandatory)]
    [string]$Conversation,

    [Parameter(ParameterSetName = 'Latest')]
    [switch]$Latest,

    [Parameter(ParameterSetName = 'Path', Mandatory)]
    [string]$Path,

    [Parameter(ParameterSetName = 'Conversation')]
    [Parameter(ParameterSetName = 'Latest')]
    [ValidateSet('desktop', 'cli')]
    [string]$Client = 'desktop',

    [string]$PidFile
)
$ErrorActionPreference = 'Stop'
# 强制无 BOM UTF-8 控制台输出，防止管道捕获时乱码或带 BOM
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)

# ---- 定位 transcript ----
if ($PSCmdlet.ParameterSetName -eq 'Path') {
    $transcript = $Path
} else {
    $sub = if ($Client -eq 'cli') { 'antigravity-cli' } else { 'antigravity' }
    $brain = Join-Path $env:USERPROFILE ".gemini\$sub\brain"
    $rel = '.system_generated\logs\transcript_full.jsonl'
    if ($PSCmdlet.ParameterSetName -eq 'Conversation') {
        $transcript = Join-Path $brain (Join-Path $Conversation $rel)
    } else {
        if (-not (Test-Path -LiteralPath $brain)) { throw "找不到 brain 目录：$brain" }
        $newest = Get-ChildItem -LiteralPath $brain -Directory |
            ForEach-Object { Get-Item -LiteralPath (Join-Path $_.FullName $rel) -ErrorAction SilentlyContinue } |
            Sort-Object LastWriteTime -Descending | Select-Object -First 1
        if (-not $newest) { throw "$brain 下没有任何 transcript_full.jsonl" }
        $transcript = $newest.FullName
    }
}
if (-not (Test-Path -LiteralPath $transcript -PathType Leaf)) { throw "找不到 transcript：$transcript" }
$transcript = (Resolve-Path -LiteralPath $transcript).Path
Write-Output "transcript: $transcript"

# ---- 辅助函数 ----
# 值可能是 JSON 字符串（带引号的字符串，或序列化的对象），尽量以哈希表还原；还原失败就原样返回
# 单元逗号防止 PowerShell 在 return 时把空数组或单元素数组拆包
function ConvertFrom-MaybeJson($v) {
    if ($v -isnot [string]) { return ,$v }
    $t = $v.Trim()
    if ($t.StartsWith('"') -or $t.StartsWith('{') -or $t.StartsWith('[')) {
        try { return ,(ConvertFrom-Json -InputObject $t -AsHashtable -NoEnumerate) } catch { return ,$v }
    }
    return ,$v
}

function New-CallEntry([int]$step, [string]$server, [string]$tool, $rawArgs) {
    $entry = [pscustomobject]@{
        Step = $step; Server = $server; Tool = $tool
        Args = ConvertFrom-MaybeJson $rawArgs
        Status = 'NO_RESULT'; Bytes = $null; Inline = $null; Seconds = $null; Markers = @(); Err = ''; Spill = ''
    }
    $calls.Add($entry)
    return $entry
}

function Get-OneLine([string]$s, [int]$max) {
    $s = ($s -replace '\s+', ' ').Trim()
    if ($s.Length -gt $max) { return $s.Substring(0, $max) + '…' }
    return $s
}

$script:AllMarkers = @(
    '[truncated',
    '[timeout',
    '[queue timeout',
    '[return value truncated',
    '[exit',
    '[error]',
    '[clamped'
)
$script:TruncatedHeader = '[truncated: 省略 '
$script:PathSep = ' 行：'

# 从正文或错误回退文本提取现行协议标记与截断落盘路径（按整行边界区分路径与尾部 `；` 附注）
function Get-OutputSignals([string]$text) {
    $markers = @()
    $spill = ''
    if (-not $text) {
        return @{ Markers = $markers; Spill = $spill }
    }
    $markers = @($script:AllMarkers | Where-Object { $text.Contains($_) })
    foreach ($l in ($text -split "\r?\n")) {
        $idx = $l.IndexOf($script:TruncatedHeader, [System.StringComparison]::Ordinal)
        if ($idx -lt 0) { continue }
        $tail = $l.Substring($idx)
        $end = $tail.LastIndexOf(']')
        $m = if ($end -gt 0) { $tail.Substring(0, $end) } else { $tail }
        $sep = $m.IndexOf($script:PathSep, [System.StringComparison]::Ordinal)
        if ($sep -lt 0) { continue }
        $rest = $m.Substring($sep + $script:PathSep.Length)
        $candidate = ($rest -split '；', 2)[0].Trim()
        if ($candidate) {
            $spill = $candidate
            break
        }
    }
    return @{ Markers = $markers; Spill = $spill }
}

# ---- 解析 ----
$calls = New-Object System.Collections.Generic.List[object]
$pending = New-Object System.Collections.Generic.Queue[object]   # 最近一条 PLANNER_RESPONSE 里还没配上结果的调用
$endsWithNewline = $false
$fs = [System.IO.File]::Open($transcript, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
try {
    if ($fs.Length -gt 0) {
        [void]$fs.Seek(-1, [System.IO.SeekOrigin]::End)
        $lastByte = $fs.ReadByte()
        $endsWithNewline = ($lastByte -eq 0x0A -or $lastByte -eq 0x0D)
    }
} finally {
    $fs.Dispose()
}

$step = -1
$corruptCount = 0
$lastSyntaxErrorLineNo = -1
$lastNonEmptyLineNo = -1
$lineNo = 0
foreach ($line in [System.IO.File]::ReadLines($transcript, [System.Text.Encoding]::UTF8)) {
    $lineNo++
    if ([string]::IsNullOrWhiteSpace($line)) { continue }
    $lastNonEmptyLineNo = $lineNo
    try {
        $rec = $line | ConvertFrom-Json -AsHashtable -NoEnumerate
    } catch {
        $corruptCount++
        $lastSyntaxErrorLineNo = $lineNo
        continue
    }
    if ($rec -isnot [System.Collections.IDictionary]) {
        $corruptCount++
        continue
    }
    $step = if ($null -ne $rec['step_index']) { [int]$rec['step_index'] } else { $step + 1 }

    if ($rec['type'] -eq 'PLANNER_RESPONSE') {
        $pending.Clear()
        foreach ($tc in @($rec['tool_calls'])) {
            if (-not $tc) { continue }
            $entry = $null
            if ($tc -is [System.Collections.IDictionary]) {
                $tcName = [string]$tc['name']
                if ($tcName -cmatch '^mcp_(agy-ptc_.+?)_(run_code|run)$') {
                    $entry = New-CallEntry $step $Matches[1] $Matches[2] $tc['args']
                } elseif ($tcName -ceq 'call_mcp_tool') {
                    $tcArgs = ConvertFrom-MaybeJson $tc['args']
                    if ($tcArgs -is [System.Collections.IDictionary]) {
                        $server = [string](ConvertFrom-MaybeJson $tcArgs['ServerName'])
                        $tool = [string](ConvertFrom-MaybeJson $tcArgs['ToolName'])
                        if ($server -clike 'agy-ptc_*' -and ($tool -ceq 'run' -or $tool -ceq 'run_code')) {
                            $entry = New-CallEntry $step $server $tool $tcArgs['Arguments']
                        }
                    }
                }
            }
            $pending.Enqueue($entry)   # 非目标调用入队占位（$null），保证和结果的顺序一致
        }
        continue
    }
    if ($rec['source'] -eq 'MODEL' -and $pending.Count -gt 0) {
        $entry = $pending.Dequeue()
        if ($null -eq $entry) { continue }
        $entry.Status = [string]$rec['status']
        $content = [string]$rec['content']
        $lines = $content -split "`n"
        $created = $null; $completed = $null
        $skip = 0
        foreach ($l in ($lines | Select-Object -First 2)) {
            if ($l -match '^Created At: (\S+)') { $created = $Matches[1]; $skip++ }
            elseif ($l -match '^Completed At: (\S+)') { $completed = $Matches[1]; $skip++ }
        }
        $body = if ($skip -gt 0) { ($lines | Select-Object -Skip $skip) -join "`n" } else { $content }
        $entry.Bytes = [System.Text.Encoding]::UTF8.GetByteCount($body)
        $entry.Inline = -not $body.Contains('The output was large and was saved to:')
        if ($created -and $completed) {
            try {
                $entry.Seconds = [int][math]::Round(([datetimeoffset]::Parse($completed, [cultureinfo]::InvariantCulture) -
                                                     [datetimeoffset]::Parse($created, [cultureinfo]::InvariantCulture)).TotalSeconds)
            } catch { }
        }
        $rawErr = $rec['error']
        $scanText = if ([string]::IsNullOrWhiteSpace($body) -and ($rawErr -is [string])) { $rawErr } else { $body }
        $signals = Get-OutputSignals $scanText
        $entry.Markers = $signals.Markers
        $entry.Spill = $signals.Spill
        if ($rawErr -is [string]) {
            if ($rawErr) { $entry.Err = Get-OneLine $rawErr 60 }
        } elseif ($null -ne $rawErr) {
            $entry.Err = Get-OneLine ([string](ConvertTo-Json -InputObject $rawErr -Compress -Depth 5)) 60
        }
    }
}
# 仅当最后一个非空行是物理最后一行、文件不以换行符结尾且因 JSON 语法异常失败时，视为半写残行不计入
if (-not $endsWithNewline -and $lastSyntaxErrorLineNo -ge 0 -and $lastSyntaxErrorLineNo -eq $lastNonEmptyLineNo -and $lastNonEmptyLineNo -eq $lineNo) {
    $corruptCount--
}

# ---- 输出 ----
$i = 0
foreach ($c in $calls) {
    $i++
    $a = $c.Args
    $summary = ''
    if ($a -is [string]) { $summary = Get-OneLine $a 60 }
    elseif ($a -is [System.Collections.IDictionary]) {
        if ($null -ne $a['code']) { $summary = Get-OneLine ([string]$a['code']) 60 }
        elseif ($null -ne $a['argv']) {
            $argvVal = ConvertFrom-MaybeJson $a['argv']
            # 传入 -InputObject 时已是数组的 values 不能再加 -AsArray，否则会被双重包裹为 [[...]]
            $argvJson = if ($argvVal -is [System.Array]) {
                ConvertTo-Json -InputObject $argvVal -Compress -Depth 5
            } else {
                ConvertTo-Json -InputObject $argvVal -Compress -Depth 5 -AsArray
            }
            $summary = Get-OneLine ([string]$argvJson) 60
        }
        $extra = @()
        if ($null -ne $a['timeout_ms']) { $extra += "timeout_ms=$($a['timeout_ms'])" }
        if ($null -ne $a['max_output_bytes']) { $extra += "max_output_bytes=$($a['max_output_bytes'])" }
        if ($null -ne $a['cwd']) { $extra += "cwd=$($a['cwd'])" }
        if ($extra) { $summary += '  {' + ($extra -join ', ') + '}' }
    }
    $bytes = if ($null -ne $c.Bytes) { "$($c.Bytes) B" } else { '-' }
    $inline = if ($null -eq $c.Inline) { '-' } elseif ($c.Inline) { '内联' } else { '未内联' }
    $secs = if ($null -ne $c.Seconds) { "$($c.Seconds) s" } else { '-' }
    $marks = if ($c.Markers.Count) { $c.Markers -join ' ' } else { '无' }
    $err = if ($c.Err) { "  error=$($c.Err)" } else { '' }
    if ($c.Spill) { $err += "  落盘=$($c.Spill)" }
    Write-Output ("#{0} step={1} {2} | {3} | {4} | 正文 {5} | {6} | 耗时 {7} | 标记: {8}{9}" -f `
        $i, $c.Step, $c.Tool, $summary, $c.Status, $bytes, $inline, $secs, $marks, $err)
}

Write-Output '--- 汇总 ---'
if ($calls.Count -eq 0) {
    Write-Output '0 次调用（transcript 里没有 agy-ptc_* 服务的 run / run_code 调用）'
} else {
    $byStatus = $calls | Group-Object Status | Sort-Object Name | ForEach-Object { "$($_.Name)=$($_.Count)" }
    $maxBytes = ($calls | Where-Object { $null -ne $_.Bytes } | Measure-Object Bytes -Maximum).Maximum
    $maxSecs = ($calls | Where-Object { $null -ne $_.Seconds } | Measure-Object Seconds -Maximum).Maximum
    Write-Output "调用总数: $($calls.Count)"
    Write-Output "状态计数: $($byStatus -join ', ')"
    Write-Output "最大正文字节数: $(if ($null -ne $maxBytes) { "$maxBytes B" } else { '-' })"
    Write-Output "最长耗时: $(if ($null -ne $maxSecs) { "$maxSecs s" } else { '-' })"
}
Write-Output "中间损坏行: $corruptCount"

# ---- 进程检查 ----
$exitCode = 0
if ($PidFile) {
    Write-Output '--- 进程检查 ---'
    if (-not (Test-Path -LiteralPath $PidFile -PathType Leaf)) {
        Write-Output "PidFile 不存在：$PidFile（程序可能没执行到写 PID 那一步）"
        $exitCode = 1
    } else {
        $pids = [regex]::Matches((Get-Content -LiteralPath $PidFile -Raw), '\d+') | ForEach-Object { [int]$_.Value }
        if (-not $pids) { Write-Output "PidFile 里没有进程号：$PidFile"; $exitCode = 1 }
        foreach ($p in $pids) {
            $proc = Get-Process -Id $p -ErrorAction SilentlyContinue
            if ($proc) { Write-Output "PID $p 仍存活（$($proc.ProcessName)）"; $exitCode = 1 }
            else { Write-Output "PID $p 已退出" }
        }
        if ($exitCode -eq 0) { Write-Output '全部进程已退出（注意：PID 可能被系统复用，存活时请核对进程名）' }
    }
}
exit $exitCode
