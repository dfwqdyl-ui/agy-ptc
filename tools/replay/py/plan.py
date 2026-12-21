# 回放计划：按 (仓库, 会话) 分组，组内按原步骤顺序；标出跳过原因、超时、是否服务类。
# 输出 plan.json：{repos: {key: 原仓库路径}, chains: [{repo, conv, cmds: [...]}], skipped: {...}}
# 链内序号（idx）= cmds 中的位置（从 1 起，含被跳过的命令），回归配对依赖它，规则改动要保持分组和排序不变。
# 用法：python -I plan.py <corpus.jsonl> <unique.jsonl> <参数 json> <plan.json 输出>
#   参数 json：{"repos": {key: 路径}, "skipPathPrefixes": [...], "allowPathPrefixes": [...], "home": "用户目录"}
import json, os, re, collections, sys

NETWORK = re.compile(r'(?i)(\b(pnpm|npm|yarn|bun)\s+(i|install|add|ci|update|up|upgrade|outdated|view|info|dlx|create|publish|login)\b|\bnpx\s+(-y|--yes)\b|'
                     r'\bpip3?\s+install|\buv\s+(pip|add|sync|tool)|\bcargo\s+(install|update|fetch|add|search|publish)|\bgit\s+(fetch|push|pull|clone|ls-remote|submodule\s+update)|'
                     r'\b(curl|wget|aria2c)\b|invoke-webrequest|\biwr\b|invoke-restmethod|\birm\b|\bgh\s|winget|choco|scoop|\bdownload\b|start-bitstransfer|\bnslookup|\bping\b|test-connection|test-netconnection|\bssh\b|\bscp\b)')
SENSITIVE_BASE = r'(\.gemini|\.claude|\.codex|\.agents[\\/]|\.ssh|\.aws|\.npmrc|\.git-credentials|\.netrc|appdata|\$env:(localappdata|appdata)|userprofile|\$home\b|~[\\/]|history|cookies?|credential'


def sensitive_re(home):
    # 用户目录由调用方传入（os.homedir），斜杠方向不限
    h = '[\\\\/]'.join(re.escape(x) for x in re.split(r'[\\/]', home.rstrip('\\/'))) if home else None
    return re.compile('(?i)' + SENSITIVE_BASE + ('|' + h if h else '') + ')')


ABS = re.compile(r'(?<![A-Za-z])([A-Za-z]:[\\/](?:[^\s"\'`;|&<>(){}$,*?]+))')
SERVICE = re.compile(r'(?i)\b(dev|serve|server|preview|watch|http\.server|tauri\s+dev|electron\s+\.|start-process)\b')


def norm(p):
    return os.path.normcase(os.path.normpath(p))


def within(p, root):
    p, root = norm(p), norm(root)
    return p == root or p.startswith(root if root.endswith(os.sep) else root + os.sep)


def main(corpus, unique, params, out_path):
    P = json.load(open(params, encoding='utf-8'))
    REPOS = P['repos']
    SENSITIVE = sensitive_re(P.get('home'))
    skip_pfx = [norm(x) for x in P.get('skipPathPrefixes') or []]
    allow_pfx = [norm(x) for x in P.get('allowPathPrefixes') or []]
    rs = [json.loads(l) for l in open(corpus, encoding='utf-8')]
    us = {}
    for l in open(unique, encoding='utf-8'):
        u = json.loads(l)
        us[u['cmd_hash']] = u
    rc = [r for r in rs if r['tool'] == 'run_command']
    # 仓库根按长度倒序，保证嵌套的 worktree 优先匹配
    roots = sorted(REPOS.items(), key=lambda kv: -len(kv[1]))

    def which(p):
        for k, v in roots:
            if within(p, v):
                return k
        return None
    chains = collections.defaultdict(list); skipped = collections.Counter(); per_repo_skip = collections.defaultdict(collections.Counter)
    for r in sorted(rc, key=lambda r: (r['conv'], r['step'])):
        eff = r.get('lead_cd') or r['cwd']
        repo = which(eff) if eff else None
        if not repo:
            continue
        cmd = r['command']
        why = None
        if r['secret']:
            why = '含密钥'
        elif NETWORK.search(cmd or ''):
            why = '需要网络'; r['_m'] = NETWORK.search(cmd).group(0)
        elif SENSITIVE.search(cmd):
            why = '读写敏感位置'
        else:
            for m in ABS.finditer(cmd):
                p = m.group(1).rstrip('.,:')
                if which(p):
                    continue
                if any(within(p, x) for x in skip_pfx) and not any(within(p, x) for x in allow_pfx):
                    why = '引用未建副本的原仓库/用户目录路径'; break
        rel = os.path.relpath(norm(r['cwd']), norm(REPOS[repo])) if r['cwd'] and within(r['cwd'], REPOS[repo]) else '.'
        dur = r['duration_s'] or 0
        is_service = bool(r.get('is_daemon')) or (bool(SERVICE.search(cmd or '')) and not re.search(r'(?i)\b(test|build|lint|check)\b', cmd or ''))
        timeout = 8000 if is_service else int(min(170000, max(30000, dur * 1500)))
        item = dict(conv=r['conv'], step=r['step'], source=r['source'], cmd_hash=r['cmd_hash'], uid=us.get(r['cmd_hash'], {}).get('id'),
                    command=None if r['secret'] else cmd, cwd_rel=rel, hist_exit=r['exit_code'], hist_dur=r['duration_s'], hist_bytes=r['output_bytes'],
                    background=r['background'], service=is_service, timeout_ms=timeout, skip=why,
                    cls=us.get(r['cmd_hash'], {}).get('cls'), skip_match=r.get('_m'), tags=us.get(r['cmd_hash'], {}).get('tags'))
        if why:
            skipped[why] += 1; per_repo_skip[repo][why] += 1
        chains[(repo, r['conv'])].append(item)
    out = dict(repos=REPOS, chains=[dict(repo=k[0], conv=k[1], cmds=v) for k, v in chains.items()], skipped=dict(skipped),
               per_repo_skip={k: dict(v) for k, v in per_repo_skip.items()})
    json.dump(out, open(out_path, 'w', encoding='utf-8'), ensure_ascii=False)
    tot = collections.Counter(); run = collections.Counter(); ses = collections.Counter()
    for c in out['chains']:
        ses[c['repo']] += 1
        for x in c['cmds']:
            tot[c['repo']] += 1; run[c['repo']] += (x['skip'] is None)
    for k in REPOS:
        print(k, 'sessions', ses[k], 'cmds', tot[k], 'replayable', run[k], dict(per_repo_skip[k]))


if __name__ == '__main__':
    main(*sys.argv[1:5])
