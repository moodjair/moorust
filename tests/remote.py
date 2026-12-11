#!/usr/bin/env python3
"""The remote screen (an RFB/VNC server in the desktop) in QEMU, with a small Python viewer.

Needs build/lts (EDITION=gui, as tests/desktop.py does). The guest listens on its own
127.0.0.1:5900 only, so the viewer connects the way the owner does: through `ssh -L` (the
guest's sshd forwards to loopback ports only). Also needs `cryptography` or an OpenSSL
command with the legacy provider, for the DES of VNC passwords.
"""
import os
import shutil
import socket
import struct
import subprocess
import time
import zlib

from common import check, finish
import desktop
from desktop import SOCKET, WORK, click, count, expect, key, screen, type_text, until
from vm import VM, free_port, initrd_with

RED = (0xb8, 0x3c, 0x3c)  # the indicator bar on the physical screen


def des_encrypt(key8, data):
    """DES with one key, ECB, no padding."""
    try:
        try:
            from cryptography.hazmat.decrepit.ciphers.algorithms import TripleDES
        except ImportError:
            from cryptography.hazmat.primitives.ciphers.algorithms import TripleDES
        from cryptography.hazmat.primitives.ciphers import Cipher, modes
        e = Cipher(TripleDES(key8 * 3), modes.ECB()).encryptor()
        return e.update(data) + e.finalize()
    except ImportError:
        r = subprocess.run(['openssl', 'enc', '-des-ecb', '-nopad', '-K', key8.hex(), '-provider', 'legacy',
                            '-provider', 'default'], input=data, capture_output=True)
        return r.stdout


def vnc_response(password, challenge):
    key8 = bytes(int('{:08b}'.format(b)[::-1], 2) for b in password.encode()[:8].ljust(8, b'\0'))
    return des_encrypt(key8, challenge)


class Refused(Exception):
    pass


