"""Spawn argv in a PTY (cols x rows), answer the basic terminal queries the way
libghostty does, record everything the child writes for SECONDS, optionally send
keystrokes (written raw) at given times. Prints a repr of the captured output
and a decoded summary of the control sequences seen.
usage: python3 -I ptycap.py SECONDS COLS ROWS [--send T:HEXBYTES]... -- argv...
"""
import os, pty, sys, time, select, re, signal, json

def main():
    secs = float(sys.argv[1]); cols = int(sys.argv[2]); rows = int(sys.argv[3])
    i = 4; sends = []
    while sys.argv[i] != '--':
        if sys.argv[i] == '--send':
            t, hx = sys.argv[i+1].split(':', 1); sends.append((float(t), bytes.fromhex(hx))); i += 2
        else:
            raise SystemExit('bad arg ' + sys.argv[i])
    argv = sys.argv[i+1:]
    pid, fd = pty.fork()
    if pid == 0:
        import fcntl, termios, struct
        os.execvpe(argv[0], argv, os.environ)
    import fcntl, termios, struct
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, cols*8, rows*20))
    os.kill(pid, signal.SIGWINCH)
    out = bytearray(); start = time.time(); replies = []; kitty = [0]
    sends.sort()
    while time.time() - start < secs:
        now = time.time() - start
        while sends and sends[0][0] <= now:
            os.write(fd, sends.pop(0)[1])
        r, _, _ = select.select([fd], [], [], 0.02)
        if fd in r:
            try:
                b = os.read(fd, 65536)
            except OSError:
                break
            if not b: break
            out += b
            s = bytes(b)
            # answer queries in request order, like libghostty 1.3.2 would
            pats = [(rb'\x1b\[0?c', b'\x1b[?62;22c', 'DA1'), (rb'\x1b\[>0?c', b'\x1b[>1;0;0c', 'DA2'),
                    (rb'\x1b\[\?u', b'\x1b[?%du' % kitty[0], 'kitty?u'), (rb'\x1b\[6n', b'\x1b[1;1R', 'CPR'),
                    (rb'\x1b\[>0?q', os.environ.get('PTYCAP_XTVERSION', 'libghostty').encode().join([b'\x1bP>|', b'\x1b\\']), 'XTVERSION'),
                    (rb'\x1b\]11;\?', b'\x1b]11;rgb:1818/1818/1818\x1b\\', 'OSC11'),
                    (rb'\x1b\]10;\?', b'\x1b]10;rgb:c8c8/c8c8/d5d5\x1b\\', 'OSC10'),
                    (rb'\x1b\[\?996n', b'\x1b[?997;1n', '996')]
            for m in re.finditer(rb'\x1b\[([=>]?)(\d*)u', s):
                if m.group(1) in (b'=', b'>'):
                    kitty[0] = int(m.group(2) or b'0')
                elif m.group(1) == b'' and m.group(2) == b'':
                    pass
            hits = []
            if os.environ.get('PTYCAP_NO_XTVERSION'): pats = [p for p in pats if p[2] != 'XTVERSION']
            for rx, rep, name in pats:
                for m in re.finditer(rx, s):
                    hits.append((m.start(), rep, name))
            for _, rep, name in sorted(hits):
                if name == 'kitty?u':
                    rep = b'\x1b[?%du' % kitty[0]
                os.write(fd, rep); replies.append(name)
    try:
        os.kill(pid, signal.SIGHUP); time.sleep(0.2); os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    try: os.waitpid(pid, 0)
    except ChildProcessError: pass
    data = bytes(out)
    seqs = re.findall(rb'\x1b\[[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1bP[^\x1b]*\x1b\\|\x1b[=>78]', data)
    from collections import Counter
    c = Counter(s for s in seqs)
    print('bytes', len(data), 'replies', replies)
    for k, v in sorted(c.items(), key=lambda kv: -kv[1])[:120]:
        print(v, repr(k.decode('latin1'))[:160])
    if os.environ.get('PTYCAP_RAW'):
        open(os.environ['PTYCAP_RAW'], 'wb').write(data)

main()
