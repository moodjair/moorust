#!/usr/bin/env python3
"""Boot the built image in QEMU and check it. Needs build/bzImage and the initramfs.

Usage: qemu.py [group ...]    (default: every group)
"""
import os
import shutil
import subprocess
import sys
import tempfile
import time

from common import ROOT, check, finish
from vm import VM, free_port, initrd_with, user_nic

WORK = tempfile.mkdtemp(prefix='moorust-qemu-')


def ssh_run(port, command, key=None, password=None):
    args = ['ssh', '-p', str(port), '-o', 'StrictHostKeyChecking=no',
            '-o', 'UserKnownHostsFile=/dev/null', '-o', 'LogLevel=ERROR', '-o', 'ConnectTimeout=20',
            '-F', '/dev/null', '-o', 'IdentityAgent=none', '-o', 'NumberOfPasswordPrompts=1']
    env = dict(os.environ)
    if key:
        args += ['-i', key, '-o', 'IdentitiesOnly=yes', '-o', 'PasswordAuthentication=no']
    else:
        askpass = WORK + '/askpass'
        with open(askpass, 'w') as f:
            f.write('#!/bin/sh\nprintf "%s\\n" "$MOO_PASSWORD"\n')
        os.chmod(askpass, 0o700)
        env.update(SSH_ASKPASS=askpass, SSH_ASKPASS_REQUIRE='force', MOO_PASSWORD=password)
        args += ['-o', 'PubkeyAuthentication=no']
    return subprocess.run(args + ['root@127.0.0.1', command], env=env, capture_output=True,
                          text=True, timeout=90, stdin=subprocess.DEVNULL)


def basic():
    """Boot, applications, network, SSH and shutdown."""
    key = WORK + '/id'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', key], check=True)
    with open(key + '.pub', 'rb') as f:
        initrd = initrd_with(WORK, {'etc/ssh/authorized_keys': f.read()})
    port = free_port()
    vm = VM(nics=user_nic(ssh_port=port), initrd=initrd)
    try:
        if not check('boots to a shell', vm.wait_boot(), vm.log):
            return
        out = vm.run('ifconfig eth0')
        check('DHCP gave eth0 an address', 'inet 10.0.2.15' in out, out)
        out = vm.run('ping -c 2 -i 0.2 10.0.2.2')
        check('ping', '2 received' in out, out)
        vm.send('ping 10.0.2.2\r', 3.5, None)
        out = vm.send('\x03')
        check('Ctrl+C ends ping with statistics', 'ping statistics' in out, out)

        out = vm.keys('mc /etc\r', 3)
        check('mc opens', 'Modify time' in out)
        vm.send('\x1b0')
        out = vm.keys('top\r', 3)
        check('top opens', 'Load average' in out)
        vm.send('q')
        vm.keys('nano /tmp/z.sh\r', 3)
        vm.keys('echo "isi" # catatan', 1)
        vm.keys('\x0f', 1)
        vm.keys('\r', 1)
        vm.send('\x18')
        out = vm.run('cat /tmp/z.sh')
        check('nano saves a file', 'echo "isi" # catatan' in out, out)

        r = ssh_run(port, 'uname -s', key=key)
        check('SSH with an authorised key', r.stdout.strip() == 'Linux', r.stderr)
        r = ssh_run(port, 'true', password='moorust')
        check('the old default password is rejected', r.returncode != 0)
        vm.send('passwd\r', 10, r'password for root: ')
        vm.send('uji-sandi-123\r', 10, r'Retype new password: ')
        out = vm.send('uji-sandi-123\r', 60)
        check('passwd sets a password', 'password updated' in out, out)
        out = vm.run('ls -l /etc/ssh/password /etc/ssh/ssh_host_ed25519_key')
        check('secrets are readable by root only', out.count('-rw-------') == 2, out)
        r = ssh_run(port, 'echo masuk', password='uji-sandi-123')
        check('SSH with the new password', r.stdout.strip() == 'masuk', r.stderr)
        r = ssh_run(port, 'true', password='uji-sandi-124')
        check('a wrong password is rejected', r.returncode != 0)
        vm.run('passwd -d')
        r = ssh_run(port, 'true', password='uji-sandi-123')
        check('passwd -d turns password login off', r.returncode != 0)

        out = vm.run('dmesg | grep -ciE "kernel panic|segfault|oops"')
        check('no kernel errors', out == '0', out)
        check('poweroff', vm.poweroff())
    finally:
        vm.kill()


def storage():
    """/etc and /root survive a reboot when a MOOPERSIST disk is attached."""
    disk = WORK + '/persist.img'
    subprocess.run([ROOT + '/scripts/make-disk.sh', disk, '64M'], check=True, capture_output=True)
    drive = ['-drive', 'file=%s,format=raw,if=virtio' % disk]
    vm = VM(extra=drive)
    try:
        if not check('boots with a disk', vm.wait_boot(), vm.log):
            return
        check('disk is detected', 'keeps /etc and /root' in vm.log, vm.log)
        out = vm.run('cat /proc/mounts')
        check('overlays on /etc and /root', 'overlay /etc ' in out and 'overlay /root ' in out, out)
        vm.run('echo catatan-tetap > /root/note; echo buang > /root/gone; echo kotak-saya > /etc/hostname')
        vm.run('netctl set-ip eth0 10.0.2.77/24 10.0.2.2; netctl set-dns 10.0.2.3')
        vm.run('rm /root/gone')
        key = vm.run('sha256sum /etc/ssh/ssh_host_ed25519_key')
        check('poweroff', vm.poweroff())
    finally:
        vm.kill()
    fsck = subprocess.run(['/usr/sbin/e2fsck', '-fn', disk], capture_output=True, text=True)
    check('filesystem is clean after poweroff', fsck.returncode == 0, fsck.stdout + fsck.stderr)

    vm = VM(extra=drive)
    try:
        if not check('boots again', vm.wait_boot(), vm.log):
            return
        check('file survives', vm.run('cat /root/note') == 'catatan-tetap')
        check('deleted file stays deleted', 'gone' not in vm.run('ls /root'))
        check('hostname survives', vm.run('hostname') == 'kotak-saya')
        out = vm.run('ifconfig eth0')
        check('static address is applied at boot', 'inet 10.0.2.77' in out, out)
        check('SSH host key is unchanged', vm.run('sha256sum /etc/ssh/ssh_host_ed25519_key') == key)
        vm.send('reboot\r', 60, r'Restarting system')
        check('reboot', vm.term.exited(30))
    finally:
        vm.kill()


GROUPS = {'basic': basic, 'storage': storage}

if __name__ == '__main__':
    try:
        for name in sys.argv[1:] or GROUPS:
            print(name, flush=True)
            GROUPS[name]()
    finally:
        shutil.rmtree(WORK, ignore_errors=True)
    finish()
