# 规范化去重、语法特征统计、分类：corpus.jsonl → unique.jsonl。
# 用法：python -I classify.py <corpus.jsonl> <unique.jsonl>
import json, re, os, sys, collections, statistics, shlex

RO_CMDLETS = set('''get-childitem gci ls dir get-content gc cat type select-string sls select-object select where-object where ? foreach-object % foreach
sort-object sort group-object group measure-object measure format-table ft format-list fl format-wide fw out-string out-null out-host test-path resolve-path
split-path join-path get-item gi get-itemproperty gp get-itempropertyvalue gpv get-command gcm get-process ps get-ciminstance gcim get-wmiobject gwmi get-date
get-location gl pwd write-output echo write-host write write-error write-warning write-verbose convertfrom-json convertto-json get-filehash get-acl compare-object
diff get-psdrive get-service gsv get-help help get-member gm get-variable gv get-module get-hotfix get-winevent get-netipaddress get-nettcpconnection
get-alias gal get-filehash get-uptime get-computerinfo get-volume get-disk get-psprovider get-culture get-host get-history get-pnpdevice get-itemproperty
get-appxpackage get-package get-installedmodule get-psreadlineoption get-executionpolicy get-timezone get-random get-unique convertto-csv convertfrom-csv
convertto-xml select-xml out-default tee? format-hex fhx get-childitem cd set-location sl chdir push-location pushd pop-location popd measure-command
new-timespan get-counter get-scheduledtask get-localuser get-netadapter get-smbshare get-printer get-clipboard? exit return break continue throw
start-sleep sleep get-itempropertyvalue test-connection? test-json get-error get-job receive-job wait-job get-runspace out-gridview? new-object
'''.split())
RO_CMDLETS = {c for c in RO_CMDLETS if not c.endswith('?')}
KEYWORDS = set('if else elseif foreach for while do until switch try catch finally return param function filter begin process end trap break continue exit throw in -and -or -not'.split())
RO_EXES = set('''rg fd grep egrep fgrep ls cat head tail wc which where whoami hostname tree file stat du df sort uniq jq diff cmp sha256sum md5sum sha1sum
tasklist netstat ipconfig systeminfo ver echo printf true false test nvidia-smi basename dirname realpath readlink date uname env? id
findstr more less cut tr column nl od xxd hexdump strings type where.exe whoami.exe ripgrep tokei cloc scc dust bat eza exa lsd sd? rga
'''.split())
RO_EXES = {c for c in RO_EXES if not c.endswith('?')}
VERSION_FLAGS = {'--version', '-v', '-V', 'version', '--help', '-h', '/?'}
VERSION_EXES = set('node npm pnpm npx yarn bun deno python python3 py pip pip3 cargo rustc rustup go java javac dotnet gcc clang cmake ninja make msbuild '
                   'git gh code pwsh powershell bash sh uv uvx ruff tsc vite esbuild ffmpeg ffprobe magick 7z docker wsl agy codex claude winget choco scoop '
                   'gemini fastsh conda nvcc'.split())
GIT_RO = set('status log show diff rev-parse ls-files ls-tree cat-file blame describe grep shortlog show-ref merge-base rev-list for-each-ref reflog '
             'check-ignore name-rev count-objects whatchanged var help version'.split())
SE_WORDS = re.compile(r'(?i)\b(remove-item|rm|rmdir|del|erase|rd|ri|set-content|sc|add-content|ac|out-file|new-item|ni|md|mkdir|copy-item|cp|copy|cpi|move-item|mv|move|mi|'
                      r'rename-item|ren|rni|set-item|si|clear-content|clc|tee-object|tee|start-process|saps|start|start-job|invoke-webrequest|iwr|curl|wget|invoke-restmethod|irm|'
                      r'invoke-expression|iex|invoke-item|ii|stop-process|kill|spps|taskkill|set-itemproperty|sp|new-itemproperty|remove-itemproperty|expand-archive|'
                      r'compress-archive|set-acl|set-location-ws|export-csv|export-clixml|install-module|install-package|set-executionpolicy|register-|unregister-|'
                      r'set-service|restart-service|stop-service|start-service|new-service|set-clipboard|scb)\b')
SE_DOTNET = re.compile(r'(?i)::\s*(Write|Append|Delete|Create|Move|Copy|Replace|Set|Start|Kill|Exit|Encrypt|Decrypt|Open(?!Read))')


