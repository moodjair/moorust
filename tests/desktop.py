#!/usr/bin/env python3
"""The desktop edition in QEMU, driven by keyboard and mouse and checked from the serial shell.

Needs build/lts (KERNEL_FLAVOR=lts EDITION=gui scripts/make-iso.sh). The browser steps run
only when build/moorust-browser.tar.gz is there. DESK_SHOTS=DIR keeps the screenshots.
"""
import functools
import http.server
import io
import math
import os
import shutil
import struct
import subprocess
import tempfile
import threading
import time
import wave
import zlib

from common import ROOT, check, finish
from qemu import monitor
from vm import VM, initrd_with

KERNEL = ROOT + '/build/lts/bzImage'
INITRD = ROOT + '/build/lts/initramfs-gui.cpio.gz'
BUNDLE = ROOT + '/build/moorust-browser.tar.gz'
WORK = tempfile.mkdtemp(prefix='moorust-desktop-')
SHOTS = os.environ.get('DESK_SHOTS', WORK)
SOCKET = WORK + '/monitor.sock'
KEYS = {' ': 'spc', '.': 'dot', '/': 'slash', '\n': 'ret', '-': 'minus', '>': 'shift-dot',
        ':': 'shift-semicolon', '_': 'shift-minus', '&': 'shift-7', '=': 'equal', '"': 'shift-apostrophe'}


def png(width, height, rgb):
    def chunk(kind, data):
        return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))
    rows = (b'\x00' + bytes(rgb) * width) * height
    return (b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', width, height, 8, 2, 0, 0, 0))
            + chunk(b'IDAT', zlib.compress(rows)) + chunk(b'IEND', b''))


def key(*names, wait=1.0):
    for name in names:
        monitor(SOCKET, 'sendkey ' + name)
    time.sleep(wait)


def type_text(text, wait=1.5):
    key(*[KEYS.get(c, 'shift-' + c.lower() if c.isupper() else c) for c in text], wait=wait)


def click(x, y, wait=1.5):
    # Relative mouse: into the corner, then out to the place.
    monitor(SOCKET, *['mouse_move -120 -120'] * 14)
    time.sleep(0.3)
    while x or y:
        dx, dy = min(x, 60), min(y, 60)
        monitor(SOCKET, 'mouse_move %d %d' % (dx, dy))
        x, y = x - dx, y - dy
    time.sleep(0.5)
    monitor(SOCKET, 'mouse_button 1', 'mouse_button 0')
    time.sleep(wait)


def screen(name):
    """A screenshot, as (width, height, raw RGB)."""
    path = '%s/%s.ppm' % (SHOTS, name)
    monitor(SOCKET, 'screendump ' + path)
    time.sleep(1.5)
    with open(path, 'rb') as f:
        data = f.read()
    _, size, _, pixels = data.split(b'\n', 3)
    width, height = map(int, size.split())
    return width, height, pixels


def count(shot, rgb):
    pixels, wanted = shot[2], bytes(rgb)
    return sum(pixels[i:i + 3] == wanted for i in range(0, len(pixels), 3))


def tone_wav(seconds=4, rate=22050, hz=1000):
    """A loud tone as WAV bytes, mono: 1000 Hz, apart from the 440 Hz of `sound test`."""
    out = io.BytesIO()
    with wave.open(out, 'wb') as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(b''.join(struct.pack('<h', int(20000 * math.sin(i * hz * 2 * math.pi / rate))) for i in range(seconds * rate)))
    return out.getvalue()


def red_pdf():
    """One page with a big red square and a line of text."""
    body = '1 0 0 rg 60 200 300 300 re f 0 g BT /F1 28 Tf 60 120 Td (MooRust PDF) Tj ET'
    objects = ['<< /Type /Catalog /Pages 2 0 R >>', '<< /Type /Pages /Kids [3 0 R] /Count 1 >>',
               '<< /Type /Page /Parent 2 0 R /MediaBox [0 0 420 595] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>',
               '<< /Length %d >>\nstream\n%s\nendstream' % (len(body), body),
               '<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>']
    out, offsets = b'%PDF-1.4\n', []
    for i, o in enumerate(objects):
        offsets.append(len(out))
        out += ('%d 0 obj\n%s\nendobj\n' % (i + 1, o)).encode()
    xref = len(out)
    out += ('xref\n0 %d\n0000000000 65535 f \n' % (len(objects) + 1)).encode()
    out += b''.join(('%010d 00000 n \n' % o).encode() for o in offsets)
    out += ('trailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n' % (len(objects) + 1, xref)).encode()
    return out


