import struct, sys, math
def tables(d):
    num = struct.unpack('>H', d[4:6])[0]
    t = {}
    for i in range(num):
        tag, cs, off, ln = struct.unpack('>4sIII', d[12+16*i:28+16*i])
        t[tag] = (off, ln)
    return t
p = sys.argv[1]
d = open(p,'rb').read(); t = tables(d)
upem = struct.unpack('>H', d[t[b'head'][0]+18:t[b'head'][0]+20])[0]
o = t[b'hhea'][0]
asc, desc, gap = struct.unpack('>hhh', d[o+4:o+10])
adv_max = struct.unpack('>H', d[o+10:o+12])[0]
os2 = t[b'OS/2'][0]
ta, td, tg = struct.unpack('>hhh', d[os2+68:os2+74])
wa, wd = struct.unpack('>HH', d[os2+74:os2+78])
print(f'upem={upem} hhea asc={asc} desc={desc} gap={gap} advMax={adv_max} typo asc={ta} desc={td} gap={tg} win asc={wa} desc={wd}')
for px in map(float, sys.argv[2:]):
    a = asc*px/upem; de = -desc*px/upem; g = gap*px/upem
    cw = round(0.6*px)  # JetBrains Mono advance 600/1000
    ch = math.ceil(a)+math.ceil(de)+max(round(g),0)
    print(f'px={px:5.2f} ascent={a:6.3f} descent={de:6.3f} -> cell {cw}x{ch} baseline {math.ceil(a)}')
