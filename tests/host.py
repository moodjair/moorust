#!/usr/bin/env python3
"""Run the built shell, nano, mc and top on the build host. Needs build/rootfs."""
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

from common import *

WORK = tempfile.mkdtemp(prefix='moorust-host-')
BIN = WORK + '/bin'


def setup():
    source = ROOT + '/build/rootfs/bin'
    os.makedirs(BIN)
    shutil.copy(source + '/sh', BIN + '/sh')
    for name in os.listdir(source):
        # Never offer the power commands on the build host.
        if name not in ('reboot', 'poweroff', 'halt') and os.path.islink(source + '/' + name) \
                and os.readlink(source + '/' + name) == 'sh':
            os.symlink('sh', BIN + '/' + name)


def start(argv, cwd, cols=90, rows=24):
    env = {'PATH': BIN, 'TERM': 'xterm', 'HOME': cwd}
    app = Terminal([BIN + '/' + argv[0]] + argv[1:], cwd=cwd, env=env, cols=cols, rows=rows)
    app.read(0.8)
    return app


def folder(*parts):
    path = os.path.join(WORK, *parts)
    os.makedirs(path, exist_ok=True)
    return path


def write(path, text):
    with open(path, 'w') as f:
        f.write(text)


def read(path):
    with open(path) as f:
        return f.read()


def shell():
    print('shell')
    r = subprocess.run([BIN + '/sh', ROOT + '/tests/shell.sh'], cwd=folder('shell', 'work'),
                       env={'PATH': BIN, 'HOME': WORK}, capture_output=True, text=True, timeout=60)
    check('shell behaviour (%s)' % r.stdout.strip().split('\n')[-1], r.returncode == 0, r.stdout + r.stderr)


def nano():
    print('nano')
    d = folder('nano')
    long = 'START ' + 'abcdefghij' * 12 + ' FINISH'
    write(d + '/p.rs', 'fn main() {\n}\n' + long + '\nlast\n')
    a = start(['nano', '-l', 'p.rs'], d, 60, 16)
    check('long line is cut without wrapping', 'FINISH' not in a.screen())
    a.key('\x1bs')
    check('soft wrap shows the whole line', 'FINISH' in a.screen(), a.screen())
    a.key(DOWN, DOWN, DOWN, DOWN, 'Z', '\x0f', '\r', '\x18')
    check('quits after saving', a.exited())
    lines = read(d + '/p.rs').split('\n')
    check('Down moves by screen row when wrapped', lines[2] != long and lines[3] == 'last', str(lines))
    a.kill()
    with open(d + '/b.bin', 'wb') as f:
        f.write(b'\0\1\2')
    r = subprocess.run([BIN + '/nano', 'b.bin'], cwd=d, capture_output=True, timeout=10,
                       stdin=subprocess.DEVNULL)
    with open(d + '/b.bin', 'rb') as f:
        check('binary file is refused and untouched', r.returncode != 0 and f.read() == b'\0\1\2')


def vi():
    print('vi')
    d = folder('vi')
    a = start(['vi', 'new.conf'], d, 60, 16)
    check('vi opens a new file', '"new.conf" [New]' in a.screen(), a.screen())
    a.key('i', 'server = 1', wait=0.2)
    check('insert mode is shown', '-- INSERT --' in a.screen(), a.screen())
    # Esc and the next key in one write (a fast typist over SSH) must still work.
    a.key('\x1bo', 'timeout = 30\x1b', ':wq\r')
    check('vi writes with :wq and exits', a.exited(), a.screen())
    check('the file has the typed text', read(d + '/new.conf') == 'server = 1\ntimeout = 30\n',
          repr(read(d + '/new.conf')))
    a.kill()

    write(d + '/old.conf', 'a=1\nb=2\nc=3')
    os.chmod(d + '/old.conf', 0o640)
    a = start(['vi', 'old.conf'], d, 60, 16)
    check('noeol files are flagged', '[noeol]' in a.screen(), a.screen())
    a.key('dd', ':q\r')
    check('vi refuses to quit with changes', 'E37: No write since last change' in a.screen()
          and not a.exited(1), a.screen())
    a.key('u', ':%s/=/: /g\r', '/c\r', 'x', ':w\r')
    check('vi substitutes, searches and saves',
          read(d + '/old.conf') == 'a: 1\nb: 2\n: 3', repr(read(d + '/old.conf')))
    check('permissions are kept', os.stat(d + '/old.conf').st_mode & 0o777 == 0o640)
    a.key(':q\r')
    check('vi quits after saving', a.exited(), a.screen())
    a.kill()


