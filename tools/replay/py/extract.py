# 从 Antigravity 桌面端/CLI 的 transcript_full.jsonl 提取命令类调用，用会话数据库补全 cwd、退出码、完整输出与时间。
# 只读暂存目录（tools/replay 先把白名单文件复制进来）；不接触 ~/.gemini 下的原件。
# 暂存布局：<stage>/<来源>/brain/<cid>/.system_generated/{logs/transcript_full.jsonl,steps/<n>/output.txt}、
#           <stage>/<来源>/conversations/<cid>.db（及 -wal）、<stage>/<来源>/conversation_summaries.db
# 用法：python -I extract.py <stage> <corpus.jsonl 输出> <统计 json 输出> [来源,来源...]
import sys, os, glob, json, re, hashlib, sqlite3, collections, datetime, urllib.parse
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from dbstep import decode_step, load

KEEP = 4096

# 命令里出现即视为“含密钥”，不回放、不引用原文
SECRET_CMD = re.compile(r'(?i)(token|api[-_]?key|\bapikey|secret|passw(or)?d|\bpwd=|authorization|bearer\b|\bsk-[A-Za-z0-9_-]{6,}|'
                        r'mcp_config|credential|\.env\b|printenv|\bgci\s+env:|get-childitem\s+env:|\bls\s+env:|\bdir\s+env:|'
                        r'\[environment\]::getenvironmentvariables|\bset\s*$|\benv\s*$|\benv\s*\||ghp_|github_pat_|\bAKIA|AIza|cookie|private[-_ ]?key|\.pem\b|id_rsa|oauth)')
# 输出里出现疑似密钥值
SECRET_OUT = re.compile(r'(\bsk-[A-Za-z0-9_-]{20,}|ghp_[A-Za-z0-9]{30,}|gho_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{20,}|\bAKIA[0-9A-Z]{16}\b|'
                        r'AIza[0-9A-Za-z_-]{35}|xox[abpr]-[A-Za-z0-9-]{10,}|eyJ[A-Za-z0-9_-]{15,}\.[A-Za-z0-9_-]{15,}\.|'
                        r'(?i:bearer)\s+[A-Za-z0-9._~+/=-]{20,}|'
                        r'(?i:api[_-]?key|access[_-]?token|refresh[_-]?token|client[_-]?secret|password|secret)["\']?\s*[:=]\s*["\']?[A-Za-z0-9_\-./+]{16,})')


def h(s):
    return hashlib.sha256(s.encode('utf-8', 'replace')).hexdigest()[:16]


def ts(sec_nanos):
    sec, nanos = sec_nanos
    if sec is None:
        return None
    return sec + (nanos or 0) / 1e9


def parse_iso(s):
    try:
        return datetime.datetime.fromisoformat(s.replace('Z', '+00:00')).timestamp()
    except Exception:
        return None


def strip_hdr(c):
    return re.sub(r'^(Created At:[^\n]*\n|Completed At:[^\n]*\n)+', '', c or '')


def hdr_times(c):
    a = re.findall(r'Created At: (\S+)', c or ''); b = re.findall(r'Completed At: (\S+)', c or '')
    return (parse_iso(a[0]) if a else None), (parse_iso(b[-1]) if b else None)


def cut(bs, n=KEEP):
    if len(bs) <= n:
        return bs.decode('utf-8', 'replace')
    return bs[:n].decode('utf-8', 'ignore')


def workspaces(sumdb):
    try:
        c = sqlite3.connect(sumdb)  # 暂存副本，可读写打开（WAL 副本只读打开可能失败）
        rows = dict(c.execute('select conversation_id, workspace_uris from conversation_summaries'))
        c.close()
    except Exception:
        return {}
    out = {}
    for k, v in rows.items():
        try:
            uris = json.loads(v) if v else []
        except Exception:
            uris = []
        ps = []
        for u in uris:
            p = urllib.parse.unquote(u.replace('file:///', ''))
            ps.append(p.replace('/', '\\'))
        out[k] = ps
    return out


