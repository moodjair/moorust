#!/usr/bin/env python3
"""The browser's sound and microphone with Bluetooth earbuds in QEMU: Chromium from
build/moorust-chromium.tar.gz on the desktop, with `bt audio-test` standing in for the
earbuds and their microphone, which hears 1 kHz (there is no Bluetooth radio in a VM).
Checks the way through the loopback card both ways, and that sound and microphone move to
the sound card when the earbuds go.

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
let stream, timer
onkeydown = e => {
  if (e.key == 'F2') {
    const audio = new AudioContext()
    const o = audio.createOscillator()
    o.frequency.value = 1000
    o.connect(audio.destination)
    o.start()
    o.stop(audio.currentTime + 7200)
    tell('audio', 'started')
  }
  if (e.key == 'F4') navigator.mediaDevices.getUserMedia({audio: {echoCancellation: false, noiseSuppression: false, autoGainControl: false}}).then(s => {
    // Tell the strongest frequency the microphone hears, every few seconds.
    const c = new AudioContext(), a = c.createAnalyser()
    a.fftSize = 8192
    c.createMediaStreamSource(s).connect(a)
    const data = new Float32Array(a.frequencyBinCount)
    stream = s
    timer = setInterval(() => {
      a.getFloatFrequencyData(data)
      let best = 0
      data.forEach((v, i) => { if (v > data[best]) best = i })
      tell('mic', data[best] > -60 ? Math.round(best * c.sampleRate / a.fftSize / 100) * 100 : 'silent')
    }, 3000)
  }, err => tell('mic', err.name))
  if (e.key == 'F8') {
    clearInterval(timer)
    stream.getTracks().forEach(t => t.stop())
    tell('mic', 'stopped')
  }
}
</script>'''


def size(vm, path):
    found = re.search(r'(\d+)\s+' + path, vm.run('wc -c ' + path))
    return int(found.group(1)) if found else 0


def grows(vm, path):
    """Whether sound is still being written to a file."""
    before = size(vm, path)
    time.sleep(3 * SLOW)
    return size(vm, path) - before > 4000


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
        '-audiodev', 'wav,id=snd,path=' + heard, '-device', 'intel-hda', '-device', 'hda-duplex,audiodev=snd'])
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
        # The page may use the microphone, though it is not served over HTTPS.
        vm.run('mkdir -p /data/chromium/etc/chromium/policies/managed && printf \'{"AudioCaptureAllowedUrls":["%s"],"OverrideSecurityRestrictionsOnInsecureOrigin":["%s"]}\' > /data/chromium/etc/chromium/policies/managed/test.json' % (host, host))
        # The stand-in earbuds: there for a while, then browsers are served on.
        vm.run('bt audio-test /tmp/buds.sbc %d %d > /tmp/at.log 2>&1 &' % (220 * SLOW, 150 * SLOW))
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
        key('f2', wait=6 * SLOW)
        check('the page may start sound', reported('audio=started', 20), str(reports))
        out = vm.run('cat "/proc/asound/Loopback/cable#0"')
        check('the browser plays into the loopback card', 'running: ' in out, out + vm.run('tail -30 /tmp/desk.log'))
        check('and its sound reaches the earbuds', grows(vm, '/tmp/buds.sbc'), vm.run('cat /tmp/at.log'))
        key('f4', wait=2 * SLOW)
        check('the page records the headset microphone', reported('mic=1000', 40), str(reports) + vm.run('cat /tmp/at.log; tail -30 /tmp/desk.log'))
        check('its sound goes over the voice link meanwhile', grows(vm, '/tmp/buds.sbc.voice') and not grows(vm, '/tmp/buds.sbc'), vm.run('cat /tmp/at.log'))
        key('f8', wait=8 * SLOW)
        check('the recording ends and the music link is back', reported('mic=stopped', 20) and grows(vm, '/tmp/buds.sbc'), vm.run('cat /tmp/at.log'))
        out = until(vm, 'ls /run/bluetooth.route 2>/dev/null | wc -l', '0', 200 * SLOW)
        check('the earbuds go', out.strip().endswith('0'), out)
        # The card of the VM starts muted.
        vm.run('sound volume 60')
        # The card's input in the VM is silent, but the recording must run.
        reports.clear()
        key('f4', wait=2 * SLOW)
        check('then the page records from the sound card', reported('mic=silent', 40 * SLOW), str(reports) + vm.run('tail -30 /tmp/desk.log'))
        time.sleep(5)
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