def heard_tone(path, hz):
    """Whether a recording has a tenth of a second of a loud tone near `hz`."""
    with wave.open(path) as w:
        rate, channels, data = w.getframerate(), w.getnchannels(), w.readframes(w.getnframes())
    left = [int.from_bytes(data[i:i + 2], 'little', signed=True) for i in range(0, len(data), 2 * channels)]
    size = rate // 10
    for start in range(0, len(left) - size, size):
        part = left[start:start + size]
        crossings = sum((a < 0) != (b < 0) for a, b in zip(part, part[1:]))
        if max(map(abs, part)) > 1000 and abs(crossings * 5 - hz) < hz * 0.05:
            return True
    return False


def machine(initrd, console, extra=()):
    return VM(nics=[], extra=list(extra), boot=[
        '-kernel', KERNEL, '-initrd', initrd, '-m', '3G', '-smp', '4', '-append', console + ' panic=10',
        '-vga', 'std', '-display', 'none', '-monitor', 'unix:%s,server,nowait' % SOCKET,
        '-netdev', 'user,id=n', '-device', 'virtio-net-pci,netdev=n'])


def until(vm, command, wanted, seconds=20):
    """Repeat a command in the serial shell until it prints what is wanted."""
    end = time.time() + seconds
    while True:
        out = vm.run(command)
        if wanted in out or time.time() > end:
            return out
        time.sleep(1)


def expect(vm, name, command, wanted, seconds=20):
    out = until(vm, command, wanted, seconds)
    return check(name, wanted in out, out)