def mc():
    print('mc')
    d = folder('mc')
    folder('mc', 'L', 'sub')
    folder('mc', 'R')
    folder('mc', 'keep')
    write(d + '/L/a.txt', 'AAA\n')
    write(d + '/L/b.txt', 'BBB\n')
    write(d + '/L/sub/c', 'C\n')
    write(d + '/R/b.txt', 'OLD\n')
    write(d + '/keep/k', 'K')
    os.symlink(d + '/keep', d + '/L/sub/link')
    a = start(['mc', 'L', 'R'], d)
    a.key('*', F5, '\r', 'n')
    check('copy tagged files, keep the existing one on No',
          os.path.exists(d + '/R/sub/c') and read(d + '/R/b.txt') == 'OLD\n', a.screen())
    a.key(HOME, DOWN, F5, '\x15', 'sub/inner\r')
    check('refuses to copy a directory into itself', 'into itself' in a.screen(), a.screen())
    a.key('\r', F8, '\r')
    check('delete defaults to No', os.path.isdir(d + '/L/sub'))
    a.key(F7, 'newdir\r')
    check('F7 creates a directory', os.path.isdir(d + '/L/newdir'), a.screen())
    a.key('echo hi > made.txt', '\r', '\r', wait=0.8)
    check('command line runs in the panel directory', os.path.exists(d + '/L/made.txt'))
    a.key(HOME, DOWN, DOWN, F8, 'y', 'y')
    check('recursive delete', not os.path.exists(d + '/L/sub'), a.screen())
    check('delete does not follow symlinks', os.path.exists(d + '/keep/k'))
    a.key(HOME, DOWN, DOWN, F3)
    check('viewer shows the file', 'AAA' in a.screen(), a.screen())
    a.key('q', F6, '\r')
    check('move asks before overwriting', 'already exists' in a.screen(), a.screen())
    a.key('y')
    check('F6 moves to the other panel',
          os.path.exists(d + '/R/a.txt') and not os.path.exists(d + '/L/a.txt'), a.screen())
    with open(d + '/L/z.bin', 'wb') as f:
        f.write(b'AB\0\1needle' + bytes(600))
    a.key('\x12', HOME, '\x1b[F', F3)
    check('binary file opens as hex', '00000000  41 42 00 01' in a.screen(), a.screen())
    a.key(F4, F7, 'needle\r')
    check('viewer search', 'found "needle"' in a.screen(), a.screen())
    a.key('q', F9, RIGHT)
    check('pull-down menu', 'Rename/Move' in a.screen(), a.screen())
    a.key(UP, '\r')
    check('Quit from the menu', a.exited())
    a.kill()


def top():
    print('top')
    r = subprocess.run([BIN + '/top', '-b', '-n', '1'], capture_output=True, text=True, timeout=30)
    check('batch mode', r.returncode == 0 and 'load average' in r.stdout, r.stdout + r.stderr)
    marker = '7%03d.%d' % (os.getpid() % 1000, os.getpid())
    victims = [subprocess.Popen(['sleep', marker]) for _ in range(2)]
    a = start(['top'], folder('top'), 110, 30)
    try:
        a.read(1.8)
        a.key('\\', 'sleep ' + marker, '\r', ' ', ' ', 'k')
        listed = {int(m) for m in re.findall(r'^ *(\d+) +\S+ +-?\d+ +-?\d+ ', a.screen(), re.M)}
        # Only send the signal if the screen holds exactly our own processes.
        safe = listed == {v.pid for v in victims} and 'Send to 2 tagged processes' in a.screen()
        if check('filter and tag select exactly the two test processes', safe, a.screen()):
            a.key('\r')
            time.sleep(0.5)
            check('signal reaches every tagged process', [v.poll() for v in victims] == [-15, -15])
        else:
            a.key('\x1b')
        a.key(F2)
        check('setup line', 'Setup:' in a.screen(), a.screen())
        a.key('\x1b', wait=0.8)
        a.key('q')
        check('q quits', a.exited())
    finally:
        a.kill()
        for v in victims:
            v.kill()


def nano_view():
    print('nano view mode')
    d = folder('nanoview')
    write(d + '/t.conf', '[main]\nkey = value\n')
    a = start(['nano', '-v', 't.conf'], d)
    check('shows the file and its mode', 'key = value' in a.screen() and 'View' in a.screen(), a.screen())
    a.key('x', '\x0b', '\r', 'Z')
    check('typing does not change anything', 'Read-only' in a.screen() and 'Modified' not in a.screen(), a.screen())
    a.key('G')
    check('movement keys work', 'key = value' in a.screen())
    a.key('q')
    check('q quits without asking', a.exited())
    check('the file is untouched', read(d + '/t.conf') == '[main]\nkey = value\n')
    a.kill()


def subshell():
    print('mc shell')
    d = folder('subshell')
    folder('subshell', 'L', 'sub')
    folder('subshell', 'R')
    a = start(['mc', 'L', 'R'], d)
    # Ctrl+O shows a real shell, in the directory of the panel.
    a.key('\x0f', wait=1.5)
    a.key('X=kept; pwd > where.txt; cd sub\r', wait=1.0)
    check('Ctrl+O gives a shell in the panel directory', read(d + '/L/where.txt').strip() == d + '/L')
    a.key('\x0f', wait=1.0)
    check('back in mc, in the directory the shell moved to', 'L/sub' in a.screen(), a.screen())
    # mc goes up a directory; the same shell comes back there, with its variables.
    a.key('cd ..\r', wait=0.8)
    a.key('\x0f', wait=1.0)
    a.key('echo $X > x.txt; pwd > here.txt\r', wait=1.0)
    check('the shell keeps running between visits', os.path.exists(d + '/L/x.txt') and read(d + '/L/x.txt').strip() == 'kept')
    check('and follows the panel directory', os.path.exists(d + '/L/here.txt') and read(d + '/L/here.txt').strip() == d + '/L')
    a.key('\x0f', wait=0.5)
    a.kill()


if __name__ == '__main__':
    try:
        setup()
        shell()
        nano()
        nano_view()
        vi()
        mc()
        subshell()
        top()
    finally:
        shutil.rmtree(WORK, ignore_errors=True)
    finish()