def norm(cmd):
    c = cmd.replace('\r\n', '\n').strip()
    return re.sub(r'[ \t]+', ' ', c)


def strip_strings(c):
    # 去掉字符串字面量内容（保留引号），用于找语法特征和命令词
    c = re.sub(r'@"[\s\S]*?"@|@\'[\s\S]*?\'@', ' "HS" ', c)
    c = re.sub(r"'(?:[^']|'')*'", " 'S' ", c)
    c = re.sub(r'"(?:[^"`]|`.|"")*"', ' "S" ', c)
    c = re.sub(r'<#[\s\S]*?#>', ' ', c)
    c = re.sub(r'(^|[\s;])#[^\n]*', r'\1', c)
    return c


def features(cmd):
    s = strip_strings(cmd)
    f = {}
    f['pipe'] = bool(re.search(r'(?<!\|)\|(?!\|)', s))
    f['and_or'] = bool(re.search(r'&&|\|\|', s))
    f['semicolon'] = ';' in s
    f['redirect'] = bool(re.search(r'(\d|\*)?>>?(?!&)|2>&1|\*>', s))
    f['redirect_file'] = bool(re.search(r'(?<![\d*])>>?\s*(?!\$null|&|NUL\b)[^\s]', s, re.I)) or bool(re.search(r'[12*]>>?\s*(?!\$null|&1|&2|NUL\b)[^\s]', s, re.I))
    f['env_var'] = '$env:' in cmd.lower()
    f['nested_quotes'] = ('"' in cmd and "'" in cmd) or '\\"' in cmd or '`"' in cmd or '""' in cmd
    f['non_ascii'] = any(ord(ch) > 127 for ch in cmd)
    f['multiline'] = '\n' in cmd.strip()
    f['here_string'] = bool(re.search(r'@["\']\s*\n', cmd))
    f['background_start'] = bool(re.search(r'(?i)\b(start-process|saps|start-job|start\s+/b|start\s+""|-NoNewWindow|Start-ThreadJob)\b|&\s*$', s))
    f['variable'] = bool(re.search(r'\$(?!null\b|true\b|false\b)[A-Za-z_{(]', s))
    f['subexpr'] = '$(' in s or '@(' in s
    f['scriptblock'] = '{' in s
    f['backtick'] = '`' in cmd
    f['call_op'] = bool(re.search(r'(^|[;|(\s])&\s*["\'$]', cmd))
    f['dotnet'] = '::' in s
    return f


def segments(s):
    # s 已去字符串；按语句与管道切分，取每段首词
    parts = re.split(r'\|\||&&|[|;\n{}()]', s)
    words = []
    for p in parts:
        p = p.strip()
        if not p:
            continue
        if re.match(r'^&\s*', p):
            words.append(('&CALL', p)); continue
        p = re.sub(r'^\.\s+', '. ', p)
        # 赋值语句：检查等号右边
        p = re.sub(r'^(\[[^\]]*\]\s*)?\$[\w:.\[\]{}]+\s*[-+*/]?=\s*', '', p).strip()
        if not p:
            continue
        m = re.match(r'(\S+)(.*)', p)
        if m:
            words.append((m.group(1), m.group(2).strip()))
    return words


def exe_name(w):
    w = w.strip('"\'')
    b = re.split(r'[\\/]', w)[-1].lower()
    return re.sub(r'\.(exe|cmd|bat|ps1)$', '', b)


def git_ro(rest):
    toks = rest.split()
    i = 0
    while i < len(toks) and toks[i].startswith('-'):
        if toks[i] in ('-C', '-c', '--git-dir', '--work-tree'):
            i += 2
        else:
            i += 1
    if i >= len(toks):
        return True
    sub = toks[i]; args = toks[i + 1:]
    if sub in GIT_RO:
        return not any(a in ('--output', '-o') or a.startswith('--output=') for a in args) and not (sub == 'diff' and '--no-index' in args and False)
    if sub == 'branch':
        return all(a in ('-a', '-v', '-vv', '-r', '--list', '--show-current', '--all', '--merged', '--no-merged', '--contains', '-l') or a.startswith('--format') or a.startswith('--sort') or not a.startswith('-') and False for a in args) or not args
    if sub == 'stash':
        return bool(args) and args[0] in ('list', 'show')
    if sub == 'tag':
        return not args or args[0] in ('-l', '--list', '-n', '--contains', '--points-at')
    if sub == 'remote':
        return not args or args[0] in ('-v', 'show', 'get-url')
    if sub == 'config':
        return any(a in ('--get', '--list', '-l', '--get-all', '--get-regexp', '--show-origin') for a in args)
    if sub == 'worktree':
        return bool(args) and args[0] == 'list'
    if sub == 'submodule':
        return bool(args) and args[0] == 'status'
    return False


