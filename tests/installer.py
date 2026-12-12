#!/usr/bin/env python3
"""The guided installer of the live desktop, in QEMU, onto a blank disk.

Needs build/moorust-cli-VERSION-vm.iso (the install source, found by its signature) and the
desktop initramfs: EDITION=gui ./scripts/make-iso.sh. INSTALL_SHOTS=DIR keeps screenshots.
Drives the real window with the keyboard and mouse; the disk is a sparse file in WORK.
"""
import os
import shutil
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import desktop as d
from common import ROOT, check, finish, iso_path
from vm import VM

KERNEL = ROOT + '/build/bzImage'
INITRD = ROOT + '/build/initramfs-gui.cpio.gz'
SHOTS = os.environ.get('INSTALL_SHOTS', d.WORK)


def shot(name):
    """Keep a screenshot as PNG and return it as (width, height, rgb)."""
    s = d.screen(name)
    return s


def machine(extra, boot_disk=False):
    args = ['-vga', 'std', '-display', 'none', '-monitor', 'unix:%s,server,nowait' % d.SOCKET, '-m', '3G', '-smp', '2']
    if boot_disk:
        return VM(nics=[], extra=extra, boot=args)
    return VM(nics=[], extra=extra, boot=['-kernel', KERNEL, '-initrd', INITRD, '-append', 'console=tty0 console=ttyS0 panic=10'] + args)


def installer():
    iso = iso_path('virt')
    if not (os.path.exists(iso) and os.path.exists(INITRD)):
        check('the ISO and the desktop image are built', False, iso + ' ' + INITRD)
        return
    disk = d.WORK + '/blank.img'
    with open(disk, 'wb') as f:
        f.truncate(8 << 30)
    drives = ['-cdrom', iso, '-drive', 'file=%s,format=raw,if=virtio' % disk]
    vm = machine(drives)
    try:
        vm.term.read(90, until=r'# ', idle=6)
        vm.send('\r')
        vm.send('desk --boot 2>/tmp/desk.log &\r')
        d.until(vm, 'ls /run/desk', 'modes', 60)
        time.sleep(6)
        out = vm.run('ls /run/user')
        check('the live desktop is up as root', 'desk' in vm.run('ls /run/desk') and out != '', out)
        vm.run('desk open install')
        time.sleep(5)
        first = shot('installer-1')
        # Calibrate from the picture: the window's first row of the disk list.
        print('  screenshot 1 at', first[0], first[1])
        return vm, first
    finally:
        pass


if __name__ == '__main__':
    result = None
    try:
        result = installer()
    finally:
        if result:
            result[0].kill()
    finish()
