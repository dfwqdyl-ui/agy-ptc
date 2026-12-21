# 解码会话数据库 steps 表里的 protobuf 负载。只用于暂存副本。
import os
import sqlite3
from pb import walk


def first(fs, path):
    for p, v in fs:
        if p == path:
            return v


def s(v):
    return v.decode('utf-8', 'replace') if isinstance(v, bytes) else v


def decode_step(payload):
    fs = walk(payload) or []
    g = lambda *p: first(fs, p)
    return dict(tool=s(g(5, 4, 2)), args=s(g(5, 4, 3)),
                created=(g(5, 1, 1), g(5, 1, 2)), start=(g(5, 6, 1), g(5, 6, 2)), end=(g(5, 8, 1), g(5, 8, 2)),
                cmd=s(g(140, 2, 6, 2, 6) or g(140, 2, 3, 10, 3, 1)), cwd=s(g(140, 2, 6, 2, 7) or g(140, 2, 3, 10, 3, 2)), shell=s(g(140, 2, 6, 2, 5)),
                exit=g(140, 2, 3, 10, 3, 3), out=g(140, 2, 3, 10, 3, 4), result=s(g(140, 2, 1)), task=s(g(148, 1)),
                paths=sorted(set(p for p, _ in fs)))


def load(dbpath):
    if not os.path.isfile(dbpath):
        raise FileNotFoundError(dbpath)
    c = sqlite3.connect(dbpath)  # 只打开暂存副本；WAL 副本需要可写打开才能回放日志
    rows = {idx: (st, p) for idx, st, p in c.execute('select idx,step_type,step_payload from steps')}
    c.close()
    return rows
