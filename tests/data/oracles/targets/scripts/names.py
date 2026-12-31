import struct, sys
def names(path, want=(0,1,2,4,5,6,13,14,16,17,21,22)):
    d = open(path,'rb').read()
    num = struct.unpack('>H', d[4:6])[0]
    tables = {}
    for i in range(num):
        tag, cs, off, ln = struct.unpack('>4sIII', d[12+16*i:28+16*i])
        tables[tag] = (off, ln)
    off, ln = tables[b'name']
    fmt, count, stroff = struct.unpack('>HHH', d[off:off+6])
    out = {}
    for i in range(count):
        pid, eid, lid, nid, l, o = struct.unpack('>HHHHHH', d[off+6+12*i: off+18+12*i])
        if nid not in want: continue
        raw = d[off+stroff+o: off+stroff+o+l]
        if pid == 3 and lid == 0x409:
            out[nid] = raw.decode('utf-16-be')
        elif pid == 1 and nid not in out:
            out.setdefault(nid, raw.decode('latin-1'))
    os2 = tables.get(b'OS/2')
    w = struct.unpack('>H', d[os2[0]+4:os2[0]+6])[0] if os2 else None
    return out, w, sorted(t.decode() for t in tables)
for p in sys.argv[1:]:
    n, w, t = names(p)
    print('==', p.split('/')[-1], 'usWeightClass=', w)
    for k in sorted(n):
        v = n[k]
        print(f'  {k:2}: {v[:160]!r}')
    print('  tables:', ' '.join(t))
