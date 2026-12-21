# 按已知路径解析 protobuf：只有列在 MSG 里的路径当作子消息展开，其余长度字段一律当叶子字节。
MSG = {(5,), (5, 1), (5, 4), (5, 6), (5, 7), (5, 8), (140,), (140, 1), (140, 2), (140, 2, 3), (140, 2, 3, 10),
       (140, 2, 3, 10, 3), (140, 2, 6), (140, 2, 6, 2), (148,), (148, 8)}


def varint(b, i):
    r = 0; s = 0
    while True:
        x = b[i]; i += 1; r |= (x & 0x7f) << s; s += 7
        if x < 0x80:
            return r, i


def walk(b, path=(), out=None):
    if out is None:
        out = []
    i = 0; n = len(b)
    try:
        while i < n:
            k, i = varint(b, i); f = k >> 3; t = k & 7
            if t == 0:
                v, i = varint(b, i); out.append((path + (f,), v))
            elif t == 1:
                i += 8
            elif t == 5:
                i += 4
            elif t == 2:
                l, i = varint(b, i); sub = b[i:i + l]; i += l
                p = path + (f,)
                if p in MSG:
                    walk(sub, p, out)
                else:
                    out.append((p, sub))
            else:
                out.append((path + ('ERR',), None)); return out
    except IndexError:
        out.append((path + ('ERR',), None))
    return out