def classify_ro(cmd):
    s = strip_strings(cmd)
    f = features(cmd)
    if f['redirect_file'] or SE_WORDS.search(s) or SE_DOTNET.search(s):
        return False, 'se-word'
    for w, rest in segments(s):
        lw = w.lower()
        if lw == '&call':
            return False, 'call-operator'
        if lw == '.' or re.match(r'^\.{1,2}[\\/]', lw):
            return False, 'script-path'
        if lw in KEYWORDS or lw.startswith('$') or lw.startswith('"') or lw.startswith("'") or re.match(r'^[-+\d.,@\[\]=!<>]', lw) or lw in ('=', 'else', '}', '{'):
            if lw.startswith('[') and '::' in lw and SE_DOTNET.search(lw):
                return False, 'dotnet'
            continue
        if lw in RO_CMDLETS:
            continue
        e = exe_name(w)
        if e in RO_EXES:
            if e in ('sed',):
                return False, 'sed'
            continue
        if e == 'git':
            if git_ro(rest):
                continue
            return False, 'git-write'
        if e in ('find',) and not re.search(r'-delete|-exec|-ok', rest):
            continue
        if e == 'sed' and not re.search(r'(^|\s)-i', rest):
            continue
        if e in VERSION_EXES and rest.split()[:1] and rest.split()[0] in VERSION_FLAGS and len(rest.split()) == 1:
            continue
        if e in ('npm', 'pnpm', 'yarn') and rest.split()[:1] and rest.split()[0] in ('ls', 'list', 'why', 'view', 'outdated', 'config', 'root', 'bin', 'prefix'):
            if rest.split()[0] in ('view', 'outdated'):
                return False, 'network'
            if rest.split()[0] == 'config' and not re.search(r'\b(get|list)\b', rest):
                return False, 'npm-config'
            continue
        if e == 'gh' and rest.split()[:1] and rest.split()[0] in ('auth',):
            return False, 'gh-auth'
        return False, 'unknown:' + e
    return True, 'allowlist'


def argv_simple(cmd):
    c = cmd.strip()
    if '\n' in c or re.search(r'[|;&<>`$(){}@%*?\[\]]', strip_strings(c)) or '$' in c or '`' in c:
        return None
    try:
        toks = shlex.split(c, posix=False)
    except ValueError:
        return None
    if not toks:
        return None
    toks = [t[1:-1] if len(t) >= 2 and t[0] == t[-1] and t[0] in '"\'' else t for t in toks]
    if any("'" in t or '"' in t for t in toks):
        return None
    first = toks[0].lower()
    if first in RO_CMDLETS or first in KEYWORDS or '-' in first and not os.path.splitext(first)[1] and not re.search(r'[\\/]', first) and first.count('-') == 1 and first.split('-')[0] in ('get', 'set', 'new', 'remove', 'select', 'test', 'write', 'out', 'format', 'convertto', 'convertfrom', 'measure', 'sort', 'where', 'foreach', 'invoke', 'start', 'stop', 'add', 'clear', 'copy', 'move', 'rename', 'join', 'split', 'resolve', 'push', 'pop', 'import', 'export', 'compare', 'group'):
        return None
    return toks


def long_category(cmd, rec):
    c = cmd.lower()
    if rec.get('is_daemon') or re.search(r'\b(dev|serve|server|preview|watch|http\.server|start-process)\b', c) and not re.search(r'\b(test|build)\b', c):
        return '服务'
    if re.search(r'\b(install|add|i|ci|restore|sync|pip|winget|choco|scoop|rustup)\b', c) and re.search(r'\b(npm|pnpm|yarn|bun|pip|uv|cargo|winget|choco|scoop|dotnet|rustup|conda)\b', c):
        return '安装'
    if re.search(r'\b(curl|wget|invoke-webrequest|iwr|git\s+(clone|fetch|pull)|download|huggingface|hf_hub|gh\s+release\s+download|aria2c)\b', c):
        return '下载'
    if re.search(r'\b(test|vitest|jest|pytest|playwright|mocha|nextest|e2e|check|lint|typecheck|tsc\s+--noemit|eslint|clippy)\b', c):
        return '测试'
    if re.search(r'\b(build|compile|tsc|vite|webpack|esbuild|msbuild|cmake|make|ninja|cargo\s+b|package|bundle|electron-builder|pack)\b', c):
        return '构建'
    return '其他'


