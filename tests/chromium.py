#!/usr/bin/env python3
"""The browser add-ons in QEMU: Chromium from build/moorust-chromium.tar.gz and Google Chrome
downloaded from Google (the guest needs the internet), installed with Software, started from the
desktop, and checked from the serial shell, from what the page tells the test's web server and
from the sound the card was given.

Needs build/lts (KERNEL_FLAVOR=lts EDITION=gui scripts/make-iso.sh) and
scripts/build-chromium.sh. DESK_SHOTS=DIR keeps the screenshots.
"""
import functools
import http.server
import os
import re
import shutil
import threading
import time
import urllib.parse

from common import ROOT, check, finish
from ipp_printer import Printer
from desktop import INITRD, WORK, click, expect, heard_tone, key, machine, screen, type_text, until

BUNDLE = ROOT + '/build/moorust-chromium.tar.gz'
PAGE = b'''<!doctype html><meta charset=utf-8><title>Halaman uji Chromium</title>
<body style="background:#fff;font:24px sans-serif">
<div style="width:500px;height:120px;background:rgb(220,20,30)"></div>
<h1>MooRust + Chromium</h1><p>Huruf: Arial, <i>miring</i>, \xe4\xbd\xa0\xe5\xa5\xbd \xf0\x9f\x98\x80
<p><input id=text autofocus placeholder="ketik di sini"> <select><option>satu<option>dua</select>
<p><a href="hello.zip">unduh</a>
<script>
const tell = (k, v) => fetch('/report?' + k + '=' + encodeURIComponent(v))
tell('visits', localStorage.n = +(localStorage.n || 0) + 1)
text.oninput = () => tell('typed', text.value)
let audio
onkeydown = e => {
  if (e.key != 'F2') return
  audio = new AudioContext()
  const o = audio.createOscillator()
  o.frequency.value = 1000
  o.connect(audio.destination)
  o.start()
  o.stop(audio.currentTime + 3)
  tell('audio', 'started')
}
</script>'''
reports = []
# Without KVM the machine is emulated and Chromium takes many times as long.
SLOW = 1 if os.access('/dev/kvm', os.R_OK | os.W_OK) else 6


