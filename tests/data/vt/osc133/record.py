# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# Records a shell session through ned's integration in an 80x24 PTY (tests/data/vt/osc133/README.md).
#
# python3 -I record.py SHELL SCRIPTS_DIR HOME WORK OUT: SHELL is bash or zsh, SCRIPTS_DIR
# crates/ned-term/src/shell_integration, HOME an empty directory (with the .bashrc and zdot/ of README.md),
# WORK the directory the shell starts in (its path is written as /work/demo), OUT the .raw file.
import fcntl, os, pty, select, struct, sys, termios, time
shell, script_dir, home, work, out = sys.argv[1:6]
keys = [b'echo hi\r', b'false\r', b'\r', b'cd /tmp\r', b'exit\r']
pid, fd = pty.fork()
if pid == 0:
    os.chdir(work)
    env = {'HOME': home, 'TERM': 'xterm-256color', 'PATH': '/usr/bin:/bin'}
    if shell == 'bash':
        env.update(HOSTNAME='host', PS1='$ ')
        os.execve('/usr/bin/bash', ['bash', '--rcfile', os.path.join(script_dir, 'ned.bash')], env)
    env.update(HOST='host', ZDOTDIR=os.path.join(home, 'zdot'))
    os.execve('/usr/bin/zsh', ['zsh', '-i'], env)
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', 24, 80, 0, 0))
data = b''
def drain(t):
    global data
    end = time.time() + t
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.05)
        if r:
            try:
                data += os.read(fd, 65536)
            except OSError:
                return
drain(1.0)
for k in keys:
    os.write(fd, k)
    drain(0.4)
drain(0.5)
data = data.replace(work.encode(), b'/work/demo')
open(out, 'wb').write(data)
