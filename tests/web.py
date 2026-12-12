#!/usr/bin/env python3
"""MooRust Web in QEMU: switch it on, log in through an SSH tunnel, visit every page.

Needs a built image (build/bzImage and build/initramfs.cpio.gz, or KERNEL and INITRD) and
the release binaries of `moorust-web` and `sshd` (cargo build --release); they are added to
a copy of the image, so an older image works too. Usage: python3 tests/web.py
"""
import atexit
import http.client
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.parse

from common import ANSI, ROOT, check, finish
from vm import VM, free_port, initrd_with, user_nic

os.makedirs(ROOT + '/build', exist_ok=True)
WORK = tempfile.mkdtemp(prefix='web-test-', dir=ROOT + '/build')
atexit.register(shutil.rmtree, WORK, ignore_errors=True)
signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))

BIN = ROOT + '/target/x86_64-unknown-linux-musl/release/'
PASSWORD = 'uji-sandi-123'
tunnels = []


def ssh_args(port):
    return ['ssh', '-p', str(port), '-o', 'StrictHostKeyChecking=no', '-o', 'UserKnownHostsFile=/dev/null',
            '-o', 'LogLevel=ERROR', '-o', 'ConnectTimeout=20', '-F', '/dev/null', '-o', 'IdentityAgent=none',
            '-i', WORK + '/id', '-o', 'IdentitiesOnly=yes', '-o', 'PasswordAuthentication=no']


