"""Shared helpers for the host terminal tests and the QEMU tests (stdlib only)."""
import fcntl
import os
import pty
import re
import select
import signal
import struct
import termios
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ANSI = re.compile(r'\x1b\[[0-9;?]*[A-Za-z]')
failures = []


def check(name, ok, detail=''):
    print(('  ok    ' if ok else '  FAIL  ') + name, flush=True)
    if not ok:
        failures.append(name)
        if detail:
            print(detail[-1500:], flush=True)
    return ok


def finish():
    print('%d failure(s)' % len(failures))
    raise SystemExit(1 if failures else 0)


class Terminal:
    """A program on a pseudo terminal with a very small screen emulator."""

    def __init__(self, argv, cwd=None, env=None, cols=90, rows=24):
        self.cols, self.rows = cols, rows
        self.screen_rows = [[' '] * cols for _ in range(rows)]
        self.y = self.x = 0
        self.pending = ''
        self.status = None
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            if cwd:
                os.chdir(cwd)
            os.execvpe(argv[0], argv, env or os.environ)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))

    def read(self, seconds=0.35, until=None, idle=0.4):
        """Collect output for `seconds`, or until `until` matches and output pauses."""
        text, end, last = '', time.time() + seconds, time.time()
        while time.time() < end:
            if select.select([self.fd], [], [], 0.05)[0]:
                try:
                    data = os.read(self.fd, 65536)
                except OSError:
                    break
                if not data:
                    break
                chunk = data.decode('utf-8', 'replace')
                text += chunk
                self._feed(chunk)
                last = time.time()
            elif until and time.time() - last > idle and re.search(until, ANSI.sub('', text)):
                break
        return text

    def _feed(self, data):
        data, self.pending, i = self.pending + data, '', 0
        while i < len(data):
            c = data[i]
            if c == '\x1b':
                m = re.match(r'\x1b\[([0-9;?]*)([A-Za-z])', data[i:])
                if not m:
                    if len(data) - i < 12:
                        self.pending = data[i:]
                        return
                    i += 1
                    continue
                args, kind = m.groups()
                if kind == 'H':
                    p = (args or '1;1').split(';')
                    self.y = int(p[0] or 1) - 1
                    self.x = int(p[1]) - 1 if len(p) > 1 else 0
                elif kind == 'J' and args in ('2', ''):
                    self.screen_rows = [[' '] * self.cols for _ in range(self.rows)]
                elif kind == 'K' and self.y < self.rows:
                    start = 0 if args == '2' else self.x
                    self.screen_rows[self.y][start:] = [' '] * (self.cols - start)
                i += m.end()
                continue
            if c == '\r':
                self.x = 0
            elif c == '\n':
                self.y += 1
                if self.y >= self.rows:
                    self.screen_rows.pop(0)
                    self.screen_rows.append([' '] * self.cols)
                    self.y = self.rows - 1
            elif c >= ' ':
                if self.x < self.cols and self.y < self.rows:
                    self.screen_rows[self.y][self.x] = c
                self.x += 1
            i += 1

    def key(self, *keys, wait=0.35):
        out = ''
        for k in keys:
            os.write(self.fd, k.encode())
            out += self.read(wait)
        return out

    def screen(self):
        return '\n'.join(''.join(r).rstrip() for r in self.screen_rows)

    def exited(self, seconds=5):
        end = time.time() + seconds
        while self.status is None and time.time() < end:
            self.read(0.1)
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.status = status
        return self.status is not None

    def kill(self):
        if self.status is None:
            try:
                os.kill(self.pid, signal.SIGKILL)
                os.waitpid(self.pid, 0)
            except OSError:
                pass


UP, DOWN, RIGHT, HOME = '\x1b[A', '\x1b[B', '\x1b[C', '\x1b[H'
F2, F3, F4 = '\x1bOQ', '\x1bOR', '\x1bOS'
F5, F6, F7, F8, F9, F10 = '\x1b[15~', '\x1b[17~', '\x1b[18~', '\x1b[19~', '\x1b[20~', '\x1b[21~'


def iso_path(flavor):
    """build/moorust-cli-VERSION[-vm].iso, named after the VERSION file."""
    with open(ROOT + '/VERSION') as f:
        version = f.read().strip()
    return '%s/build/moorust-cli-%s%s.iso' % (ROOT, version, '' if flavor == 'lts' else '-vm')
