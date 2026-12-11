#!/usr/bin/env python3
"""The browser's sound and Bluetooth earbuds in QEMU: Chromium from
build/moorust-chromium.tar.gz on the desktop, with `bt audio-test` standing in for the
earbuds (there is no Bluetooth radio in a VM). Checks the way through the loopback card,
and that the sound moves to the sound card when the earbuds go.

Needs build/lts (KERNEL_FLAVOR=lts EDITION=gui scripts/make-iso.sh) and
scripts/build-chromium.sh.
"""
import functools
import http.server
import os
import re
import shutil
import threading
import time

from chromium import BUNDLE, SLOW, Site, from_menu, in_terminal, reported, reports
from common import check, finish
from desktop import INITRD, WORK, heard_tone, key, machine, type_text, until

PAGE = b'''<!doctype html><meta charset=utf-8><title>Uji suara</title>
<body style="font:24px sans-serif">suara
<script>
const tell = (k, v) => fetch('/report?' + k + '=' + encodeURIComponent(v))
tell('page', 'loaded')
onkeydown = e => {
  if (e.key != 'F2') return
  const audio = new AudioContext()
  const o = audio.createOscillator()
  o.frequency.value = 1000
  o.connect(audio.destination)
  o.start()
  o.stop(audio.currentTime + 90)
  tell('audio', 'started')
}
</script>'''


def size(vm, path):
    found = re.search(r'(\d+)\s+' + path, vm.run('wc -c ' + path))
    return int(found.group(1)) if found else 0


def browser_audio():
    web = WORK + '/web'
    os.makedirs(web)
    with open(web + '/page.html', 'wb') as f:
        f.write(PAGE)
    os.symlink(BUNDLE, web + '/chromium.tar.gz')
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), functools.partial(Site, directory=web))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    host = 'http://10.0.2.2:%d' % server.server_port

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
        vm.run('wget -q -O /tmp/c.tar.gz %s/chromium.tar.gz && tar -xzf /tmp/c.tar.gz -C /data && rm /tmp/c.tar.gz' % host, 900)
        check('the bundle is unpacked', 'deb' in vm.run('cat /data/chromium/moorust-version'))
        # The stand-in earbuds: there for 100 seconds, then browsers are served on.
        vm.run('bt audio-test /tmp/buds.sbc %d %d > /tmp/at.log 2>&1 &' % (100 * SLOW, 120 * SLOW))
        out = until(vm, 'cat /run/bluetooth.bridge /run/bluetooth.route', 'audio-test', 30)
        check('the loopback card is ready', 'audio-test' in out, out + vm.run('cat /tmp/at.log'))
        vm.send('desk --boot 2>/tmp/desk.log &\r')
        until(vm, 'ls /run/desk', 'modes', 60)
        time.sleep(3)
        key('tab')
        type_text('rahasia123\n', 4)
        from_menu('chromium', 25 * SLOW)
        in_terminal('desk chromium %s/page.html' % host, 10 * SLOW)
        check('the page loads', reported('page=loaded'), vm.run('tail -30 /tmp/desk.log'))
        before = size(vm, '/tmp/buds.sbc')
        key('f2', wait=6 * SLOW)
        check('the page may start sound', reported('audio=started', 20), str(reports))
        out = vm.run('cat /proc/asound/Loopback/pcm0p/sub0/status')
        check('the browser plays into the loopback card', 'RUNNING' in out, out + vm.run('tail -30 /tmp/desk.log'))
        grown = size(vm, '/tmp/buds.sbc') - before
        check('and its sound reaches the earbuds', grown > 60000, '%d bytes' % grown)
        out = until(vm, 'ls /run/bluetooth.route 2>/dev/null | wc -l', '\n0', 150 * SLOW)
        check('the earbuds go', '\n0' in out, out)
        time.sleep(10)
        vm.run('echo; cat /tmp/at.log')
        vm.poweroff()
    finally:
        vm.kill()
        server.shutdown()
    check('then the tone comes out of the sound card', heard_tone(heard, 1000))


if __name__ == '__main__':
    try:
        browser_audio()
    finally:
        shutil.rmtree(WORK, ignore_errors=True)
    finish()