def main(corpus, unique):
    rs = [json.loads(l) for l in open(corpus, encoding='utf-8')]
    groups = collections.OrderedDict()
    for r in rs:
        if r['secret']:
            key = ('SECRET', r['cmd_hash'])
        else:
            key = (r['tool'].split('[')[0] if r['tool'] == 'run_command' else r['tool'], norm(r['command'] or ''))
        groups.setdefault(key, []).append(r)
    uniq = []
    for (tool, nc), lst in groups.items():
        rep = sorted(lst, key=lambda x: (x.get('t_start') or 0))[-1]
        durs = [x['duration_s'] for x in lst if x['duration_s'] is not None]
        u = dict(tool=rep['tool'], source=sorted({x['source'] for x in lst}), count=len(lst), secret=rep['secret'], cmd_hash=rep['cmd_hash'],
                 command=None if rep['secret'] else rep['command'], cwd=rep['cwd'], cwd_source=rep['cwd_source'], lead_cd=rep['lead_cd'],
                 cwds=sorted({x['cwd'] for x in lst if x['cwd']})[:5], workspaces=rep.get('workspaces'),
                 background=any(x['background'] for x in lst), is_daemon=any(x.get('is_daemon') for x in lst),
                 polls=max((x.get('polls') or 0) for x in lst), still_notices=max((x.get('still_running_notices') or 0) for x in lst),
                 max_duration=max(durs) if durs else None, med_duration=statistics.median(durs) if durs else None,
                 max_output=max(x['output_bytes'] for x in lst), exit_codes=collections.Counter(str(x['exit_code']) for x in lst),
                 rep=dict(conv=rep['conv'], step=rep['result_step'], source=rep['source'], exit=rep['exit_code'], out_bytes=rep['output_bytes'],
                          duration=rep['duration_s'], has_fffd=rep['output_has_fffd']))
        import hashlib
        u['id'] = ('s' + rep['cmd_hash'][:12]) if tool == 'SECRET' else ('c' + hashlib.sha1(('%s\x00%s' % (tool, nc)).encode('utf-8')).hexdigest()[:12])
        if tool == 'SECRET':
            u['cls'] = '含密钥'; u['ro'] = False; u['ro_reason'] = 'secret'; u['features'] = None
        else:
            cmd = rep['command'] or ''
            u['features'] = features(cmd) if rep['tool'] == 'run_command' else None
            if rep['tool'] == 'run_command':
                ro, why = classify_ro(cmd)
            else:
                ro, why = False, 'non-pwsh-source'
            u['ro'] = ro; u['ro_reason'] = why
            is_long = u['background'] or (u['max_duration'] or 0) > 30
            u['cls'] = '长任务' if is_long else ('只读' if ro else '有副作用')
            u['argv'] = argv_simple(cmd) if rep['tool'] == 'run_command' else None
            u['exes'] = sorted({exe_name(w) for w, _ in segments(strip_strings(cmd)) if not re.match(r'^[$\'"\[\-\d@=!<>{}.,#:&]', w) and w.lower() not in KEYWORDS}) if rep['tool'] == 'run_command' else []
            if is_long:
                u['long_cat'] = long_category(cmd, rep)
            u['tags'] = sorted(k for k, v in (u['features'] or {}).items() if v) + (['argv_simple'] if u.get('argv') else [])
        uniq.append(u)
    with open(unique, 'w', encoding='utf-8') as f:
        for u in uniq:
            f.write(json.dumps(u, ensure_ascii=False) + '\n')
    print(json.dumps(dict(unique=len(uniq), cls=collections.Counter(u['cls'] for u in uniq)), ensure_ascii=False))


if __name__ == '__main__':
    main(sys.argv[1], sys.argv[2])