class Site(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        path, _, query = self.path.partition('?')
        if path != '/report':
            return super().do_GET()
        reports.append(urllib.parse.unquote(query))
        self.send_response(204)
        self.end_headers()


def reported(wanted, seconds=60, times=None):
    end = time.time() + seconds * SLOW
    times = times or 1
    while reports.count(wanted) < times and time.time() < end:
        time.sleep(1)
    return reports.count(wanted) >= times


def processes(program):
    """Every process of a browser: account, seccomp mode, user namespace and command line."""
    return ('for p in /proc/[0-9]*; do grep -q "^%s" $p/cmdline && '
            'echo "P $(grep ^Uid $p/status | head -c 14) S $(grep ^Seccomp: $p/status) '
            'N $(readlink $p/ns/user) C $(head -c 1500 $p/cmdline)"; done' % program)


def sandboxed(vm, name, program):
    out = vm.run(processes(program), 60 * SLOW)
    lines = [l.split() for l in out.splitlines() if l.startswith('P Uid')]
    check(name + ': every process runs as the user', lines and all(l[2] == '1000' for l in lines), out)
    check(name + ': no --no-sandbox', '--no-sandbox' not in out, out)
    mine = re.findall(r'user:\[\d+\]', vm.run('readlink /proc/self/ns/user'))
    renderers = [l for l in out.splitlines() if '--type=renderer' in l]
    check(name + ': renderers are sandboxed (seccomp, a user namespace of their own)',
          renderers and mine and all(re.search(r'Seccomp:\s+2\s', l) and mine[-1] not in l for l in renderers), out)


def from_menu(words, wait):
    key('meta_l', wait=1 * SLOW)
    type_text(words, 1)
    key('ret', wait=wait)


def in_terminal(command, wait):
    from_menu('terminal', 4 * SLOW)
    type_text(command + '\nexit\n', wait)


def shows_page(name):
    shot = screen(name)
    check(name + ': the page is on the screen', shot[2].count(bytes((220, 20, 30))) > 20000)


def chromium():
    web = WORK + '/web'
    os.makedirs(web)
    with open(web + '/page.html', 'wb') as f:
        f.write(PAGE)
    with open(web + '/hello.zip', 'wb') as f:
        f.write(b'unduhan-berhasil\n')
    os.symlink(BUNDLE, web + '/chromium.tar.gz')
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), functools.partial(Site, directory=web))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    host = 'http://10.0.2.2:%d' % server.server_port
    # A network printer that prints nothing: the guest reaches it through the host's loopback.
    printer = Printer()

    heard = WORK + '/heard.wav'
    vm = machine(INITRD, 'console=tty0 console=ttyS0', [
        '-m', '4G', '-cpu', 'max',
        '-audiodev', 'wav,id=snd,path=' + heard, '-device', 'intel-hda', '-device', 'hda-output,audiodev=snd'])
    try:
        booted = vm.term.read(90, until=r'# ', idle=6)
        check('the system boots', '# ' in booted, booted)
        vm.send('\r')
        vm.run('adduser --admin budi')
        vm.send('passwd budi\r', until=r'New password')
        vm.send('rahasia123\r', until=r'Retype')
        vm.send('rahasia123\r')
        vm.send('desk --boot 2>/tmp/desk.log &\r')
        until(vm, 'ls /run/desk', 'modes', 60)
        time.sleep(3)
        key('tab')
        type_text('rahasia123\n', 4)
        expect(vm, 'login opens a session', 'ls /run/user/1000', 'desk.sock')
        home = '/data/home/budi'
        vm.run('print add fake ipp://10.0.2.2:%d/ipp/print && print default fake' % printer.port)
        key('meta_l', wait=1 * SLOW)
        screen('menu-without')
        key('esc')
        # Downloads made by root, as `sudo mkdir` or an installer does: nobody chowns it here, and
        # the first launch of a browser has to make it the user's or it cannot save into it.
        vm.run('mkdir -p %s/Downloads && wget -q -O %s/Downloads/moorust-chromium.tar.gz %s/chromium.tar.gz' % (home, home, host), 600)

        # Both add-ons installed with Software; it is the first window, at (60, 60).
        from_menu('software', 8 * SLOW)
        type_text('rahasia123', 1 * SLOW)
        screen('software')
        click(656, 93, 2)                  # Chromium: Install
        out = until(vm, 'cat /data/chromium/moorust-version', 'deb', 600)
        check('Software installs Chromium from Downloads', 'deb' in out, out + vm.run('tail /tmp/desk.log'))
        time.sleep(10 * SLOW)
        click(656, 137, 3 * SLOW)          # Google Chrome: Install shows the terms first
        screen('software-terms')
        out = vm.run('ls /data/google-chrome /data/.addon-new 2>/dev/null | wc -l')
        check('nothing of Chrome is fetched before the second click', out.split()[:1] == ['0'], out)
        click(656, 137, 2)
        out = until(vm, 'cat /data/google-chrome/version 2>/dev/null', '.0.', 1200)
        check('Software installs Google Chrome from Google', out[:1].isdigit(), out)
        time.sleep(10 * SLOW)
        screen('software-installed')
        key('alt-f4', wait=2 * SLOW)
        vm.run('rm %s/Downloads/moorust-chromium.tar.gz' % home)
        out = vm.run('ls -A /data')
        check('no staging is left behind', '.addon-new' not in out, out)
        key('meta_l', wait=1 * SLOW)
        screen('menu-with')
        key('esc')

        from_menu('chromium', 25 * SLOW)
        screen('first-start')
        out = vm.run(processes('/usr/lib/chromium/chromium'), 60 * SLOW)
        check('the menu starts Chromium', 'P Uid' in out, vm.run('tail -40 /tmp/desk.log'))
        # A second start hands the address to the running one.
        in_terminal('desk chromium %s/page.html' % host, 8 * SLOW)
        check('desk chromium URL loads the page', reported('visits=1'), vm.run('tail -40 /tmp/desk.log'))
        time.sleep(3 * SLOW)
        shows_page('page')
        type_text('halo', 3 * SLOW)
        check('typing reaches the page', reported('typed=halo', 20), str(reports))
        sandboxed(vm, 'Chromium', '/usr/lib/chromium/chromium')

        key('f2', wait=1)
        check('the page may start sound', reported('audio=started', 20), str(reports))
        time.sleep(5 * SLOW)
        # Downloads: an archive opened by address goes to the user's folder.
        vm.run('echo unduhan-berhasil > /run/chromium/1000/hello.zip && chown 1000:1000 /run/chromium/1000/hello.zip')
        key('ctrl-l', wait=0.5 * SLOW)
        # From a file, not the test's web server: Chromium makes an HTTP download wait for a click
        # on Keep in its own bubble ("Unconfirmed ... .crdownload"), which says nothing about us.
        type_text('file:///tmp/hello.zip\n', 6 * SLOW)
        expect(vm, 'download into the user folder', 'cat %s/Downloads/hello.zip' % home, 'unduhan-berhasil', 60 * SLOW)
        out = vm.run('ls -ldn %s/Downloads' % home)
        check('the first launch made Downloads the user\'s', ' 1000 ' in out, out)
        screen('download')
        # Printing: the browser's print dialog finds the printer saved with `print add`
        # through the CUPS server MooRust offers it, and the PDF reaches the printer.
        key('ctrl-p', wait=20 * SLOW)
        screen('print-preview')
        key('ret', wait=15 * SLOW)
        end = time.time() + 60 * SLOW
        while not printer.jobs and time.time() < end:
            time.sleep(1)
        check('Chromium prints to the saved printer', printer.jobs and printer.jobs[0][2].startswith(b'%PDF'),
              str(printer.requests) + vm.run('tail -20 /tmp/desk.log'))
        # The window's own menu is an xdg popup.
        key('alt-f', wait=3 * SLOW)
        screen('popup')
        key('esc')
        key('ctrl-shift-w', wait=6 * SLOW)  # close the window, and with it Chromium
        out = vm.run(processes('/usr/lib/chromium/chromium'), 60 * SLOW)
        check('closing the window ends Chromium', 'P Uid' not in out, out)
        in_terminal('desk chromium %s/page.html' % host, 25 * SLOW)
        check('the profile persists', reported('visits=2'), str(reports))
        key('ctrl-l', wait=0.5 * SLOW)
        type_text('chrome://sandbox\n', 8 * SLOW)
        screen('sandbox')
        key('ctrl-shift-w', wait=6 * SLOW)

        from_menu('google chrome', 40 * SLOW)
        screen('chrome-first-start')
        in_terminal('desk chrome %s/page.html' % host, 10 * SLOW)
        check('Google Chrome loads the page', reported('visits=1', times=2), str(reports) + vm.run('tail -40 /tmp/desk.log'))
        time.sleep(3 * SLOW)
        shows_page('chrome-page')
        sandboxed(vm, 'Google Chrome', '/opt/google/chrome/chrome')
        key('ctrl-l', wait=0.5 * SLOW)
        type_text('chrome://version\n', 8 * SLOW)
        screen('chrome-version')
        key('ctrl-shift-w', wait=6 * SLOW)
        out = vm.run('cat /tmp/desk.log')
        print(out[-3000:])
        check('the desktop did not panic', 'panic' not in out, out)
        vm.poweroff()
    finally:
        vm.kill()
        server.shutdown()
        printer.close()
    check('its tone reaches the sound card', heard_tone(heard, 1000))


if __name__ == '__main__':
    try:
        chromium()
    finally:
        shutil.rmtree(WORK, ignore_errors=True)
    finish()