def desktop():
    initrd = initrd_with(WORK, {'usr/share/test/red.png': png(200, 120, (220, 20, 30)),
                                'usr/share/test/tone.wav': tone_wav(), 'usr/share/test/doc.pdf': red_pdf()}, base=INITRD)
    web = WORK + '/web'
    os.makedirs(web)
    with open(web + '/hello.zip', 'wb') as f:
        f.write(b'unduhan-berhasil\n')
    with open(web + '/page.html', 'w') as f:
        f.write('<title>Halaman uji</title><p>uji<script>setTimeout(()=>location="hello.zip",8000)</script>')
    if os.path.exists(BUNDLE):
        os.symlink(BUNDLE, web + '/browser.tar.gz')

    class Quiet(http.server.SimpleHTTPRequestHandler):
        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), functools.partial(Quiet, directory=web))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    host = 'http://10.0.2.2:%d' % server.server_port

    # A USB stick, and a sound card that records what it is given into a file.
    stick, heard = WORK + '/stick.img', WORK + '/heard.wav'
    with open(stick, 'wb') as f:
        f.truncate(64 << 20)
    subprocess.run([shutil.which('mkfs.vfat') or '/usr/sbin/mkfs.vfat', stick], check=True, capture_output=True)
    vm = machine(initrd, 'console=tty0 console=ttyS0', [
        '-device', 'qemu-xhci', '-drive', 'file=%s,if=none,id=stick,format=raw' % stick,
        '-device', 'usb-storage,drive=stick,removable=on',
        '-audiodev', 'wav,id=snd,path=' + heard, '-device', 'intel-hda', '-device', 'hda-output,audiodev=snd'])
    try:
        vm.term.read(90, until=r'# ', idle=6)
        vm.send('\r')
        vm.run('adduser --admin budi')
        vm.send('passwd budi\r', until=r'New password')
        vm.send('rahasia123\r', until=r'Retype')
        out = vm.send('rahasia123\r')
        check('account with a password', 'password updated' in out, out)
        vm.send('desk --boot 2>/tmp/desk.log &\r')
        # The login screen is up once the desktop has listed the screen's modes.
        until(vm, 'ls /run/desk', 'modes', 60)
        time.sleep(3)

        key('tab')
        type_text('salah\n', 4)
        out = vm.run('ls /run/user 2>/dev/null | wc -l')
        check('wrong password stays on the login screen', out.split()[:1] == ['0'], out)
        type_text('rahasia123\n', 4)
        expect(vm, 'login opens a session', 'ls /run/user/1000', 'desk.sock')

        click(84 + 8 + 2 * 34 + 15, 783, 3)  # terminal on the panel: window 0
        type_text('id -u > /tmp/who\n')
        expect(vm, 'programs run as the user', 'cat /tmp/who', '1000')
        # The on-screen keyboard, opened from its panel icon (the fifth quick icon). On this
        # 1280x800 screen its keys are where server/osk.rs's keys_at_points test says.
        type_text('touch /tmp/osk-', 0.5)
        click(84 + 8 + 4 * 34 + 15, 783, 2)
        screen('osk')
        click(829, 658, 0.5)               # l
        click(298, 658, 0.5)               # s
        click(1180, 658, 2)                # Enter
        expect(vm, 'on-screen keyboard types into the terminal', 'ls /tmp', 'osk-ls')
        click(1180, 740, 2)                # Hide
        type_text('sudo id -u > /tmp/sudo\n', 3)
        type_text('rahasia123\n', 4)
        expect(vm, 'sudo works for an administrator', 'cat /tmp/sudo', '0')
        # The keypad: digits with Num Lock (on from the start), nothing for 5 without it.
        type_text('echo ', 0.5)
        key('kp_1', 'kp_2', wait=0.5)
        type_text(' > /tmp/kp\n')
        expect(vm, 'num lock: the keypad types digits', 'cat /tmp/kp', '12')
        key('num_lock')
        type_text('echo ', 0.5)
        key('kp_5', wait=0.5)
        type_text('b > /tmp/kp2\n')
        key('num_lock')
        out = vm.run('cat /tmp/kp2')
        check('num lock: off turns the digits into keys', out.split()[-1:] == ['b'], out)
        # Workspaces: the second one is empty, and coming back gives the terminal the keyboard.
        one = screen('workspace-1')
        key('ctrl-alt-right', wait=2)
        two = screen('workspace-2')
        check('workspaces: the terminal is not on the second one', one[2] != two[2])
        key('ctrl-alt-left', wait=2)
        type_text('touch /tmp/back-on-1\n')
        expect(vm, 'workspaces: back on the first, the terminal has the keyboard', 'ls /tmp', 'back-on-1')
        # Clipboard history: Super+V opens it over everything, Esc closes it.
        key('meta_l-v', wait=1.5)
        screen('clipboard-history')
        key('esc')
        type_text('cat /etc/ssh/password.budi > /tmp/secret\n')
        out = vm.run('wc -c < /tmp/secret')
        check('password files stay private', out.split()[:1] == ['0'], out)

        home = '/data/home/budi'
        expect(vm, 'USB stick is mounted', 'grep -c " /media/sda " /proc/mounts', '1')
        type_text('echo isi > /media/sda/catatan\n')
        expect(vm, 'the user can write to the stick', 'cat /media/sda/catatan', 'isi')
        type_text('sound volume > /tmp/volume\nsound test\n', 4)
        expect(vm, 'sound: volume set at login', 'cat /tmp/volume', '70%')
        type_text('echo satu > a.txt\necho dua > b.txt\n')
        type_text('desk files &\n', 4)  # window 1
        type_text('a', 1)
        key('f2')
        key(*['backspace'] * 5)
        type_text('c.txt\n')
        expect(vm, 'files: rename', 'ls ' + home, 'c.txt')
        type_text('b', 1)
        key('delete', wait=2)
        expect(vm, 'files: delete goes to the trash', 'ls %s/.Trash; ls %s' % (home, home), 'b.txt')
        out = vm.run('test -e %s/b.txt && echo ada || echo hilang' % home)
        check('files: the original is gone', 'hilang' in out, out)
        type_text('c', 1)
        key('ctrl-c', 'ctrl-v', wait=2)
        expect(vm, 'files: copy and paste', 'ls ' + home, 'c (2).txt')
        screen('files')
        click(92 + 156, 88 + 326, 4)       # the eject mark beside the stick (SIDE-20, Devices row)
        out = vm.run('grep -c " /media/sda " /proc/mounts')
        check('files: eject unmounts the stick', out.split()[:1] == ['0'], out)
        key('alt-f4')

        type_text('desk view /usr/share/test/red.png &\n', 4)  # window 2
        shot = screen('viewer')
        check('image viewer shows the picture', count(shot, (220, 20, 30)) > 20000)
        key('alt-f4')

        type_text('desk settings &\n', 4)  # window 3, its content at (156, 144)
        click(220, 325)                    # Users
        click(556, 252, 0.5)
        type_text('siti')
        click(556, 282, 0.5)
        type_text('sandibaru1')
        click(556, 564, 0.5)
        type_text('rahasia123')
        screen('users')
        click(696, 312, 6)                 # Add user
        expect(vm, 'settings: add a user', 'grep -c ^siti: /etc/passwd; ls /etc/ssh', 'password.siti')
        click(220, 357)                    # Timers
        click(556, 404, 0.5)
        type_text('gui')
        click(556, 434, 0.5)
        type_text('every 1h')
        click(556, 464, 0.5)
        type_text('id -un > /tmp/from-gui')
        click(556, 564, 0.5)
        type_text('rahasia123')
        click(518, 494, 6)                 # Add timer
        expect(vm, 'settings: add a timer, as the user', 'cat /etc/services/gui.conf', 'user budi')
        click(352, 348, 6)                 # Run now
        expect(vm, 'settings: run a timer now', 'cat /tmp/from-gui', 'budi')
        screen('timers')
        key('alt-f4')

        type_text('desk store &\n', 4)  # window 4
        screen('store')
        key('alt-f4')

        type_text('desk edit &\n', 4)  # window 5
        type_text('isi dialog', 1)
        key('ctrl-shift-s', wait=2)
        key(*['backspace'] * 12)
        type_text('dialog.txt', 1)
        screen('save-dialog')
        key('ret', wait=2)
        expect(vm, 'editor: Save as through the dialog', 'cat %s/dialog.txt' % home, 'isi dialog')
        key('alt-f4')

        type_text('desk disks &\n', 5)  # window 6, its content at (252, 228)
        screen('disks')
        out = vm.run('ls /sys/block')
        check('disks: the stick is listed', 'sda' in out, out)
        click(252 + 428, 228 + 482, 1)     # Format...
        type_text('MOOTEST', 0.5)
        key('tab')
        type_text('sda', 0.5)
        key('tab')
        type_text('rahasia123', 0.5)
        screen('disks-format')
        key('ret', wait=12)
        out = until(vm, 'grep " /media/sda1 " /proc/mounts', 'vfat', 30)
        check('disks: the stick is formatted and mounted again', 'vfat' in out, out)
        out = vm.run('ls -a /media/sda1; cat /sys/block/sda/sda1/uevent | grep PARTNAME')
        check('disks: nothing old is left on it', 'catatan' not in out and 'PARTNAME=data' in out, out)
        screen('disks-done')
        key('alt-f4')

        key('print', wait=4)
        expect(vm, 'screenshot is saved', 'ls %s/Pictures' % home, 'screenshot-')
        key('meta_l-l', wait=2)
        screen('locked')
        type_text('touch /tmp/while-locked\n', 4)  # a wrong password, to the lock
        out = vm.run('test -e /tmp/while-locked && echo ada || echo tidak')
        check('lock: nothing reaches the applications', 'tidak' in out, out)
        type_text('rahasia123\n', 4)
        type_text('touch /tmp/unlocked\n')
        expect(vm, 'lock: the password opens it', 'ls /tmp', 'unlocked')

        type_text('echo mode=1024x768 > .desk.conf\n', 8)
        check('resolution changes', screen('small')[0] == 1024)
        type_text('rm .desk.conf\n', 8)
        check('and changes back', screen('large')[0] == 1280)

        for name in ('tasks', 'network', 'logs'):
            type_text('desk %s &\n' % name, 5)
            screen(name)
            key('alt-f4')
        type_text('desk settings Sound &\n', 5)
        screen('sound')
        key('alt-f4')

        if os.path.exists(BUNDLE):
            out = vm.run('desk browser install %s/browser.tar.gz' % host, 600)
            check('browser installs', 'installed' in out, out)
            type_text('desk browser %s/page.html &\n' % host, 6)
            expect(vm, 'browser: download into the user folder', 'cat %s/Downloads/hello.zip' % home,
                   'unduhan-berhasil', 120)
            expect(vm, 'browser: history', 'cat /data/browser-profile/budi/history', 'page.html')
            key('ctrl-d', wait=2)
            expect(vm, 'browser: bookmark', 'cat /data/browser-profile/budi/bookmarks', 'page.html')
            out = vm.run('for p in /proc/[0-9]*; do grep -q "^Name:.moo-browser" $p/status && grep ^Uid $p/status; done')
            check('browser does not run as root', '1000' in out, out)
            screen('browser')
            key('alt-f4', wait=3)

        # After the clicked windows, so that their places stay as they were.
        type_text('desk pdf /usr/share/test/doc.pdf &\n', 8)
        shot = screen('pdf')
        check('document viewer shows the page', count(shot, (255, 0, 0)) > 20000, 'red pixels %d' % count(shot, (255, 0, 0)))
        key('alt-f4')
        type_text('desk play /usr/share/test/tone.wav &\n', 6)  # four seconds of 1000 Hz, checked below
        screen('player')
        key('alt-f4', wait=2)

        # The menu finds an entry by another name (Indonesian here) and Enter starts it.
        key('meta_l', wait=1)
        type_text('konsol', 1)
        screen('menu-search')
        key('ret', wait=4)
        type_text('mkdir -p dalam/lebih && echo x > dalam/lebih/cari-saya.txt\n')
        type_text('echo menu-ok > /tmp/menu\n')
        expect(vm, 'menu: typing filters, Enter starts the first', 'cat /tmp/menu', 'menu-ok')
        # Files: Ctrl+F searches below the folder; Enter takes the first hit, Enter opens it.
        type_text('desk files &\n', 4)
        key('ctrl-f')
        type_text('cari-saya', 3)
        screen('files-search')
        key('ret', wait=1)
        key('ret', wait=4)
        expect(vm, 'files: search finds a file two folders down', 'ps | grep "[d]esk edit"', 'dalam/lebih/cari-saya.txt')
        key('alt-f4', wait=2)               # the editor, the files, the terminal from the menu
        key('alt-f4', wait=2)
        key('alt-f4', wait=2)

        click(40, 783)                      # menu
        click(60, 800 - 34 - 28 // 2, 4)    # its last entry: log out
        out = vm.run('ps | grep -c "[d]esk term"')
        check('logging out closes the applications', out.split()[:1] == ['0'], out)
        screen('logout')
        out = vm.run('moorust backup /data/b.tar.gz; rm %s/c.txt; moorust restore /data/b.tar.gz; ls %s' % (home, home), 60)
        check('backup and restore bring a file back', 'c.txt' in out.split('restored')[-1], out)
        out = vm.run('cat /tmp/desk.log')
        check('the desktop reported no errors', 'rror' not in out and 'panic' not in out, out)
        vm.poweroff()
    finally:
        vm.kill()
        server.shutdown()
    with wave.open(heard) as w:
        data = w.readframes(w.getnframes())
    loud = max((abs(int.from_bytes(data[i:i + 2], 'little', signed=True)) for i in range(0, len(data), 2)), default=0)
    check('sound reaches the card', loud > 1000, 'loudest sample %d' % loud)
    check('media player: its tone reaches the card', heard_tone(heard, 1000))


def autostart():
    """With only an open root account the desktop edition boots straight into the desktop."""
    vm = machine(INITRD, 'console=ttyS0 console=tty0')
    try:
        end = time.time() + 120
        while True:
            time.sleep(5)
            width, _, pixels = screen('autostart')
            r, g, b = pixels[(10 * width + width // 2) * 3:][:3]
            # The console is black; any wallpaper is not.
            if r + g + b > 50 or time.time() > end:
                break
        check('the desktop starts at boot', r + g + b > 50, 'pixel %s' % ((r, g, b),))
    finally:
        vm.kill()


if __name__ == '__main__':
    try:
        autostart()
        desktop()
    finally:
        shutil.rmtree(WORK, ignore_errors=True)
    finish()
