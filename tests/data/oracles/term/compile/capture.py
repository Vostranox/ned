"""Run a command three ways and report what a compile buffer would receive.
usage: capture.py CWD -- argv..."""
import os, pty, sys, time, subprocess, select, re, json
cwd = sys.argv[1]; argv = sys.argv[3:]
def stats(name, chunks, t0):
    data = b''.join(c for _, c in chunks)
    first = chunks[0][0] - t0 if chunks else None
    text = data.decode('utf8', 'replace')
    esc = len(re.findall(r'\x1b\[[0-9;?]*[A-Za-z]', text))
    cr = text.count('\r') - text.count('\r\n')
    lines = [l for l in re.sub(r'\x1b\[[0-9;?]*[A-Za-z]', '', text).replace('\r\n', '\n').split('\n') if l.strip()]
    print(json.dumps({'mode': name, 'bytes': len(data), 'chunks': len(chunks), 'first_byte_ms': None if first is None else round(first*1000), 'csi_seqs': esc, 'bare_CR': cr, 'first_lines': lines[:6]}))
def run_pipes(env):
    t0 = time.time(); chunks = []
    p = subprocess.Popen(argv, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, env=env)
    fd = p.stdout.fileno()
    while True:
        b = os.read(fd, 65536)
        if not b: break
        chunks.append((time.time(), b))
    p.wait(); return chunks, t0
def run_pty(env, cols=100, rows=30):
    import fcntl, termios, struct
    t0 = time.time(); chunks = []
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(cwd); os.execvpe(argv[0], argv, env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))
    while True:
        try: b = os.read(fd, 65536)
        except OSError: break
        if not b: break
        chunks.append((time.time(), b))
    os.waitpid(pid, 0); return chunks, t0
base = {k: v for k, v in os.environ.items() if not k.startswith('CLAUDE') and k not in ('NO_COLOR',)}
base['PAGER'] = ''
c, t = run_pipes(dict(base, TERM='dumb')); stats('pipes (stdout+stderr merged)', c, t)
c, t = run_pty(dict(base, TERM='dumb')); stats('pty TERM=dumb', c, t)
c, t = run_pty(dict(base, TERM='xterm-256color')); stats('pty TERM=xterm-256color', c, t)
c, t = run_pty(dict(base, TERM='xterm-256color', NO_COLOR='1')); stats('pty xterm-256color NO_COLOR=1 (user today)', c, t)