LEAD_CD = re.compile(r'^\s*(?:cd|Set-Location|sl|pushd|Push-Location)\s+(?:-(?:Path|LiteralPath)\s+)?(["\']?)([A-Za-z]:[\\/][^"\';&|\r\n]*?)\1\s*(?:&&|;|\r?\n|$)', re.I)


def main(stage, corpus, stats, names):
    out = open(corpus, 'w', encoding='utf-8')
    st = collections.Counter()
    SOURCES = [(n, os.path.join(stage, n, 'brain'), os.path.join(stage, n, 'conversations') + os.sep,
                os.path.join(stage, n, 'conversation_summaries.db')) for n in names]
    for src, brain, dbdir, sumdb in SOURCES:
        ws = workspaces(sumdb)
        for f in sorted(glob.glob(brain + '/*/.system_generated/logs/transcript_full.jsonl')):
            cid = os.path.relpath(f, brain).replace('\\', '/').split('/')[0]
            gen = os.path.dirname(os.path.dirname(f))
            recs = []
            for l in open(f, encoding='utf-8', errors='replace'):
                try:
                    recs.append(json.loads(l))
                except Exception:
                    st['bad_line'] += 1
            by = {r['step_index']: r for r in recs}
            try:
                rows = load(dbdir + cid + '.db')
            except Exception:
                rows = None
                st[src, 'no_db'] += 1
            # 后台任务：完成通知、仍在运行通知、轮询次数
            fin, still, polls = {}, collections.Counter(), collections.Counter()
            for r in recs:
                c = r.get('content') or ''
                if r['type'] == 'SYSTEM_MESSAGE':
                    m = re.search(r'timestamp=(\S+) sender=(\S+/task-\d+) .*?content=Task id "[^"]+" finished with result:\n(.*)', c, re.S)
                    if m:
                        fin[m.group(2)] = (parse_iso(m.group(1)), m.group(3))
                    m = re.search(r'sender=(\S+/task-\d+) .*?content=Background command is still running', c, re.S)
                    if m:
                        still[m.group(1)] += 1
                for tc in r.get('tool_calls') or []:
                    if tc.get('name') == 'manage_task' and (tc.get('args') or {}).get('Action') == 'status':
                        polls[(tc['args'].get('TaskId') or '')] += 1
            wsp = ws.get(cid) or []
            for r in recs:
                if r['type'] != 'PLANNER_RESPONSE':
                    continue
                tcs = r.get('tool_calls') or []
                for i, tc in enumerate(tcs):
                    name = tc.get('name'); a = tc.get('args') or {}
                    kind = None
                    if name == 'run_command':
                        kind = 'run_command'
                    elif name == 'call_mcp_tool' and str(a.get('ServerName', '')).strip('"') in ('fastsh', 'agy-ptc_ptc', 'agy-sh') or (name == 'call_mcp_tool' and re.search(r'(sh|shell|exec|ptc)', str(a.get('ServerName', '')), re.I) and re.search(r'(run|exec|session|code)', str(a.get('ToolName', '')), re.I)):
                        kind = 'mcp'
                    elif name and name.startswith('mcp_') and re.search(r'(exec|run|shell)', name):
                        kind = 'mcp_direct'
                    if not kind:
                        continue
                    # 配对：先按 step+1+i，再用 DB 的工具名校验，不一致时在附近搜索
                    rs = r['step_index'] + 1 + i
                    pair = 'fallback'
                    d = None
                    if rows is not None:
                        want_tool = name
                        cand = [rs] + [r['step_index'] + 1 + k for k in range(len(tcs) + 6) if r['step_index'] + 1 + k != rs]
                        for s in cand:
                            if s in rows:
                                dd = decode_step(rows[s][1])
                                if dd['tool'] == want_tool and (kind != 'run_command' or (dd['args'] and json.loads(dd['args']).get('CommandLine') == a.get('CommandLine')) or (dd['cmd'] is not None and dd['cmd'] == a.get('CommandLine'))):
                                    d = dd; rs = s; pair = 'db_match'; break
                        if d is None:
                            pair = 'unmatched' if rs not in by else 'fallback'
                    res = by.get(rs)
                    if res is None:
                        pair = 'unmatched'
                    st[src, kind, pair] += 1
                    content = (res or {}).get('content') or ''
                    body = strip_hdr(content)
                    rec = dict(source=src, conv=cid, step=r['step_index'], result_step=rs, tool=name, pair=pair,
                               model=r.get('model'), status=(res or {}).get('status'))
                    # 命令、cwd、参数
                    cmds = []
                    if kind == 'run_command':
                        cmds = [(None, a.get('CommandLine') or '')]
                        rec.update(wait_ms=a.get('WaitMsBeforeAsync'), is_daemon=a.get('IsDaemon'),
                                   notify_timeout_s=a.get('NotificationTimeoutSeconds'), bypass_sandbox=a.get('BypassSandbox'))
                    elif kind == 'mcp':
                        server = str(a.get('ServerName', '')).strip('"'); tool = str(a.get('ToolName', '')).strip('"')
                        rec['tool'] = '%s.%s' % (server, tool)
                        try:
                            args = a.get('Arguments'); args = json.loads(args) if isinstance(args, str) else (args or {})
                        except Exception:
                            args = {}
                        if 'cmds' in args:
                            cmds = [(k, c) for k, c in enumerate(args['cmds'])]
                        elif 'cmd' in args:
                            cmds = [(None, args['cmd'])]
                        elif 'argv' in args:
                            cmds = [(None, json.dumps(args['argv'], ensure_ascii=False))]
                        elif 'code' in args:
                            cmds = [(None, args['code'])]
                        else:
                            cmds = [(None, json.dumps(args, ensure_ascii=False))]
                        rec['mcp_args'] = {k: v for k, v in args.items() if k not in ('cmds', 'cmd', 'code', 'argv')}
                        if 'cwd' in args:
                            rec['cwd_arg'] = args['cwd']
                    else:
                        cmds = [(None, a.get('code') or json.dumps(a, ensure_ascii=False))]
                    cwd = None; cwd_src = None
                    if d and d.get('cwd'):
                        cwd, cwd_src = d['cwd'], 'db'
                    elif rec.get('cwd_arg'):
                        cwd, cwd_src = rec['cwd_arg'], 'arg'
                    elif kind == 'run_command' and rows is not None and d is not None:
                        cwd, cwd_src = None, 'db_empty'
                    elif wsp:
                        cwd, cwd_src = wsp[0], 'workspace_guess'
                    m = LEAD_CD.match(cmds[0][1] or '') if cmds else None
                    rec['lead_cd'] = m.group(2).strip() if m else None
                    rec.update(cwd=cwd, cwd_source=cwd_src, workspaces=wsp)
                    # 时间
                    t0 = t1 = None
                    if d:
                        t0 = ts(d['start']) or ts(d['created']); t1 = ts(d['end'])
                    h0, h1 = hdr_times(content)
                    t0 = t0 or h0
                    if t1 is None:
                        t1 = h1
                    # 结果分类
                    rkind = 'other'
                    if re.match(r'Command exited with code', body):
                        rkind = 'exited'
                    elif 'Tool is running as a background task' in body:
                        rkind = 'background'
                    elif body.startswith("The tool's output was truncated"):
                        rkind = 'host_truncated'
                    elif 'tool call denied' in body:
                        rkind = 'denied'
                    elif body.startswith('Encountered error'):
                        rkind = 'error'
                    elif (res or {}).get('status') == 'CANCELED' or 'Step was canceled' in body:
                        rkind = 'canceled'
                    rec['result_kind'] = rkind
                    task = (d or {}).get('task')
                    if not task:
                        m = re.search(r'background task with task id: (\S+)', body)
                        task = m.group(1) if m else None
                    rec['background'] = bool(task)
                    if task:
                        rec['task_id'] = task; rec['polls'] = polls.get(task, 0); rec['still_running_notices'] = still.get(task, 0)
                        if task in fin:
                            rec['finished_at'] = fin[task][0]
                            if not (d and d.get('end') and d['end'][0]):
                                t1 = fin[task][0]
                    rec['t_start'] = t0; rec['t_end'] = t1
                    rec['duration_s'] = round(t1 - t0, 3) if (t0 and t1 and t1 >= t0) else None
                    # 输出与退出码
                    raw = None; out_src = None
                    p = os.path.join(gen, 'steps', str(rs), 'output.txt')
                    if kind == 'run_command' and os.path.exists(p):
                        t = open(p, 'rb').read()
                        mm = re.search(rb'Command output:\r?\n', t)
                        raw = t[mm.end():] if mm else t; out_src = 'steps_file'
                        if d and d.get('out') is not None and len(d['out']) > len(raw):
                            raw = d['out']; out_src = 'db'
                    elif d and d.get('out') is not None:
                        raw = d['out']; out_src = 'db'
                    else:
                        if os.path.exists(p):
                            t = open(p, 'rb').read()
                            mm = re.search(rb'Command output:\r?\n', t)
                            raw = t[mm.end():] if mm else t; out_src = 'steps_file'
                        else:
                            mm = re.search(r'Command output:\n', body)
                            txt = body[mm.end():] if mm else body
                            if task and task in fin:
                                fb = fin[task][1]; mm2 = re.search(r'Command output:\n', fb)
                                txt = fb[mm2.end():] if mm2 else fb
                            raw = txt.encode('utf-8'); out_src = 'transcript'
                    code = d.get('exit') if d else None
                    m = re.search(r'Command exited with code (-?\d+)', body if not (task and task in fin) else fin[task][1])
                    if code is None and m:
                        code = int(m.group(1))
                    elif code is None and kind == 'run_command' and rkind in ('exited',) and d is not None:
                        code = 0
                    if code is not None and code >= 1 << 31:
                        code -= 1 << 32 if code < 1 << 32 else 1 << 64
                    rec['exit_code'] = code
                    rec['output_source'] = out_src
                    # 拆分 run_batch 输出
                    parts = None
                    if len(cmds) > 1:
                        parts = re.split(r'\n?=== \[\d+\] .*? ===\n', raw.decode('utf-8', 'replace'))[1:]
                    for k, cmd in cmds:
                        rr = dict(rec)
                        rr['batch_index'] = k
                        o = raw if parts is None else (parts[k].encode('utf-8') if k < len(parts) else b'')
                        rr['output_bytes'] = len(o)
                        rr['output_lines'] = o.count(b'\n') + (1 if o and not o.endswith(b'\n') else 0)
                        rr['output_has_fffd'] = '\ufffd' in o.decode('utf-8', 'replace')
                        sec_cmd = bool(SECRET_CMD.search(cmd or ''))
                        sec_out = bool(SECRET_OUT.search(o.decode('utf-8', 'replace')))
                        rr['secret'] = 'cmd' if sec_cmd else ('output' if sec_out else None)
                        rr['cmd_hash'] = h(cmd or ''); rr['cmd_len'] = len(cmd or '')
                        if rr['secret']:
                            rr['command'] = None; rr['output_head'] = None
                            rr['lead_cd'] = None if sec_cmd else rr['lead_cd']
                            st['secret', rr['secret']] += 1
                        else:
                            rr['command'] = cmd; rr['output_head'] = cut(o)
                        out.write(json.dumps(rr, ensure_ascii=False) + '\n')
                        st[src, 'records'] += 1
    out.close()
    flat = {('|'.join(map(str, k)) if isinstance(k, tuple) else str(k)): v for k, v in st.items()}
    json.dump(flat, open(stats, 'w', encoding='utf-8'), ensure_ascii=False, indent=1, sort_keys=True)
    for k, v in sorted(flat.items()):
        print(k, v)


if __name__ == '__main__':
    main(sys.argv[1], sys.argv[2], sys.argv[3], (sys.argv[4] if len(sys.argv) > 4 else 'desktop,cli').split(','))