class Viewer:
    """Just enough of a VNC viewer: RFB 3.8, VNC authentication, Raw and ZRLE."""

    def __init__(self, port, password, zrle=True, version=b'RFB 003.008\n', timeout=30):
        self.s = socket.create_connection(('127.0.0.1', port), timeout=timeout)
        self.received = 0
        self.cut = None
        banner = self.read(12)
        assert banner == b'RFB 003.008\n', banner
        self.s.sendall(version)
        if version == b'RFB 003.003\n':
            kind = struct.unpack('>I', self.read(4))[0]
            if kind == 0:
                raise Refused(self.reason())
        else:
            n = self.read(1)[0]
            if n == 0:
                raise Refused(self.reason())
            assert 2 in self.read(n)
            self.s.sendall(b'\x02')
        self.s.sendall(vnc_response(password, self.read(16)))
        if struct.unpack('>I', self.read(4))[0] != 0:
            raise Refused(self.reason() if version == b'RFB 003.008\n' else 'failed')
        self.s.sendall(b'\x01')
        self.w, self.h = struct.unpack('>HH', self.read(4))
        self.format = self.read(16)
        self.name = self.read(struct.unpack('>I', self.read(4))[0])
        self.fb = bytearray(self.w * self.h * 4)
        self.z = zlib.decompressobj()
        encodings = [16, 0] if zrle else [0]
        self.s.sendall(struct.pack('>BxH', 2, len(encodings)) + b''.join(struct.pack('>i', e) for e in encodings))

    def read(self, n):
        out = b''
        while len(out) < n:
            chunk = self.s.recv(n - len(out))
            if not chunk:
                raise EOFError('the server closed the connection')
            out += chunk
        self.received += n
        return out

    def reason(self):
        try:
            return self.read(struct.unpack('>I', self.read(4))[0]).decode()
        except (EOFError, ConnectionError):
            return 'closed'

    # ---- what the viewer sends ----
    def request(self, incremental=False, rect=None):
        x, y, w, h = rect or (0, 0, self.w, self.h)
        self.s.sendall(struct.pack('>BBHHHH', 3, incremental, x, y, w, h))

    def key(self, sym, down=True):
        self.s.sendall(struct.pack('>BBxxI', 4, down, sym))

    def press(self, sym):
        self.key(sym, True)
        self.key(sym, False)

    def type(self, text, wait=0.03):
        """Typed as a viewer does it: Shift is pressed for capitals, and not for others."""
        for c in text:
            sym = {'\n': 0xff0d, '\t': 0xff09}.get(c, ord(c))
            if c.isupper():
                self.key(0xffe1)
            self.press(sym)
            if c.isupper():
                self.key(0xffe1, False)
            time.sleep(wait)

    def pointer(self, x, y, buttons=0):
        self.s.sendall(struct.pack('>BBHH', 5, buttons, x, y))

    def click(self, x, y):
        self.pointer(x, y)
        time.sleep(0.2)
        self.pointer(x, y, 1)
        time.sleep(0.1)
        self.pointer(x, y, 0)

    def send_cut(self, text):
        data = text.encode('latin-1')
        self.s.sendall(struct.pack('>BxxxI', 6, len(data)) + data)

    # ---- what the server sends ----
    def next_message(self, timeout=10):
        """Read one message; the number of rectangles of an update, else the type's name."""
        self.s.settimeout(timeout)
        kind = self.read(1)[0]
        if kind == 3:
            _, length = struct.unpack('>3sI', self.read(7))
            self.cut = self.read(length).decode('latin-1')
            return 'cut'
        if kind == 2:
            return 'bell'
        assert kind == 0, 'message %d' % kind
        self.read(1)
        n = struct.unpack('>H', self.read(2))[0]
        for _ in range(n):
            x, y, w, h, enc = struct.unpack('>HHHHi', self.read(12))
            assert x + w <= self.w and y + h <= self.h, 'rectangle outside the screen'
            if enc == 0:
                for row in range(h):
                    o = ((y + row) * self.w + x) * 4
                    self.fb[o:o + 4 * w] = self.read(4 * w)
            elif enc == 16:
                data = self.z.decompress(self.read(struct.unpack('>I', self.read(4))[0]))
                self.zrle(x, y, w, h, data)
            else:
                raise AssertionError('encoding %d' % enc)
        return n

    def update(self, incremental=False, rect=None, timeout=10):
        """Ask and wait for one update; the number of rectangles and the bytes it took."""
        before = self.received
        self.request(incremental, rect)
        while True:
            got = self.next_message(timeout)
            if isinstance(got, int):
                return got, self.received - before

    def put_row(self, x, y, w, pixels):
        o = (y * self.w + x) * 4
        self.fb[o:o + 4 * w] = pixels

    def zrle(self, x, y, w, h, data):
        pos = 0
        for ty in range(y, y + h, 64):
            th = min(64, y + h - ty)
            for tx in range(x, x + w, 64):
                tw = min(64, x + w - tx)
                sub = data[pos]
                pos += 1
                if sub == 1:
                    px = bytes(data[pos:pos + 3]) + b'\0'
                    pos += 3
                    for row in range(th):
                        self.put_row(tx, ty + row, tw, px * tw)
                elif sub == 0:
                    for row in range(th):
                        r = data[pos:pos + 3 * tw]
                        pos += 3 * tw
                        out = bytearray(4 * tw)
                        out[0::4], out[1::4], out[2::4] = r[0::3], r[1::3], r[2::3]
                        self.put_row(tx, ty + row, tw, out)
                elif 2 <= sub <= 16:
                    palette = [bytes(data[pos + 3 * i:pos + 3 * i + 3]) + b'\0' for i in range(sub)]
                    pos += 3 * sub
                    bits = 1 if sub == 2 else 2 if sub <= 4 else 4
                    size = (tw * bits + 7) // 8
                    for row in range(th):
                        r = data[pos:pos + size]
                        pos += size
                        out = b''.join(palette[(r[i * bits // 8] >> (8 - bits - i * bits % 8)) & ((1 << bits) - 1)]
                                       for i in range(tw))
                        self.put_row(tx, ty + row, tw, out)
                else:
                    raise AssertionError('ZRLE subencoding %d' % sub)
        assert pos == len(data), (pos, len(data))

    def rgb(self):
        out = bytearray(self.w * self.h * 3)
        out[0::3], out[1::3], out[2::3] = self.fb[2::4], self.fb[1::4], self.fb[0::4]
        return bytes(out)

    def close(self):
        self.s.close()


def same(viewer, shot):
    """The share of pixels where the viewer's picture and QEMU's screendump agree."""
    width, height, pixels = shot
    if (width, height) != (viewer.w, viewer.h):
        return 0.0
    mine, differ = viewer.rgb(), 0
    for row in range(height):
        a, b = mine[row * width * 3:(row + 1) * width * 3], pixels[row * width * 3:(row + 1) * width * 3]
        if a != b:
            differ += sum(a[i:i + 3] != b[i:i + 3] for i in range(0, len(a), 3))
    return 1 - differ / (width * height)


def closed(viewer, seconds=5):
    """Whether the server hangs up (after whatever it still has to say)."""
    viewer.s.settimeout(1)
    end = time.time() + seconds
    while time.time() < end:
        try:
            if not viewer.s.recv(65536):
                return True
        except ConnectionError:
            return True
        except (TimeoutError, socket.timeout):
            pass
    return False


def remote():
    ssh_key = WORK + '/id'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', ssh_key], check=True)
    with open(ssh_key + '.pub', 'rb') as f:
        initrd = initrd_with(WORK, {'etc/ssh/authorized_keys': f.read()}, base=desktop.INITRD)
    ssh_port, local = free_port(), free_port()
    vm = VM(nics=[], boot=[
        '-kernel', desktop.KERNEL, '-initrd', initrd, '-m', '2G', '-smp', '2',
        '-append', 'console=tty0 console=ttyS0 panic=10', '-vga', 'std', '-display', 'none',
        '-monitor', 'unix:%s,server,nowait' % SOCKET,
        '-netdev', 'user,id=n,hostfwd=tcp:127.0.0.1:%d-:22' % ssh_port, '-device', 'virtio-net-pci,netdev=n'])
    tunnel = None
    try:
        vm.term.read(90, until=r'# ', idle=6)
        vm.send('\r')
        vm.run('adduser --admin budi')
        vm.send('passwd budi\r', until=r'New password')
        vm.send('rahasia123\r', until=r'Retype')
        vm.send('rahasia123\r')
        vm.send('desk --boot 2>/tmp/desk.log &\r')
        until(vm, 'ls /run/desk', 'modes', 60)
        time.sleep(3)

        out = vm.run('desk remote status')
        check('off by default', 'remote screen: off' in out, out)
        out = vm.run('ls /etc/desk-remote.conf 2>&1; netstat -ltn | grep -c 5900')
        check('off: nothing listens, no file', 'No such file' in out and out.split()[-1] == '0', out)

        out = vm.run('desk remote on')
        check('desk remote on says how to connect', 'ssh -L 5900:127.0.0.1:5900' in out, out)
        out = until(vm, 'desk remote status', 'waiting for a viewer', 20)
        check('status: waiting for a viewer', 'waiting for a viewer on 127.0.0.1:5900' in out, out)
        password = vm.run('desk remote password').split()[-1]
        check('a random password of eight characters is made', len(password) == 8 and password.isalnum(), password)
        check('...and the same one stays', vm.run('desk remote password').split()[-1] == password)
        out = vm.run('ls -l /etc/desk-remote.conf')
        check('the password file is root-only', out.startswith('-rw-------'), out)
        out = vm.run('netstat -ltn | grep 5900')
        check('it listens on 127.0.0.1 only', '127.0.0.1:5900' in out and '0.0.0.0:5900' not in out and ':::5900' not in out, out)
        out = vm.run('nft list ruleset 2>&1 | grep -c 5900; firewall status 2>&1 | grep -c 5900')
        check('no firewall rule is opened', out.split() == ['0', '0'], out)
        out = vm.run('su budi -c "desk remote on" 2>&1; id -u')
        check('only root switches it', 'needs root' in out or 'Permission' in out or 'denied' in out, out)

        # The way the owner does it.
        tunnel = subprocess.Popen(['ssh', '-N', '-F', '/dev/null', '-p', str(ssh_port), '-i', ssh_key,
                                   '-o', 'IdentitiesOnly=yes', '-o', 'StrictHostKeyChecking=no',
                                   '-o', 'UserKnownHostsFile=/dev/null', '-o', 'LogLevel=ERROR',
                                   '-o', 'ExitOnForwardFailure=yes', '-L', '127.0.0.1:%d:127.0.0.1:5900' % local,
                                   'root@127.0.0.1'])
        for _ in range(60):
            try:
                socket.create_connection(('127.0.0.1', local), timeout=1).close()
                break
            except OSError:
                time.sleep(1)
        # The guest's sshd forwards to its own loopback and to nothing else.
        other = free_port()
        stray = subprocess.Popen(['ssh', '-N', '-F', '/dev/null', '-p', str(ssh_port), '-i', ssh_key,
                                  '-o', 'IdentitiesOnly=yes', '-o', 'StrictHostKeyChecking=no',
                                  '-o', 'UserKnownHostsFile=/dev/null', '-o', 'LogLevel=ERROR',
                                  '-L', '127.0.0.1:%d:192.0.2.1:80' % other, 'root@127.0.0.1'])
        try:
            for _ in range(30):
                try:
                    probe = socket.create_connection(('127.0.0.1', other), timeout=5)
                    break
                except OSError:
                    time.sleep(1)
            probe.settimeout(10)
            try:
                refused = probe.recv(10) == b''
            except ConnectionError:
                refused = True
            check('ssh -L to another address than the loopback is refused', refused)
            probe.close()
        finally:
            stray.kill()
        probe = subprocess.run(['ssh', '-F', '/dev/null', '-p', str(ssh_port), '-i', ssh_key, '-o', 'IdentitiesOnly=yes',
                                '-o', 'StrictHostKeyChecking=no', '-o', 'UserKnownHostsFile=/dev/null', '-o', 'LogLevel=ERROR',
                                'root@127.0.0.1', 'echo ok'], capture_output=True, text=True, timeout=30)
        check('ssh works with the test key', probe.stdout.strip() == 'ok', probe.stderr)

        # Wrong password first: refused, with a reason.
        try:
            Viewer(local, 'WRONGpw1')
            check('a wrong password is refused', False)
        except Refused as e:
            check('a wrong password is refused', 'Wrong password' in str(e), str(e))

        v = Viewer(local, password)
        check('the right password gets in; the server says MooRust', v.name == b'MooRust' and (v.w, v.h) == (1280, 800), '%s %dx%d' % (v.name, v.w, v.h))
        n, size = v.update()
        shot = screen('remote-login')
        agree = same(v, shot)
        check('ZRLE: the login screen matches the physical screen', agree > 0.99, '%.4f' % agree)
        check('ZRLE: the first picture is small', size < 150_000, str(size))
        before = count(shot, RED)
        check('the physical screen shows the viewer indicator', before > 3000, str(before))

        # Raw too, in a second viewer after the first has gone.
        v.close()
        time.sleep(1.5)
        raw = Viewer(local, password, zrle=False)
        n, size = raw.update()
        agree = same(raw, screen('remote-raw'))
        check('Raw: the login screen matches', agree > 0.99 and size > 4_000_000, '%.4f %d' % (agree, size))
        raw.close()
        time.sleep(1.5)
        check('no indicator once the viewer has gone', count(screen('remote-gone'), RED) == 0)
        old = Viewer(local, password, version=b'RFB 003.003\n')
        old.update()
        check('RFB 3.3 viewers work too', old.w == 1280)
        old.close()
        time.sleep(1.5)

        v = Viewer(local, password)
        v.update()
        # The login screen stays: nothing happens without the password.
        v.press(0xff0d)
        v.click(60, 60)
        v.key(0xffe3)
        v.key(0xffe9)
        v.press(0xff08)
        v.key(0xffe9, False)
        v.key(0xffe3, False)
        time.sleep(2)
        check('Ctrl+Alt+Backspace from a viewer does not end the desktop', vm.run('pgrep -x desk | wc -l').split()[0] != '0')
        v.press(0xff09)
        v.type('salah\n')
        time.sleep(3)
        out = vm.run('ls /run/user 2>/dev/null | wc -l')
        check('wrong account password: still on the login screen', out.split()[:1] == ['0'], out)
        v.type('rahasia123\n')
        expect(vm, 'logging in through the viewer opens the session', 'ls /run/user/1000', 'desk.sock', 30)
        time.sleep(3)
        n, size = v.update(incremental=True)
        n, size = v.update()
        check('the desktop is shown after login', same(v, screen('remote-desktop')) > 0.99)

        # Pointer and keys: the terminal icon of the panel, then commands.
        v.click(84 + 8 + 2 * 34 + 15, 783)
        time.sleep(4)
        v.type('id -u > /tmp/who\n')
        v.type('echo A@b~ > /tmp/shift\n')
        v.type('echo "q" ; echo ok1 > /tmp/ok1\n')
        expect(vm, 'viewer keys and pointer: a terminal opened and typed into', 'cat /tmp/who', '1000')
        out = vm.run('cat /tmp/shift')
        check('shifted characters (with and without Shift pressed by the viewer)', out.split()[-1:] == ['A@b~'], out)
        # A change of a few cells is a small incremental update.
        v.update(incremental=True, timeout=10)
        v.type('echo klik')
        time.sleep(1)
        n, size = v.update(incremental=True)
        check('dirty rectangles: typing sends a small update', 0 < n <= 4 and size < 60_000, '%d rects, %d bytes' % (n, size))
        time.sleep(1)
        agree = same(v, screen('remote-terminal'))
        check('the picture still matches the screen', agree > 0.99, '%.4f' % agree)
        v.type('\n')

        # Wheel and middle button must not break anything.
        v.pointer(400, 300, 8)
        v.pointer(400, 300, 0)
        v.pointer(400, 300, 16)
        v.pointer(400, 300, 0)

        # The clipboard, both ways.
        v.send_cut('halo dari viewer')
        time.sleep(2)
        out = vm.run('cat /run/user/1000/desk-clipboard')
        check('clipboard: from the viewer to the desktop', 'halo dari viewer' in out, out)
        vm.run('printf "salam dari mesin" > /run/user/1000/desk-clipboard')
        end = time.time() + 15
        while v.cut is None and time.time() < end:
            try:
                v.next_message(1)
            except (socket.timeout, TimeoutError):
                v.request(True)
        check('clipboard: from the desktop to the viewer', v.cut == 'salam dari mesin', str(v.cut))

        # The lock screen: a viewer meets the same password prompt.
        v.key(0xffeb)
        v.press(ord('l'))
        v.key(0xffeb, False)
        time.sleep(3)
        v.type('touch /tmp/leak\n')
        time.sleep(1)
        out = vm.run('ls /tmp/leak 2>&1')
        check('screen lock: typing at a locked screen reaches nothing', 'No such file' in out, out)
        v.type('salah-salah\n')
        time.sleep(3)
        v.type('touch /tmp/leak2\n')
        time.sleep(1)
        check('screen lock: a wrong password does not unlock', 'No such file' in vm.run('ls /tmp/leak2 2>&1'))
        v.type('rahasia123\n')
        time.sleep(4)
        v.type('touch /tmp/after\n')
        expect(vm, 'screen lock: the password unlocks, and the keys reach the terminal again', 'ls /tmp', 'after')

        # Hang up with the click on the indicator.
        click(640, 12, 3)
        check('clicking the indicator disconnects the viewer', closed(v))
        check('...and it goes away', count(screen('remote-clicked'), RED) == 0)
        out = vm.run('desk remote status')
        check('status: waiting again', 'waiting for a viewer' in out, out)

        # `desk remote disconnect`, and the indicator again.
        v = Viewer(local, password)
        v.update()
        out = vm.run('desk remote status')
        check('status: a viewer is connected', 'viewer is connected' in out, out)
        vm.run('desk remote disconnect')
        check('desk remote disconnect hangs up', closed(v))

        # Hostile bytes: the connection ends, the desktop lives.
        for junk in [b'GET / HTTP/1.1\r\nHost: x\r\n\r\n', b'RFB 003.008\n\xff\xff\xff', os.urandom(5000), b'RFB 003.008\n' + b'\x01' * 100]:
            s = socket.create_connection(('127.0.0.1', local), timeout=10)
            try:
                s.recv(12)
                s.sendall(junk)
            except OSError:
                pass
            s.close()
        for bad in [b'\x63', b'\x02\x00\xff\xff', b'\x06\x00\x00\x00\xff\xff\xff\xff', b'\x00' * 20]:
            v = Viewer(local, password)
            v.update()
            v.s.sendall(bad)
            check('hostile message %r ends the connection' % bad[:6], closed(v))
        # A request for an absurd area is answered with what exists, or nothing, never a crash.
        v = Viewer(local, password)
        v.s.sendall(struct.pack('>BBHHHH', 3, 0, 60000, 60000, 60000, 60000) + struct.pack('>BBHHHH', 3, 0, 0, 0, 65535, 65535))
        n = v.next_message()
        check('an oversized request is cut to the screen', n > 0)
        v.close()
        time.sleep(1.5)
        out = vm.run('desk remote status; pgrep -x desk | wc -l')
        check('the desktop is fine after the hostile input', 'waiting for a viewer' in out and out.split()[-1] != '0', out)

        # Guessing is slowed down.
        for _ in range(3):
            try:
                Viewer(local, 'WRONGpw2')
            except Refused:
                pass
            time.sleep(0.3)
        try:
            Viewer(local, password)
            check('after three wrong passwords even the right one waits', False)
        except Refused as e:
            check('after three wrong passwords even the right one waits', 'wait' in str(e), str(e))
        out = vm.run('desk remote status')
        check('status shows the lock-out', 'refused for' in out, out)
        time.sleep(12)
        v = Viewer(local, password)
        check('...and then it works again', v.update()[0] > 0)
        v.close()
        time.sleep(1.5)

        # A new password: the old one stops working.
        new = vm.run('desk remote password new').split()[-1]
        time.sleep(2.5)
        check('a new password differs', new != password and len(new) == 8, new)
        try:
            Viewer(local, password)
            check('the old password stops working', False)
        except Refused:
            check('the old password stops working', True)
        v = Viewer(local, new)
        check('the new one works', v.update()[0] > 0)

        # Kept for the next boot, and gone again with `off`.
        out = vm.run('moorust backup /data/r.tar.gz; rm /etc/desk-remote.conf; moorust restore /data/r.tar.gz; cat /etc/desk-remote.conf; ls -l /etc/desk-remote.conf', 60)
        check('the setting is part of backups', 'enabled=yes' in out and 'password=' + new in out, out)
        vm.run('desk remote off')
        check('off: the viewer is thrown out', closed(v, 8))
        time.sleep(1.5)
        out = vm.run('desk remote status; netstat -ltn | grep -c 5900')
        check('off: it listens no more', 'remote screen: off' in out and out.split()[-1] == '0', out)

        # The Settings page.
        type_text('desk settings Remote &\n', 4)
        screen('settings-remote')
        out = vm.run('cat /tmp/desk.log')
        check('the desktop logged no panic', 'panic' not in out, out[-1500:])
        vm.poweroff()
    finally:
        if tunnel:
            tunnel.kill()
        vm.kill()


if __name__ == '__main__':
    try:
        key_check = des_encrypt(bytes.fromhex('133457799bbcdff1'), bytes.fromhex('0123456789abcdef'))
        if key_check != bytes.fromhex('85e813540f0ab405'):
            print('no DES available for the test (install python3-cryptography)')
            raise SystemExit(2)
        remote()
    finally:
        shutil.rmtree(WORK, ignore_errors=True)
    finish()