def open_tunnel(ssh_port, web_port=8080):
    """ssh -L, as the owner will do it. Returns the local port."""
    local = free_port()
    p = subprocess.Popen(ssh_args(ssh_port) + ['-N', '-o', 'ExitOnForwardFailure=yes',
                                               '-L', '%d:127.0.0.1:%d' % (local, web_port), 'root@127.0.0.1'],
                         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    tunnels.append(p)
    end = time.time() + 30
    while time.time() < end:
        if p.poll() is not None:
            return None, p.stderr.read().decode()
        with socket.socket() as s:
            s.settimeout(1)
            if s.connect_ex(('127.0.0.1', local)) == 0:
                return local, ''
        time.sleep(0.3)
    return None, 'timeout'


class Browser:
    """A very small browser: cookies, forms, no redirects followed."""

    def __init__(self, port):
        self.port = port
        self.cookie = None

    def request(self, method, path, body=None, headers=None):
        h = dict(headers or {})
        if self.cookie:
            h['Cookie'] = 'mw_sid=' + self.cookie
        if body is not None and not isinstance(body, bytes):
            body = urllib.parse.urlencode(body).encode()
            h.setdefault('Content-Type', 'application/x-www-form-urlencoded')
        c = http.client.HTTPConnection('127.0.0.1', self.port, timeout=60)
        c.request(method, path, body=body, headers=h)
        r = c.getresponse()
        data = r.read()
        for k, v in r.getheaders():
            if k.lower() == 'set-cookie':
                value = v.split(';')[0].split('=', 1)[1]
                self.cookie = value or None
        c.close()
        return r.status, dict((k.lower(), v) for k, v in r.getheaders()), data.decode('utf-8', 'replace')

    def get(self, path, **kw):
        return self.request('GET', path, **kw)

    def post(self, path, fields, token=None, **kw):
        fields = dict(fields)
        if token is not None:
            fields['csrf'] = token
        return self.request('POST', path, body=fields, **kw)

    def login(self, user, password):
        status, _, html = self.get('/login')
        token = re.search(r'name="csrf" value="([0-9a-f]{64})"', html).group(1)
        return self.post('/login', {'user': user, 'password': password}, token)

    def token(self):
        return re.search(r'name="csrf" value="([0-9a-f]{64})"', self.get('/power')[2]).group(1)


def raw(port, data, wait=2.0):
    """Bytes in, whatever comes back out."""
    s = socket.create_connection(('127.0.0.1', port), timeout=10)
    s.sendall(data)
    s.settimeout(wait)
    out = b''
    try:
        while True:
            chunk = s.recv(65536)
            if not chunk:
                break
            out += chunk
    except socket.timeout:
        pass
    s.close()
    return out.decode('latin-1')


def status_line(text):
    return text.split('\r\n', 1)[0]


def wait_for(vm, command, pattern, tries=30, pause=1.0):
    out = ''
    for _ in range(tries):
        out = vm.run(command)
        if re.search(pattern, out):
            return out
        time.sleep(pause)
    return out


def web():
    key = WORK + '/id'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', key], check=True)
    with open(key + '.pub', 'rb') as f:
        pub = f.read()
    files = {'etc/ssh/authorized_keys': pub}
    executable = []
    for name in ('moorust-web', 'sshd'):
        with open(BIN + name, 'rb') as f:
            files['bin/' + name] = f.read()
        executable.append('bin/' + name)
    initrd = initrd_with(WORK, files, executable=executable)
    disk = WORK + '/persist.img'
    subprocess.run([ROOT + '/scripts/make-disk.sh', disk, '128M'], check=True, capture_output=True)
    drive = ['-drive', 'file=%s,format=raw,if=virtio' % disk]
    ssh_port = free_port()

    vm = VM(nics=user_nic(ssh_port=ssh_port), initrd=initrd, extra=drive)
    try:
        if not check('boots to a shell', vm.wait_boot(), vm.log):
            return
        vm.send('passwd\r', 10, r'password for root: ')
        vm.send(PASSWORD + '\r', 10, r'Retype new password: ')
        out = vm.send(PASSWORD + '\r', 60)
        check('an administrator password is set', 'password updated' in out, out)

        # Off by default; nothing listens.
        out = vm.run('moorust-web status')
        check('off by default', 'MooRust Web: off' in out, out)
        out = vm.run('ss -ltn')
        check('nothing listens on 8080 at first', ':8080' not in out, out)
        out = vm.run('moorust-web on')
        check('moorust-web on', 'MooRust Web: on' in out and 'ssh -L 8080:127.0.0.1:8080' in out, out)
        out = wait_for(vm, 'ss -ltn', r'127\.0\.0\.1:8080')
        lines = [l for l in out.split('\n') if ':8080' in l]
        check('it listens on 127.0.0.1 and nowhere else',
              len(lines) == 1 and '127.0.0.1:8080' in lines[0] and '0.0.0.0:8080' not in out and '[::]' not in ' '.join(lines), out)
        out = vm.run('for p in $(pgrep moorust-web); do grep -E "^Uid" /proc/$p/status; done')
        uids = [l.split()[1] for l in out.split('\n') if l.startswith('Uid')]
        check('the front runs without rights, the helper as root', sorted(uids) == ['0', '65100'], out)
        out = vm.run('moorust-web status')
        check('status says it is running', 'MooRust Web: on (running)' in out, out)
        vm.run('service add probe -- sleep 3000')

        port, why = open_tunnel(ssh_port)
        if not check('the ssh -L tunnel opens', port is not None, why):
            return

        # Nothing without a login.
        b = Browser(port)
        s, h, body = b.get('/status')
        check('a page without a session goes to the login', s == 303 and h.get('location') == '/login', body)
        s, h, body = b.get('/api/v1/status')
        check('the API without a session is refused', s == 401, body)
        for path in ('/power/reboot', '/power/shutdown', '/network/forget', '/services/ctl', '/software/remove', '/logout'):
            s, h, body = Browser(port).post(path, {'confirm': PASSWORD, 'name': 'probe', 'verb': 'stop', 'id': 'vlc', 'ssid': 'x'})
            check('POST %s without a session is refused' % path, s == 403, body)
        out = vm.run('service list')
        check('the probe service is untouched', 'probe' in out and 'running' in out, out)

        s, h, body = b.get('/login')
        check('the login page has the security headers', s == 200
              and "default-src 'self'" in h.get('content-security-policy', '')
              and h.get('x-frame-options') == 'DENY' and h.get('referrer-policy') == 'no-referrer'
              and h.get('x-content-type-options') == 'nosniff', str(h))
        cookie = h.get('set-cookie', '')
        check('the cookie is HttpOnly and SameSite=Strict', 'HttpOnly' in cookie and 'SameSite=Strict' in cookie, cookie)
        check('no script or style from outside', 'http://' not in body and 'https://' not in body, body)

        # A host that is not ours (DNS rebinding) and hostile requests.
        s, _, _ = b.get('/login', headers={'Host': 'evil.example'})
        check('another Host name is refused', s == 400)
        base = b'Host: 127.0.0.1\r\n'
        cases = [
            ('chunked body', b'POST /login HTTP/1.1\r\n' + base + b'Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n', b'501'),
            ('two Content-Length', b'POST /login HTTP/1.1\r\n' + base + b'Content-Length: 1\r\nContent-Length: 1\r\n\r\na', b'400'),
            ('Content-Length with Transfer-Encoding', b'POST /login HTTP/1.1\r\n' + base + b'Content-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n', b'501'),
            ('a line of 20 KB', b'GET /' + b'a' * 20000 + b' HTTP/1.1\r\n' + base + b'\r\n', b'431'),
            ('bare line feeds', b'GET / HTTP/1.1\nHost: x\n\n', None),
            ('a huge body claim', b'POST /login HTTP/1.1\r\n' + base + b'Content-Length: 99999999\r\n\r\n', b'413'),
        ]
        for name, data, code in cases:
            out = raw(port, data, 3)
            if code:
                check('hostile request refused: ' + name, status_line(out).split(' ')[1:2] == [code.decode()], out[:200])
            else:
                check('hostile request not served: ' + name, not out.startswith('HTTP/1.1 200'), out[:200])
        # A client that sends the head one byte at a time is cut off.
        started = time.time()
        s2 = socket.create_connection(('127.0.0.1', port), timeout=40)
        try:
            for ch in b'GET /login HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Slow: ':
                s2.sendall(bytes([ch]))
                time.sleep(0.9)
                if time.time() - started > 25:
                    break
            s2.settimeout(10)
            gone = s2.recv(100) == b''
        except (socket.timeout, OSError):
            gone = True
        s2.close()
        check('a slow client is dropped', gone and time.time() - started < 40)

        # Logging in: wrong password first.
        s, h, body = b.login('root', 'salah-sandi')
        check('a wrong password is refused', s == 401 and 'Wrong name or password' in body, body[:200])
        s, h, body = Browser(port).post('/login', {'user': 'root', 'password': PASSWORD}, '0' * 64)
        check('a login without its own token is refused', s == 403, body[:200])
        time.sleep(1)
        s, h, body = b.login('root', PASSWORD)
        check('the administrator logs in', s == 303 and h.get('location') == '/status', body[:200])

        # Every page.
        pages = {'/status': ['Computer', 'Memory', 'Uptime'], '/network': ['Saved networks', 'Add a network'],
                 '/services': ['probe', 'moorust-web'], '/software': ['Software'], '/update': ['Update'],
                 '/backup': ['Backup'], '/logs': ['sshd.log', 'web.log'], '/power': ['Restart', 'Shut down'],
                 '/logs/view?name=web.log': ['auth ok'], '/services/logs?name=probe': ['probe'],
                 '/fragment/status': ['Memory'], '/api/v1/status': ['"hostname"']}
        for path, words in pages.items():
            s, h, body = b.get(path)
            check('page %s' % path, s == 200 and all(w in body for w in words), '%d %s' % (s, body[:300]))
        s, h, body = b.get('/software')
        check('Software says what it needs here', 'desktop edition' in body or 'Install' in body, body[:300])
        s, h, body = b.get('/logs/download?name=web.log')
        check('a log downloads as a file', s == 200 and 'attachment' in h.get('content-disposition', '') and 'auth ok' in body, str(h))
        for bad in ('../etc/passwd', '..%2Fetc%2Fpasswd', 'passwd', '.hidden'):
            s, h, body = b.get('/logs/download?name=' + bad)
            check('log name %s is refused' % bad, s == 404 and 'root:' not in body)
        s, h, body = b.get('/api/v1/status')
        check('the status API has data', '"uptime"' in body and '"mem_total"' in body, body[:200])

        # Actions need the token.
        token = b.token()
        for path, fields in (('/services/ctl', {'name': 'probe', 'verb': 'stop'}), ('/power/reboot', {'confirm': PASSWORD})):
            for t in (None, '0' * 64, token[:-1] + ('0' if token[-1] != '0' else '1')):
                s, h, body = b.post(path, fields, t)
                check('POST %s with token %s is refused' % (path, 'missing' if t is None else 'wrong'), s == 403, body[:200])
        s, h, body = b.post('/services/ctl', {'name': 'probe', 'verb': 'stop'}, token, headers={'Origin': 'http://evil.example'})
        check('a form from another origin is refused', s == 403, body[:200])
        out = vm.run('service list')
        check('nothing changed after the refusals', 'probe' in out and 'running' in out, out)
        s, h, body = b.post('/power/reboot', {'confirm': 'salah-sandi'}, token)
        s2, h2, page = b.get('/power')
        check('the wrong password stops a reboot', s == 303 and 'password is wrong' in page, page[:300])
        out = vm.run('uptime')
        check('the machine is still up', 'up' in out, out)
        s, h, body = b.post('/services/ctl', {'name': 'probe', 'verb': 'stop'}, token)
        out = wait_for(vm, 'service list', r'probe\s+\w+\s+stopped')
        check('stopping a service works', s == 303 and re.search(r'probe\s+\w+\s+stopped', out), out)
        s, h, body = b.post('/services/ctl', {'name': 'moorust-web', 'verb': 'stop'}, token)
        page = b.get('/services')[2]
        check('the panel does not stop itself', 'cannot stop itself' in page, page[:300])
        s, h, body = b.post('/services/ctl', {'name': '../x', 'verb': 'stop'}, token)
        check('a bad service name is refused', 'bad name' in b.get('/services')[2])
        s, h, body = b.post('/network/add', {'ssid': 'x', 'password': 'y'}, token)
        check('adding a network without an adapter says so', s == 303 and ('err' in b.get('/network')[2] or 'flash' in b.get('/network')[2]))

        # The action log.
        out = vm.run('cat /var/log/web.log')
        check('the action log has logins, refusals and actions',
              'auth ok' in out and 'auth refused' in out and 'service-stop ok' in out and 'reboot refused' in out
              and 'wrong CSRF' in out and 'without a session' in out, out)
        check('the action log has no password', PASSWORD not in out and 'salah-sandi' not in out, out)
        out = vm.run('ls -l /var/log/web.log')
        check('the action log is private', out.startswith('-rw-------'), out)

        # Logging out, and the limit on failed logins last (it slows later tries).
        s, h, body = b.post('/logout', {}, b.token())
        check('logging out ends the session', s == 303 and b.get('/status')[0] == 303)
        codes = [Browser(port).login('root', 'salah-%d' % i)[0] for i in range(5)]
        check('failed logins end in a lock-out', codes[:3] == [401] * 3 and 429 in codes[3:], str(codes))
        s, h, body = Browser(port).login('root', PASSWORD)
        check('even the right password waits during the lock-out', s == 429, body[:200])
        out = vm.run('cat /var/log/web.log')
        check('the lock-out is in the log', 'too many failed tries' in out, out[-500:])

        # Remember across reboots.
        check('the setting is kept in /etc/services', 'moorust-web.conf' in vm.run('ls /etc/services'))
        vm.run('sync')
        vm.poweroff()
    finally:
        vm.kill()
        for t in tunnels:
            t.terminate()
        tunnels.clear()

    # Second boot on the same disk: it comes back by itself; then off, for good.
    ssh_port = free_port()
    vm = VM(nics=user_nic(ssh_port=ssh_port), initrd=initrd, extra=drive)
    try:
        # The console asks for the password now.
        seen = ANSI.sub('', vm.term.read(240, until=r'Password for root: ', idle=3.0))
        if not check('boots again to the console login', 'Password for root' in seen, seen[-500:]):
            return
        out = vm.send(PASSWORD + '\r', 60)
        check('the console accepts the password', out.rstrip().endswith('#'), out[-300:])
        out = wait_for(vm, 'moorust-web status', r'on \(running\)', tries=40)
        check('it is on after a reboot', 'on (running)' in out, out)
        port, why = open_tunnel(ssh_port)
        if check('the tunnel opens again', port is not None, why):
            s, h, body = Browser(port).login('root', PASSWORD)
            check('logging in after the reboot', s in (303, 429), body[:200])
        out = vm.run('moorust-web off')
        check('moorust-web off', 'MooRust Web: off' in out, out)
        out = vm.run('ss -ltn')
        check('nothing listens after off', ':8080' not in out, out)
        out = vm.run('ls /etc/services')
        check('off is remembered too', 'moorust-web.conf' not in out, out)
        out = ''
        for _ in range(15):
            out = vm.run('for p in $(pgrep moorust-web); do echo left $p; tr "\\0" " " < /proc/$p/cmdline; grep -E "^(State|PPid|Uid)" /proc/$p/status; done')
            if 'left' not in out or ('State:\tZ' in out and out.count('left') == out.count('State:\tZ')):
                break
            time.sleep(1)
        # A zombie waits for init to collect it: gone as far as the machine is concerned.
        check('no process is left', 'left' not in out or out.count('left') == out.count('State:\tZ'), out)
        vm.run('sync')
        vm.poweroff()
    finally:
        vm.kill()
        for t in tunnels:
            t.terminate()


if __name__ == '__main__':
    try:
        web()
    finally:
        shutil.rmtree(WORK, ignore_errors=True)
    finish()
