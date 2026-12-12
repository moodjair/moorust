#!/usr/bin/env python3
"""Boot the built image in QEMU and check it. Needs build/bzImage and the initramfs.

Usage: qemu.py [group ...]    (default: every group)
"""
import atexit
import functools
import hashlib
import http.server
import io
import json
import os
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.request

from common import ANSI, ROOT, check, finish, iso_path
from vm import VM, free_port, initrd_with, user_nic
import wifi

# On disk, not /tmp: that is often held in RAM, and an installed test disk takes gigabytes.
os.makedirs(ROOT + '/build', exist_ok=True)
WORK = tempfile.mkdtemp(prefix='qemu-test-', dir=ROOT + '/build')
atexit.register(shutil.rmtree, WORK, ignore_errors=True)
# `kill` and `timeout` must also clean up.
signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))


def ssh_run(port, command, key=None, password=None, data=None):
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
    feed = {'stdin': subprocess.DEVNULL} if data is None else {'input': data}
    r = subprocess.run(args + ['root@127.0.0.1', command], env=env, capture_output=True,
                       timeout=90, **feed)
    r.stdout = r.stdout.decode(errors='replace')
    r.stderr = r.stderr.decode(errors='replace')
    return r


def copy_tool(tool, port, key, *args, data=None):
    """Run the host's OpenSSH scp or sftp against the VM's sshd with our test key."""
    port_flag = '-P'
    opts = [port_flag, str(port), '-o', 'StrictHostKeyChecking=no', '-o', 'UserKnownHostsFile=/dev/null',
            '-o', 'LogLevel=ERROR', '-o', 'ConnectTimeout=20', '-F', '/dev/null', '-o', 'IdentityAgent=none',
            '-i', key, '-o', 'IdentitiesOnly=yes', '-o', 'PasswordAuthentication=no']
    feed = {'stdin': subprocess.DEVNULL} if data is None else {'input': data}
    return subprocess.run([tool] + opts + list(args), capture_output=True, text=True, timeout=120, **feed)


def file_copies(port, key):
    """scp (SFTP and legacy -O), sftp -b and the transfer log, with the host's OpenSSH."""
    blob = WORK + '/blob.bin'
    with open(blob, 'wb') as f:
        f.write(os.urandom(5 << 20))
    digest = hashlib.sha256(open(blob, 'rb').read()).hexdigest()
    tree = WORK + '/tree'
    os.makedirs(tree + '/deep', exist_ok=True)
    with open(tree + '/deep/note.txt', 'w') as f:
        f.write('isi catatan\n')
    r = copy_tool('scp', port, key, blob, 'root@127.0.0.1:/root/blob-sftp')
    out = ssh_run(port, 'sha256sum /root/blob-sftp', key=key).stdout
    check('scp (SFTP mode) uploads a file intact', r.returncode == 0 and digest in out, r.stderr + out)
    r = copy_tool('scp', port, key, '-O', blob, 'root@127.0.0.1:/root/blob-legacy')
    out = ssh_run(port, 'sha256sum /root/blob-legacy', key=key).stdout
    check('scp -O (legacy protocol) uploads a file intact', r.returncode == 0 and digest in out, r.stderr + out)
    back = WORK + '/back.bin'
    for legacy in (False, True):
        r = copy_tool('scp', port, key, *(['-O'] if legacy else []), 'root@127.0.0.1:/root/blob-sftp', back)
        ok = r.returncode == 0 and hashlib.sha256(open(back, 'rb').read()).hexdigest() == digest
        check('scp%s downloads a file intact' % (' -O' if legacy else ''), ok, r.stderr)
        os.remove(back)
    for legacy in (False, True):
        name = 'tree-legacy' if legacy else 'tree-sftp'
        r = copy_tool('scp', port, key, *(['-O'] if legacy else []), '-r', tree, 'root@127.0.0.1:/root/' + name)
        out = ssh_run(port, 'cat /root/%s/deep/note.txt' % name, key=key).stdout
        check('scp%s -r copies a directory' % (' -O' if legacy else ''), 'isi catatan' in out, r.stderr + out)
    batch = 'mkdir /root/sf\ncd /root/sf\nput %s b.bin\nrename b.bin c.bin\nls -l\nget c.bin %s\nrm c.bin\ncd ..\nrmdir sf\n' % (blob, back)
    r = copy_tool('sftp', port, key, '-b', '-', 'root@127.0.0.1', data=batch)
    ok = r.returncode == 0 and 'c.bin' in r.stdout and os.path.exists(back) and \
        hashlib.sha256(open(back, 'rb').read()).hexdigest() == digest
    check('sftp -b: mkdir, put, rename, ls, get, rm, rmdir', ok, r.stdout + r.stderr)
    out = vm_log = ssh_run(port, 'cat /var/log/sshd.log', key=key).stdout
    check('transfers are logged', 'sftp session for "root"' in out and 'open write "/root/sf/b.bin"' in out
          and 'rename "/root/sf/b.bin" -> "/root/sf/c.bin"' in out and 'scp -t' in out, vm_log[-3000:])
    # Copies made inside MooRust with its own scp and sftp clients, to itself.
    out = ssh_run(port, 'cd /tmp && MOORUST_SSH_ACCEPT_NEW=1 scp -i /root/.ssh/k /root/blob-sftp root@127.0.0.1:/tmp/own'
                  ' && scp -i /root/.ssh/k root@127.0.0.1:/tmp/own /tmp/own2 && sha256sum /tmp/own2', key=key)
    check("MooRust's own scp copies both ways", digest in out.stdout, out.stdout + out.stderr)
    out = ssh_run(port, 'printf "cd /tmp\\nls\\nmkdir sd\\nrmdir sd\\n" | sftp -i /root/.ssh/k root@127.0.0.1', key=key)
    check("MooRust's own sftp lists and makes directories", 'own2' in out.stdout, out.stdout + out.stderr)


def basic():
    """Boot, applications, network, SSH and shutdown."""
    key = WORK + '/id'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', key], check=True)
    with open(key + '.pub', 'rb') as f:
        initrd = initrd_with(WORK, {'etc/ssh/authorized_keys': f.read()})
    port = free_port()
    # A small labelled disk for lsblk/blkid (any label but MOOPERSIST is left alone at boot).
    disk = WORK + '/blk.img'
    with open(disk, 'wb') as f:
        f.truncate(8 << 20)
    subprocess.run(['/usr/sbin/mkfs.ext4', '-q', '-F', '-L', 'UJIBLK', disk], check=True)
    vm = VM(nics=user_nic(ssh_port=port), initrd=initrd,
            extra=['-drive', 'file=%s,format=raw,if=virtio' % disk])
    try:
        if not check('boots to a shell', vm.wait_boot(), vm.log):
            return
        out = vm.run('lsblk')
        check('lsblk shows the disk', 'vda' in out and 'disk' in out and '8M' in out, out)
        out = vm.run('blkid /dev/vda')
        check('blkid reads the label', 'LABEL="UJIBLK"' in out and 'TYPE="ext4"' in out, out)
        out = vm.run('lspci')
        check('lspci lists devices', 'Host bridge' in out and 'Red Hat' in out, out)
        out = vm.run('help awk')
        check('help pages', 'usage: awk' in out, out)
        out = vm.run('who; last')
        check('who and last show the console login', 'ttyS0' in out and 'still logged in' in out, out)
        raw = vm.keys('\r', 1.5)
        check('the prompt is coloured', '\x1b[1;32mroot@' in raw and '\x1b[1;34m' in raw, repr(raw))
        check('the login introduction is shown',
              'Selamat datang' in vm.log and 'Perintah yang sering dipakai' in vm.log, vm.log[-2000:])
        out = vm.run('ll /etc/motd; alias la')
        check('ll and la exist', '/etc/motd' in out and 'ls -A' in out, out)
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
        vm.keys('vi /tmp/v.conf\r', 3)
        vm.keys('ihalo = vi', 1)
        vm.keys('\x1b', 1)
        vm.keys('yyp', 1)
        vm.send(':wq\r')
        out = vm.run('cat /tmp/v.conf')
        check('vi saves a file', out.count('halo = vi') == 2, out)

        out = vm.run('mkdir -p /tmp/ar/d/s && echo satu > /tmp/ar/d/a.txt && seq 1 500 > /tmp/ar/d/s/n && '
                     'cd /tmp/ar && zip -rq t.zip d && mkdir u && unzip -q t.zip -d u && '
                     'diff -r d u/d && unzip -l t.zip; echo rc=$?; cd /')
        check('zip and unzip round trip', 'rc=0' in out and '4 files' in out, out)
        out = vm.run('cd /tmp/ar && tar -cJf t.tar.xz d && cp t.tar.xz t.bin && mkdir x && tar -xf t.bin -C x && '
                     'diff -r d x/d && xz -t t.tar.xz && bzip2 -k d/s/n && bzcat d/s/n.bz2 | wc -l; echo rc=$?; cd /')
        check('tar -xf of an xz archive, bzip2', 'rc=0' in out and '500' in out, out)

        r = ssh_run(port, 'uname -s', key=key)
        check('SSH with an authorised key', r.stdout.strip() == 'Linux', r.stderr)
        # A key for MooRust's own clients to log in to itself.
        vm.run('mkdir -p /root/.ssh; ssh-keygen /root/.ssh/k > /dev/null; cat /root/.ssh/k.pub >> /etc/ssh/authorized_keys')
        file_copies(port, key)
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
        out = vm.run('cat /var/log/sshd.log')
        check('logins are recorded', 'accepted publickey' in out and 'rejected password' in out, out)
        out = vm.send('exit\r', 15, r'Password for root: ')
        check('the console asks for the password', 'Password for root' in out, out)
        out = vm.send('salah-sandi\r', 20, r'Password for root: ')
        check('a wrong console password is refused', 'Login incorrect' in out, out)
        vm.send('\x03', 2, None)
        out = vm.send('uji-sandi-123\r', 60)
        check('the right password opens the shell (Ctrl+C did not)', out.rstrip().endswith('#'), out)
        out = vm.run('last')
        check('last records the logout of the first shell', '(00:' in out and 'still logged in' in out, out)
        vm.run('passwd -d')
        r = ssh_run(port, 'true', password='uji-sandi-123')
        check('passwd -d turns password login off', r.returncode != 0)

        # Script commands that shell scripts (and coding agents) expect.
        out = vm.run("printf 'a 1\\nb 2\\n' | awk '{s+=$2} END{print s}'")
        check('awk sums a column', out == '3', out)
        out = vm.run("echo root:x:0 | awk -F: '{printf \"%s=%d\\n\", $1, $3 + 5}'")
        check('awk -F and printf', out == 'root=5', out)
        out = vm.run('expr 6 \\* 7')
        check('expr multiplies', out == '42', out)
        out = vm.run("echo '2^10' | bc; echo 'scale=2; 10/3' | bc")
        check('bc', out.split() == ['1024', '3.33'], out)
        out = vm.run('timeout 1 sleep 5; echo rc=$?')
        check('timeout gives 124', out.endswith('rc=124'), out)
        out = vm.run('f=$(mktemp) && test -f "$f" && echo made; rm -f "$f"')
        check('mktemp makes a file', out == 'made', out)
        out = vm.run('file /bin/sh')
        check('file recognises ELF', 'ELF 64-bit' in out, out)
        out = vm.run('pgrep -x init')
        check('pgrep finds init', out.split() == ['1'], out)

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
        check('disk is detected', 'keeps /etc, /root, /data and /var/log' in vm.log, vm.log)
        out = vm.run('cat /proc/mounts')
        check('overlays on /etc and /root', 'overlay /etc ' in out and 'overlay /root ' in out, out)
        vm.run('echo catatan-tetap > /root/note; echo buang > /root/gone; echo kotak-saya > /etc/hostname')
        vm.run('netctl set-ip eth0 10.0.2.77/24 10.0.2.2; netctl set-dns 10.0.2.3')
        vm.run('rm /root/gone')
        vm.run('timezone Asia/Jakarta >/dev/null; printf "server 10.0.2.2:1234\\n" > /etc/ntp.conf')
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
        out = vm.run('cat /etc/TZ; cat /etc/ntp.conf; date +%Z')
        check('time zone and ntp.conf survive', 'Asia/Jakarta' in out and 'server 10.0.2.2:1234' in out and out.split()[-1] == 'WIB', out)
        out = vm.run('ifconfig eth0')
        check('static address is applied at boot', 'inet 10.0.2.77' in out, out)
        check('SSH host key is unchanged', vm.run('sha256sum /etc/ssh/ssh_host_ed25519_key') == key)
        vm.send('reboot\r', 60, r'Restarting system')
        check('reboot', vm.term.exited(30))
    finally:
        vm.kill()


OVMF = '/usr/share/OVMF/OVMF_CODE_4M.fd'


def monitor(path, *commands):
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(path)
        for c in commands:
            s.sendall((c + '\n').encode())
            time.sleep(0.15)


def serial_entry(vm, entry=1):
    """Pick a GRUB entry with the shell on the serial port: the second, or with 3 the one
    that also ignores the persistent disk."""
    seen = vm.term.read(90, until=r'serial console', idle=0.2)
    if 'serial console' not in ANSI.sub('', seen):
        return False
    for _ in range(entry):
        vm.keys('\x1b[B', 0.5)
    vm.keys('\r', 0.5)
    return vm.wait_boot()


def iso():
    """The ISO on emulated PC hardware: BIOS and UEFI, USB, NVMe, SATA, Intel NICs, screen."""
    image = os.environ.get('ISO', iso_path('lts'))
    if not os.path.exists(image):
        print('  skip  no %s (run scripts/make-iso.sh)' % os.path.basename(image))
        return
    disk = WORK + '/iso-persist.img'
    subprocess.run([ROOT + '/scripts/make-disk.sh', disk, '64M'], check=True, capture_output=True)
    drive = ['-drive', 'if=none,id=data,file=%s,format=raw' % disk]
    nic = ['-netdev', 'user,id=n0', '-device', 'e1000e,netdev=n0']

    # BIOS CD-ROM, default menu entry: shell on the screen, typed on the keyboard.
    mon = WORK + '/monitor'
    vm = VM(boot=['-cdrom', image, '-vga', 'std', '-monitor', 'unix:%s,server,nowait' % mon],
            nics=nic)
    try:
        time.sleep(float(os.environ.get('SCREEN_WAIT', '40')))
        keys = {' ': 'spc', '>': 'shift-dot', '/': 'slash', '-': 'minus', '$': 'shift-4',
                '\n': 'ret', '(': 'shift-9', ')': 'shift-0', 'S': 'shift-s', '1': '1'}
        line = 'echo screen-ok $(readlink /proc/self/fd/0) > /dev/ttyS0\n'
        monitor(mon, *['sendkey ' + keys.get(c, c) for c in line])
        out = ANSI.sub('', vm.term.read(20, until=r'screen-ok \S+', idle=1.0))
        check('BIOS: keyboard and shell work on the screen', 'screen-ok /dev/tty1' in out, out)
        if os.environ.get('SCREENSHOT'):
            monitor(mon, *['sendkey ' + keys.get(c, c) for c in 'mc /etc\n'])
            time.sleep(3)
            monitor(mon, 'screendump ' + os.environ['SCREENSHOT'])
            time.sleep(2)
    finally:
        vm.kill()

    hardware = [
        ('BIOS CD, SATA disk, e1000e', ['-cdrom', image],
         ['-device', 'ahci,id=ahci', '-device', 'ide-hd,drive=data,bus=ahci.0'], nic),
    ]
    if os.path.exists(OVMF):
        stick = ['-drive', 'if=pflash,format=raw,readonly=on,file=' + OVMF,
                 '-device', 'qemu-xhci', '-drive', 'if=none,id=stick,format=raw,readonly=on,file=' + image,
                 '-device', 'usb-storage,drive=stick,bootindex=0']
        hardware.append(('UEFI USB stick, NVMe disk, igb', stick,
                         ['-device', 'nvme,serial=moo,drive=data'],
                         ['-netdev', 'user,id=n0', '-device', 'igb,netdev=n0']))
    for number, (name, boot, extra, nics) in enumerate(hardware):
        vm = VM(boot=boot, extra=drive + extra, nics=nics)
        try:
            if not check(name + ': boots', serial_entry(vm), vm.term.screen()):
                continue
            out = vm.run('ifconfig eth0')
            check(name + ': network', 'inet 10.0.2.15' in out, out)
            if number:
                check(name + ': data written earlier is there', vm.run('cat /root/from-sata') == 'halo')
            else:
                vm.run('echo halo > /root/from-sata')
            check(name + ': persistent disk', 'overlay /root ' in vm.run('cat /proc/mounts'))
            check(name + ': poweroff', vm.poweroff())
        finally:
            vm.kill()


class Hello(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'halo-dari-internet\n')

    def log_message(self, *args):
        pass


def router():
    """One VM routes for another: DHCP, DNS, NAT, and a closed WAN side."""
    web = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Hello)
    threading.Thread(target=web.serve_forever, daemon=True).start()
    url = 'wget -qO- http://10.0.2.2:%d/' % web.server_address[1]
    disk = WORK + '/router.img'
    subprocess.run([ROOT + '/scripts/make-disk.sh', disk, '64M'], check=True, capture_output=True)
    drive = ['-drive', 'file=%s,format=raw,if=virtio' % disk]
    key = WORK + '/router-id'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', key], check=True)
    with open(key + '.pub', 'rb') as f:
        initrd = initrd_with(WORK + '/router', {'etc/ssh/authorized_keys': f.read()})
    ssh_port, lan_port = free_port(), free_port()

    def lan(mode, mac):
        return ['-netdev', 'socket,id=lan,%s=127.0.0.1:%d' % (mode, lan_port),
                '-device', 'virtio-net-pci,netdev=lan,mac=' + mac]

    gateway = VM(nics=user_nic(ssh_port=ssh_port) + lan('listen', '52:54:00:aa:00:01'),
                 initrd=initrd, extra=drive)
    client = None
    try:
        if not check('router boots', gateway.wait_boot(), gateway.log):
            return
        r = ssh_run(ssh_port, 'echo wan', key=key)
        check('before setup, SSH on the WAN side answers', r.stdout.strip() == 'wan', r.stderr)
        out = gateway.run('router setup eth0 eth1', 40)
        check('router setup', 'going out through eth0' in out, out)
        try:
            blocked = ssh_run(ssh_port, 'echo wan', key=key).returncode != 0
        except subprocess.TimeoutExpired:
            blocked = True
        check('firewall refuses new connections from WAN', blocked)
        check('the router itself still reaches out', gateway.run(url) == 'halo-dari-internet')
        gateway.send('passwd\r', 10, r'password for root: ')
        gateway.send('sandi-dari-lan\r', 10, r'Retype new password: ')
        gateway.send('sandi-dari-lan\r', 60)

        client = VM(nics=lan('connect', '52:54:00:bb:00:02'))
        if not check('client boots', client.wait_boot(), client.log):
            return
        out = client.run('ifconfig eth0; route -n; cat /etc/resolv.conf')
        check('client gets an address, gateway and DNS by DHCP',
              'inet 192.168.10.' in out and '192.168.10.1' in out.split('inet', 1)[-1], out)
        out = client.run('ping -c 2 -i 0.2 192.168.10.1')
        check('client reaches the router', '2 received' in out, out)
        out = client.run('nslookup localhost')
        check('DNS is forwarded', '127.0.0.1' in out.split('Address', 1)[-1], out)
        out = client.run(url)
        check('client reaches the internet through NAT', out == 'halo-dari-internet', out)
        out = gateway.run('router status')
        check('status lists the lease', 'state: running' in out and '52:54:00:bb:00:02' in out, out)

        out = client.run('MOORUST_SSH_ACCEPT_NEW=1 ssh -w sandi-dari-lan root@192.168.10.1 echo dari-lan', 60)
        check('SSH from the LAN side is allowed', 'dari-lan' in out.split('\n'), out)
        ping = 'ping -c 2 -i 0.2 -W 1 10.0.2.2'
        out = client.run(ping)
        check('client can ping beyond the router', '2 received' in out, out)

        gateway.run('router stop')
        out = client.run(ping)
        check('after router stop the client is cut off', ' 0 received' in out, out)
        out = gateway.run('router start; router status', 40)
        check('router start brings it back', 'state: running' in out, out)
        check('client works again', client.run(url) == 'halo-dari-internet')
        check('router poweroff', gateway.poweroff())
    finally:
        if client:
            client.kill()
        gateway.kill()

    gateway = VM(nics=user_nic(ssh_port=ssh_port) + lan('listen', '52:54:00:aa:00:01'),
                 initrd=initrd, extra=drive)
    try:
        # A password is stored on the disk now, so the console asks for it.
        gateway.term.read(180, until=r'\[sshd\] listening', idle=1.5)
        out = gateway.send('sandi-dari-lan\r', 60)
        if not check('router boots again, console login works', out.rstrip().endswith('#'), out):
            return
        out = gateway.run('router status; ifconfig eth1')
        check('router comes back by itself after reboot',
              'state: running' in out and 'inet 192.168.10.1' in out, out)
        try:
            blocked = ssh_run(ssh_port, 'echo wan', key=key).returncode != 0
        except subprocess.TimeoutExpired:
            blocked = True
        check('firewall is active after reboot', blocked)
        gateway.poweroff()
    finally:
        gateway.kill()
        web.shutdown()


class FakeNtp(threading.Thread):
    """Answers every SNTP request with one fixed moment (15 June 2031)."""

    def __init__(self):
        super().__init__(daemon=True)
        self.socket = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.socket.bind(('127.0.0.1', 0))
        self.port = self.socket.getsockname()[1]
        self.start()

    def run(self):
        stamp = struct.pack('>II', 1939291200 + 2208988800, 0)
        while True:
            request, client = self.socket.recvfrom(128)
            reply = bytes([0x24, 2, 0, 0]) + bytes(20) + request[40:48] + stamp + stamp
            self.socket.sendto(reply, client)


def server():
    """/data, the service manager, logs and time sync."""
    disk = WORK + '/server.img'
    subprocess.run([ROOT + '/scripts/make-disk.sh', disk, '128M'], check=True, capture_output=True)
    drive = ['-drive', 'file=%s,format=raw,if=virtio' % disk]
    ntp = FakeNtp()
    vm = VM(extra=drive)
    try:
        if not check('boots', vm.wait_boot(), vm.log):
            return
        out = vm.run('cat /proc/mounts')
        check('/data and /var/log are on the disk', ' /data ext4' in out and ' /var/log ext4' in out, out)
        # Swap: compressed in RAM by default, a swap file on the disk on request.
        out = vm.run('cat /proc/swaps')
        check('zram swap is active at boot', '/dev/zram0' in out, out + vm.log)
        out = vm.run('moorust swap')
        check('moorust swap shows zram and its compression',
              '/dev/zram0' in out and 'zram:' in out and 'settings: zram 50%' in out, out)
        out = vm.run('free')
        check('free shows the swap', re.search(r'Swap:\s+[1-9]', out) is not None, out)
        out = vm.run('cat /proc/sys/vm/swappiness')
        check('swappiness suits zram', out == '100', out)
        out = vm.run('moorust swap file 32M', 60)
        check('moorust swap file creates and uses a swap file', '/data/swapfile' in out, out)
        out = vm.run('cat /proc/swaps; ls -l /data/swapfile; cat /etc/moorust/swap.conf')
        check('the swap file is in use, root-only, below zram, and saved',
              re.search(r'/data/swapfile\s+file\s+\d+\s+\d+\s+10\b', out) is not None
              and '-rw-------' in out and 'file /data/swapfile 32M' in out, out)
        out = vm.run('moorust swap file 100G')
        check('a swap file that would fill the disk is refused', 'not enough room' in out, out)
        # The persistent disk's health, as found at boot and on demand.
        out = vm.run('cat /var/log/boot-fs.log; ls /run/moorust')
        check('boot records the filesystem state', 'no errors recorded' in out and 'fs-warning' not in out, out)
        out = vm.run('moorust fsck /dev/vda; echo status=$?')
        check('moorust fsck reads the superblock',
              'MOOPERSIST' in out and 'no errors recorded' in out and 'journal is in use' in out
              and 'status=0' in out, out)
        out = vm.run('moorust fsck')
        check('moorust fsck finds the persistent disk by itself', '/dev/vda' in out and 'MOOPERSIST' in out, out)
        # Out of memory: the kernel spares init, SSH and svcd, not ordinary programs.
        out = vm.run('cat /proc/1/oom_score_adj /proc/self/oom_score_adj')
        check('init is protected, the console shell is not', out.split() == ['-1000', '0'], out)
        procs = vm.run('ps')
        pids = {name: line.split()[0] for line in procs.splitlines() for name in ('sshd', 'svcd')
                if name in line and line.split()[0].isdigit()}
        out = vm.run('cat /proc/%s/oom_score_adj /proc/%s/oom_score_adj' % (pids.get('sshd', 0), pids.get('svcd', 0)))
        check('sshd and svcd are protected', out.split() == ['-900', '-900'], procs + out)
        vm.run('echo isi-data > /data/file')
        vm.run("printf 'echo mulai $GREETING\\nwhile true; do sleep 1; done\\n' > /data/app.sh")
        out = vm.run('service add app --env GREETING=halo -- sh /data/app.sh', 30)
        check('service add starts it', 'running' in out, out)
        out = vm.run('service logs app')
        check('output is logged, environment is passed', 'mulai halo' in out, out)
        out = vm.run('cat /proc/$(service list | grep app | grep -o "pid [0-9]*" | cut -d" " -f2)/oom_score_adj')
        check('services do not inherit svcd\'s OOM protection', out == '0', out)
        before = vm.run('service list | grep app')
        vm.run('kill -9 $(service list | grep app | grep -o "pid [0-9]*" | cut -d" " -f2); sleep 3')
        after = vm.run('service list | grep app')
        check('a killed service is restarted', 'running' in after and after != before, before + after)
        out = vm.run('service stop app; sleep 2; service list | grep app; ps | grep -c "[a]pp.sh"', 30)
        check('stop really stops it', 'stopped' in out and out.split()[-1] == '0', out)
        out = vm.run('service start app', 30)
        check('start again', 'running' in out, out)
        vm.run('service add once --restart never -- echo sekali-saja', 30)
        vm.run('sleep 3')
        out = vm.run('service logs once; service list | grep once')
        check('restart never runs once', out.count('sekali-saja') == 1 and 'finished' in out, out)
        # Timers.
        out = vm.run("service add tick --every 10s -- 'echo tik >> /data/tick'", 30)
        check('a timer waits for its time', 'waiting (next' in out, out)
        out = vm.run('sleep 25; wc -l < /data/tick; service list | grep tick', 60)
        check('every 10s runs it repeatedly', out.split()[0].isdigit() and int(out.split()[0]) >= 2 and 'last run ok' in out, out)
        vm.run('adduser budi', 30)
        out = vm.run("service add who --user budi --at 23:59 -- 'id -u > /tmp/who-timer; pwd >> /tmp/who-timer'", 30)
        out = vm.run('service start who; sleep 1; cat /tmp/who-timer', 30)
        check('start runs a timer now, as its user, in its home', '1000' in out and '/data/home/budi' in out, out)
        vm.run("service add menit --cron '*/15 * * * *' -- true", 30)
        out = vm.run('service timers')
        check('service timers lists schedules and runs',
              all(w in out for w in ('tick', 'every 10s', 'who', 'at 23:59', 'menit', 'cron */15')) and 'ok (' in out, out)
        out = vm.run("service add bad --cron '61 * * * *' -- true", 30)
        check('a bad schedule is refused', 'bad crontab field' in out and 'bad' not in vm.run('service list | cut -c1-20'), out)
        # Accounts other than root bring a login prompt at boot; this group wants the console.
        vm.run('service remove who; deluser budi; service remove menit; service disable tick', 30)
        out = vm.run('ntp sync 10.0.2.2:%d; date +%%Y' % ntp.port)
        check('ntp sets the clock', 'synchronised' in out and out.split()[-1] == '2031', out)
        check('poweroff with services running', vm.poweroff())
    finally:
        vm.kill()
    fsck = subprocess.run(['/usr/sbin/e2fsck', '-fn', disk], capture_output=True, text=True)
    check('filesystem is clean', fsck.returncode == 0, fsck.stdout + fsck.stderr)

    vm = VM(extra=drive)
    try:
        if not check('boots again', vm.wait_boot(), vm.log):
            return
        check('/data survives', vm.run('cat /data/file') == 'isi-data')
        out = vm.run('sleep 2; service list; grep -c started /var/log/app.log')
        check('service starts by itself and old logs are kept',
              'running' in out and int(out.split()[-1]) >= 2, out)
        # A run missed while the machine was off (here: last run two hours ago) comes at once.
        vm.run("mkdir -p /var/log/timers; echo $(( $(date +%s) - 7200 )) ok > /var/log/timers/late.last;"
               " printf 'command echo nachgeholt >> /data/late\\nschedule every 1h\\n' > /etc/services/late.conf")
        out = vm.run('sleep 3; cat /data/late; service list | grep late', 30)
        check('a missed run is made up', 'nachgeholt' in out and 'waiting (next' in out, out)
        out = vm.run('cat /var/log/timers/tick.last; service list | grep tick')
        check('timer history survives a reboot, disabled stays off', 'ok (' in out and 'disabled' in out, out)
        vm.run('service disable app', 30)
        out = vm.run('service remove once; service list')
        check('disable and remove', 'disabled' in out and 'once' not in out.split('NAME')[-1], out)
        out = vm.run('cat /proc/swaps')
        check('the swap file is used again after a reboot', '/data/swapfile' in out and '/dev/zram0' in out, out)
        out = vm.run('moorust swap file off; cat /proc/swaps; ls /data', 60)
        check('moorust swap file off removes it', 'swapfile' not in out.split('swap file is off')[-1], out)
        # A full disk: a warning at 90 %, the biggest logs trimmed at 97 %, then all clear.
        vm.run('yes ein-langer-protokolleintrag | head -c 3000000 > /var/log/big.log', 60)

        def fill_to(percent, name):
            line = [l for l in vm.run('df').splitlines() if l.endswith(' /persist')]
            if not line:
                return
            used, avail = int(line[0].split()[3]), int(line[0].split()[4])
            extra = max(0, int((used + avail) * percent / 100) - used)
            vm.run('head -c %d /dev/zero > /data/%s' % (extra * 1024, name), 120)

        fill_to(92, 'fill1')
        out = vm.run('svc disk; cat /var/log/disk.log; cat /run/moorust/disk-warning')
        check('a disk at 90 % is reported once, with a notice for the desktop',
              'FULL' in out and 'almost full' in out and '\n90\n' in '\n' + out.split('disk.log')[-1] + '\n', out)
        out = vm.run('svc disk; grep -c "almost full" /var/log/disk.log')
        check('the same state is not logged again', out.split()[-1] == '1', out)
        fill_to(99, 'fill2')
        out = vm.run('svc disk; cat /var/log/disk.log; echo size=$(wc -c < /var/log/big.log)')
        size = re.search(r'size=(\d+)', out)
        check('at 97 % the biggest log is cut to its last 256 KB',
              'trimmed' in out and size is not None and int(size.group(1)) <= 270000, out)
        vm.run('rm /data/fill1 /data/fill2')
        out = vm.run('svc disk; tail -n 1 /var/log/disk.log; ls /run/moorust')
        check('freed space clears the warning', 'back to normal' in out and 'disk-warning' not in out, out)
        vm.poweroff()
    finally:
        vm.kill()


def container_rootfs():
    """A small root filesystem made of our own static shell."""
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode='w:gz') as tar:
        tar.add(ROOT + '/target/x86_64-unknown-linux-musl/release/sh', 'bin/sh')
        tar.add(ROOT + '/target/x86_64-unknown-linux-musl/release/netctl', 'bin/netctl')
        names = [(n, 'sh') for n in ('ls', 'cat', 'ps', 'echo', 'sleep', 'mount', 'kill', 'grep')]
        for name, target in names + [('hostname', 'netctl')]:
            link = tarfile.TarInfo('bin/' + name)
            link.type, link.linkname = tarfile.SYMTYPE, target
            tar.addfile(link)
        trap = tarfile.TarInfo('trap')
        trap.type, trap.linkname = tarfile.SYMTYPE, '/etc'
        tar.addfile(trap)
    return out.getvalue()


def box():
    """Containers, boot tuning and streaming over SSH."""
    disk = WORK + '/box.img'
    subprocess.run([ROOT + '/scripts/make-disk.sh', disk, '256M'], check=True, capture_output=True)
    key = WORK + '/boxid'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', key], check=True)
    # A tiny web server on the host stands in for the internet: one package, one page.
    import http.server, io, tarfile, threading
    www = WORK + '/www'
    os.makedirs(www, exist_ok=True)
    program = b'#!/bin/sh\necho halo-dari-paket "$@"\n'
    with tarfile.open(www + '/hola.tar.gz', 'w:gz') as tf:
        info = tarfile.TarInfo('hola-1.0/hola')
        info.size, info.mode = len(program), 0o755
        tf.addfile(info, io.BytesIO(program))
    with open(www + '/index.html', 'w') as f:
        f.write('halaman-uji\n')
    pkg_hash = hashlib.sha256(open(www + '/hola.tar.gz', 'rb').read()).hexdigest()

    class Quiet(http.server.SimpleHTTPRequestHandler):
        def __init__(self, *a, **k):
            super().__init__(*a, directory=www, **k)

        def log_message(self, *a):
            pass

    web = http.server.ThreadingHTTPServer(('0.0.0.0', 0), Quiet)
    web_port = web.server_address[1]
    threading.Thread(target=web.serve_forever, daemon=True).start()
    pkg_list = ('hola 1.0 %s hola http://10.0.2.2:%d/hola.tar.gz program uji\n'
                'palsu 1.0 %s hola http://10.0.2.2:%d/hola.tar.gz hash salah\n') % (pkg_hash, web_port, 'b' * 64, web_port)
    with open(key + '.pub', 'rb') as f:
        initrd = initrd_with(WORK, {'etc/ssh/authorized_keys': f.read(), 'etc/pkg.list': pkg_list.encode()})
    port = free_port()
    vm = VM(nics=user_nic(ssh_port=port), initrd=initrd,
            extra=['-drive', 'file=%s,format=raw,if=virtio' % disk])
    try:
        if not check('boots', vm.wait_boot(), vm.log):
            return
        out = vm.run('cat /proc/sys/net/ipv4/tcp_congestion_control /proc/sys/net/core/somaxconn;'
                     ' grep "open files" /proc/self/limits')
        check('server tuning is applied', 'bbr' in out and '4096' in out and '65536' in out, out)

        blob = os.urandom(3 << 20)
        r = ssh_run(port, 'cat > /data/blob; sha256sum /data/blob', key=key, data=blob)
        check('SSH passes standard input to a command',
              hashlib.sha256(blob).hexdigest() in r.stdout, r.stdout + r.stderr)
        r = ssh_run(port, 'echo keluar; echo galat >&2; exit 3', key=key)
        check('SSH keeps stdout, stderr and exit status apart',
              (r.stdout, r.stderr, r.returncode) == ('keluar\n', 'galat\n', 3), repr((r.stdout, r.stderr)))

        r = ssh_run(port, 'box import kecil -', key=key, data=container_rootfs())
        check('import over SSH', r.returncode == 0 and 'imported' in r.stdout, r.stdout + r.stderr)
        out = vm.run('box run kecil /bin/sh -c "hostname; echo pid=$$; ls /"')
        check('own hostname and root', out.split()[:1] == ['kecil'] and 'data' not in out.split(), out)
        out = vm.run('box run kecil ps')
        check('only its own processes are visible', len(out.splitlines()) <= 4 and 'sshd' not in out, out)
        out = vm.run('box run kecil /bin/sh -c "exit 7"; echo $?')
        check('exit status is passed on', out.split()[-1] == '7', out)
        out = vm.run('box run kecil /bin/sh -c "echo 1 > /proc/sys/vm/drop_caches && echo BOCOR;'
                     ' mount -t tmpfs x /bin && echo BOCOR; cat /proc/self/status | grep CapEff"')
        check('cannot write kernel settings or mount',
              'BOCOR\n' not in out + '\n' and '000000008000' in out, out)
        out = vm.run('box run --volume /data:/trap/x kecil /bin/sh -c true; echo $?; ls /etc/x')
        check('a link in the image cannot redirect a mount', 'symbolic link' in out and '125' in out, out)
        out = vm.run('mkdir -p /data/share; box run --env KATA=halo --volume /data/share:/mnt kecil'
                     ' /bin/sh -c \'echo $KATA > /mnt/f\'; cat /data/share/f')
        check('volume and environment', out.split()[-1:] == ['halo'], out)
        out = vm.run('box run --memory 64M --cpus 0.5 --pids 20 kecil /bin/sh -c "sleep 1";'
                     ' echo rc=$?; ls /sys/fs/cgroup/box')
        check('limits are accepted and the group is removed', 'rc=0' in out and 'kecil-' not in out, out)
        vm.run('service add kotak -- box run --memory 64M kecil /bin/sh -c "echo dalam-kotak; sleep 600"', 30)
        out = vm.run('sleep 2; service logs kotak; cat /sys/fs/cgroup/box/kecil-*/memory.max')
        check('container as a service, with its limit', 'dalam-kotak' in out and str(64 << 20) in out, out)
        out = vm.run('service stop kotak; sleep 2; ls /sys/fs/cgroup/box | grep -c kecil-;'
                     ' ps | grep -c "[s]leep 600"', 30)
        check('stopping the service stops the container', out.split()[-2:] == ['0', '0'], out)
        out = vm.run('box run -d --memory 64M kecil /bin/sh -c "echo mulai; sleep 600"; sleep 2; box ps; box logs kecil')
        check('background container is listed and logs its output',
              'kecil' in out and 'sleep 600' in out and 'mulai' in out and 'background' in out, out)
        out = vm.run('box run -d kecil /bin/true 2>&1')
        check('a second copy is refused', 'already running' in out, out)
        out = vm.run('box stop kecil; box ps; ps | grep -c "[s]leep 600"; ls /sys/fs/cgroup/box | grep -c kecil-', 30)
        check('box stop ends it and cleans up', 'stopped' in out and out.split()[-2:] == ['0', '0'] and 'sleep 600' not in out.split('stopped')[1], out)
        out = vm.run('box help; echo rc=$?')
        check('box help shows examples and succeeds', 'examples:' in out and 'box pull alpine' in out and 'rc=0' in out, out)
        out = vm.run('http help; nslookup --help; echo rc=$?')
        check('help works on every network tool', out.count('usage:') == 2 and 'rc=0' in out, out)
        out = vm.run('(nc -l 19100 > /tmp/n.out &); sleep 1; echo hello-tcp | nc 127.0.0.1 19100; sleep 1; cat /tmp/n.out')
        check('nc listens and connects (TCP)', 'hello-tcp' in out, out)
        out = vm.run('(nc -ul 19101 > /tmp/u.out &); sleep 1; echo hello-udp | nc -u 127.0.0.1 19101; sleep 2; cat /tmp/u.out')
        check('nc listens and connects (UDP)', 'hello-udp' in out, out)
        out = vm.run('(nc -l 19102 >/dev/null &); sleep 1; nc -z 127.0.0.1 19100-19103; echo rc=$?')
        check('nc scans a port range', 'port [tcp] succeeded' in out and out.count('succeeded') == 1 and 'rc=0' in out, out)
        vm.run('mkdir -p /root/.ssh; ssh-keygen /root/.ssh/id_ed25519 > /dev/null;'
               ' cat /root/.ssh/id_ed25519.pub >> /etc/ssh/authorized_keys;'
               ' printf "Host nick\\n  HostName 127.0.0.1\\n  User root\\n" > /root/.ssh/config')
        out = vm.run('MOORUST_SSH_BATCH=1 ssh nick echo x 2>&1; echo rc=$?')
        check('an unknown host key is refused when nobody can be asked', 'is not known' in out and 'rc=255' in out, out)
        out = vm.run('MOORUST_SSH_ACCEPT_NEW=1 ssh nick echo ok-config 2>&1')
        check('a nickname from ~/.ssh/config sets host, user and key', 'ok-config' in out, out)
        out = vm.run('MOORUST_SSH_BATCH=1 ssh nick echo again 2>&1')
        check('the accepted host key is remembered', 'again' in out and 'not known' not in out, out)
        out = vm.run("sed -i 's/ AAAA/ AAAB/' /root/.ssh/known_hosts; MOORUST_SSH_BATCH=1 ssh nick echo x 2>&1; echo rc=$?")
        check('a changed host key is refused', 'HAS CHANGED' in out and 'rc=255' in out, out)
        out = vm.run('moorust pkg list | grep -c "yes"; moorust pkg install hola; hola a b; echo rc=$?', 60)
        check('pkg installs a program and it runs', 'installed' in out and 'halo-dari-paket a b' in out, out)
        out = vm.run('moorust pkg list | grep hola; ls /data/pkg; cat /data/pkg/hola')
        check('pkg remembers what is installed', 'hola' in out and '1.0' in out, out)
        out = vm.run('moorust pkg install palsu; echo rc=$?; ls /data/bin', 60)
        check('pkg refuses a file with the wrong SHA-256', 'NOT installed' in out and 'rc=1' in out and 'palsu' not in out.split('rc=1')[-1], out)
        out = vm.run('moorust pkg remove hola; ls /data/bin | grep -c hola')
        check('pkg remove', 'removed' in out and out.split()[-1] == '0', out)
        out = vm.run('curl -s http://10.0.2.2:%d/index.html; curl -sI http://10.0.2.2:%d/ | head -1' % (web_port, web_port))
        check('curl fetches a page and headers', 'halaman-uji' in out and '200' in out, out)
        out = vm.run('curl -sL -o /tmp/p.tgz http://10.0.2.2:%d/hola.tar.gz; tar tzf /tmp/p.tgz; cksum /tmp/index 2>&1 | head -1; mkdir /tmp/ex; tar xzf /tmp/p.tgz -C /tmp/ex; /tmp/ex/hola-1.0/hola ok' % web_port)
        check('tar lists and extracts', 'hola-1.0/hola' in out and 'halo-dari-paket ok' in out, out)
        out = vm.run('cd /tmp; printf "1\\n2\\n3\\n" > a; printf "1\\nX\\n3\\n" > b; diff -u a b > d.diff; cat d.diff | tail -4; cp a c; patch c < d.diff; diff b c && echo SAMA; echo abc | gzip | zcat; printf abc | cksum')
        check('diff, patch, gzip and cksum', '-2' in out and '+X' in out and 'SAMA' in out and 'abc' in out and '1219131554 3' in out, out)
        out = vm.run('timezone Asia/Jakarta >/dev/null; date +%Z; date -s "2030-01-02 03:04:05" >/dev/null; date +%Y-%m-%d_%H:%M; date -u +%H; timezone; ntp status')
        check('timezone and date -s', 'WIB' in out and '2030-01-02_03:04' in out and out.count('20') >= 1 and '\n20\n' in out and 'Asia/Jakarta' in out, out)
        out = vm.run('box list; box remove kecil; box list')
        check('list and remove', out.split() == ['kecil'], out)
        check('no kernel errors', 'Call Trace' not in vm.log and 'Kernel panic' not in vm.log, vm.log)
        check('poweroff', vm.poweroff())
    finally:
        web.shutdown()
        vm.kill()


def http_get(port, path='/metrics'):
    try:
        with urllib.request.urlopen('http://127.0.0.1:%d%s' % (port, path), timeout=5) as r:
            return r.read().decode()
    except OSError as e:
        return 'gagal: %s' % e


def firewall():
    """The server firewall, seen from outside the machine."""
    key = WORK + '/fwid'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', key], check=True)
    with open(key + '.pub', 'rb') as f:
        initrd = initrd_with(WORK, {'etc/ssh/authorized_keys': f.read()})
    ssh_port, web = free_port(), free_port()
    nic = user_nic(ssh_port=ssh_port)
    nic[1] += ',hostfwd=tcp:127.0.0.1:%d-:9100' % web
    vm = VM(nics=nic, initrd=initrd)
    try:
        if not check('boots', vm.wait_boot(), vm.log):
            return
        time.sleep(2)
        check('before: port 9100 is reachable', 'moorust_uptime' in http_get(web))
        out = vm.run('firewall on')
        check('firewall on', '22/tcp' in out, out)
        check('other ports are blocked', http_get(web).startswith('gagal'))
        r = ssh_run(ssh_port, 'echo masih', key=key)
        check('SSH still works', r.stdout == 'masih\n', r.stderr)
        out = vm.run('ping -c 1 10.0.2.2; wget -O - http://127.0.0.1:9100/health')
        check('outgoing traffic and loopback work', ' 0% packet loss' in out and 'ok' in out, out)
        out = vm.run('firewall allow 9100')
        check('an allowed port opens', 'moorust_uptime' in http_get(web), out)
        vm.run('firewall deny 9100')
        check('deny closes it again', http_get(web).startswith('gagal'))
        out = vm.run('firewall deny 22')
        check('closing SSH needs --force', '--force' in out, out)
        vm.run('firewall off')
        check('off opens everything', 'moorust_uptime' in http_get(web))
        vm.poweroff()
    finally:
        vm.kill()


def bundle(name, initrd=None, kernel=None, release=None):
    """An update bundle; pieces default to the current build. `release` is the signed note
    (version and build serial) that images with an update key insist on."""
    files = {
        'vmlinuz': kernel if kernel is not None else open(ROOT + '/build/bzImage', 'rb').read(),
        'initrd': initrd if initrd is not None else open(ROOT + '/build/initramfs.cpio.gz', 'rb').read(),
    }
    if release is not None:
        files['release'] = release.encode()
    files['SHA256SUMS'] = ''.join('%s  %s\n' % (hashlib.sha256(v).hexdigest(), k)
                                  for k, v in files.items()).encode()
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode='w') as tar:
        for member, body in files.items():
            info = tarfile.TarInfo(member)
            info.size = len(body)
            tar.addfile(info, io.BytesIO(body))
    return out.getvalue()


def signed(data, key):
    """The same bundle with its checksums signed, as scripts/make-bundle.sh does."""
    with tarfile.open(fileobj=io.BytesIO(data)) as tar:
        sums = tar.extractfile('SHA256SUMS').read()
    path = WORK + '/SHA256SUMS'
    with open(path, 'wb') as f:
        f.write(sums)
    signature = subprocess.run(['openssl', 'pkeyutl', '-sign', '-rawin', '-inkey', key, '-in', path], check=True, capture_output=True).stdout
    out = io.BytesIO(data)
    with tarfile.open(fileobj=out, mode='a') as tar:
        info = tarfile.TarInfo('SHA256SUMS.sig')
        info.size = len(signature)
        tar.addfile(info, io.BytesIO(signature))
    return out.getvalue()


def modified_initrd(files, executable=()):
    directory = tempfile.mkdtemp(dir=WORK)
    with open(initrd_with(directory, files, executable=executable), 'rb') as f:
        return f.read()


def booted(vm, timeout=240):
    """Wait for the console shell of an installed system (its menu boots by itself)."""
    out = vm.term.read(timeout, until=r'Perintah yang sering', idle=3.0)
    vm.log += ANSI.sub('', out)
    return 'Perintah yang sering' in ANSI.sub('', out)


def identity_on(image):
    """The new system's settings on the data partition of a disk image, read without root."""
    layout = json.loads(subprocess.run(['/usr/sbin/sfdisk', '-J', image], check=True, capture_output=True, text=True).stdout)
    start = layout['partitiontable']['partitions'][2]['start'] * 512
    out = ''
    for path in ['/overlay/etc/hostname', '/overlay/etc/passwd', '/overlay/etc/sudo.users', '/overlay/etc/ssh/password.budi']:
        out += subprocess.run(['/usr/sbin/debugfs', '-R', 'cat ' + path, '%s?offset=%d' % (image, start)],
                              capture_output=True, text=True).stdout
    out += subprocess.run(['/usr/sbin/debugfs', '-R', 'ls -l /home', '%s?offset=%d' % (image, start)], capture_output=True, text=True).stdout
    return out


def install():
    """Install from the ISO, boot the disk, update it, and survive bad updates."""
    iso_image = iso_path('virt')
    if not os.path.exists(iso_image):
        print('  FAIL  %s is missing (run scripts/make-iso.sh)' % iso_image)
        check('ISO present', False)
        return
    disk = WORK + '/installed.img'
    with open(disk, 'wb') as f:
        f.truncate(40 << 30)  # sparse: the data filesystem must grow from 64 MiB to this
    second = WORK + '/second.img'
    with open(second, 'wb') as f:
        f.truncate(8 << 30)
    drive = ['-drive', 'file=%s,format=raw,if=virtio' % disk]
    key = WORK + '/osid'
    subprocess.run(['ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', key], check=True)
    public = open(key + '.pub').read().strip()

    vm = VM(boot=['-cdrom', iso_image], extra=drive + ['-drive', 'file=%s,format=raw,if=virtio' % second])
    try:
        if not check('live system boots from the ISO', serial_entry(vm), vm.term.screen()):
            return
        vm.run("mkdir -p /root/.ssh; echo '%s' > /root/.ssh/authorized_keys" % public)
        out = vm.send('moorust install /dev/vda --serial\r', 30, r'to continue: ')
        check('asks before erasing', 'ERASED' in out, out)
        out = vm.send('tidak\r', 20)
        check('anything else cancels', 'nothing was changed' in out, out)
        out = vm.run('moorust install /dev/vda --serial --yes --hostname kantor-uji', 240)
        if not check('installs', '[install] done' in out, out):
            return
        # The guided installer's answers, on a second blank disk (a first account makes the
        # installed console ask for a login, so this one is read from the host afterwards).
        out = vm.run('moorust install /dev/vdb --yes --hostname kantor-dua --user Budi --password-stdin < /dev/null', 60)
        check('a bad user name is refused before the disk is touched', 'user name' in out and 'ERASED' not in out, out)
        out = vm.run("echo pendek | moorust install /dev/vdb --yes --user budi --password-stdin", 60)
        check('a short password is refused', 'characters or more' in out, out)
        out = vm.run("echo 'rahasia-123' | moorust install /dev/vdb --yes --hostname kantor-dua --user budi --password-stdin", 240)
        check('installs with the first account', '[install] account budi' in out and '[install] done' in out, out)
        vm.poweroff()
        who = identity_on(second)
        check('the second disk has the name, the account and a hashed password',
              'kantor-dua' in who and 'budi:x:1000:1000' in who and '/data/home/budi' in who and '$argon2' in who and 'rahasia' not in who, who)
    finally:
        vm.kill()

    port = free_port()

    def start(firmware=()):
        return VM(boot=list(firmware), extra=drive, nics=user_nic(ssh_port=port), reboots=True)

    def ssh(command, data=None):
        return ssh_run(port, command, key=key, data=data)

    def wait_ssh(wanted, command='moorust status', timeout=420):
        end, last = time.time() + timeout, ''
        while time.time() < end:
            vm.log += ANSI.sub('', vm.term.read(5))  # keep draining the console
            try:
                last = ssh(command).stdout
            except subprocess.TimeoutExpired:
                continue
            if wanted in last:
                break
        return last

    if os.path.exists(OVMF):
        vm = start(['-drive', 'if=pflash,format=raw,readonly=on,file=' + OVMF])
        try:
            check('installed disk boots with UEFI', booted(vm), vm.term.screen())
            vm.poweroff()
        finally:
            vm.kill()

    vm = start()
    try:
        if not check('installed disk boots with BIOS', booted(vm), vm.term.screen()):
            return
        out = vm.run('hostname; cat /etc/hostname')
        check('the computer name was set by the installer', out.split() == ['kantor-uji', 'kantor-uji'], out)
        out = vm.run('moorust status; firewall status; df -k /data | grep -o "[0-9]\\{8,\\}" | head -1')
        check('slot a, firewall on', 'running slot : a' in out and '22/tcp' in out, out)
        check('data filesystem fills the disk', int(out.split()[-1]) > 30_000_000, out)
        r = ssh('echo data-penting > /data/f; cat /data/f')
        check('SSH key was carried over', r.stdout == 'data-penting\n', r.stderr)

        good = modified_initrd({'etc/moorust-release': b'versi-dua\n'})
        r = ssh('moorust update - --reboot --unsigned', bundle('good', good))
        check('update is accepted', r.returncode == 0 and 'slot b' in r.stdout, r.stdout + r.stderr)
        out = wait_ssh('default slot : b', 'cat /etc/moorust-release; moorust status')
        check('new version runs and is confirmed',
              'versi-dua' in out and 'running slot : b' in out and 'default slot : b' in out,
              out + vm.log[-3500:])
        if 'default slot : b' not in out:
            return
        check('data survived the update', ssh('cat /data/f').stdout == 'data-penting\n')

        # An image that carries a key takes only updates signed with it.
        sign_key = WORK + '/update.key'
        subprocess.run(['openssl', 'genpkey', '-algorithm', 'ed25519', '-out', sign_key], check=True)
        public = subprocess.run(['openssl', 'pkey', '-in', sign_key, '-pubout', '-outform', 'DER'], check=True, capture_output=True).stdout[-32:]
        ssh('mkdir -p /usr/lib/moorust')
        ssh('cat > /usr/lib/moorust/update.pub', public)
        r = ssh('moorust update -', bundle('x'))
        check('an unsigned bundle is refused', r.returncode != 0 and 'not signed' in r.stderr, r.stderr)
        # The running image says which build it is; older builds are refused even when signed.
        ssh('printf "version=5.0.0\\nserial=20260601000000\\n" > /usr/lib/moorust/release')
        r = ssh('moorust update -', signed(bundle('x', release='version=4.0.0\nserial=20260101000000\n'), sign_key))
        check('a signed but older bundle is refused', r.returncode != 0 and 'older' in r.stderr, r.stdout + r.stderr)
        r = ssh('moorust update -', signed(bundle('x', release='version=5.0.0\nserial=20260601000000\n'), sign_key))
        check('the same build is not installed again', r.returncode != 0 and 'already running' in r.stderr, r.stdout + r.stderr)
        r = ssh('moorust update -', signed(bundle('x'), sign_key))
        check('a signed bundle without release information is refused', r.returncode != 0 and 'no release' in r.stderr, r.stderr)
        r = ssh('moorust update -', signed(bundle('x', release='version=5.1.0\nserial=20260701000000\n'), sign_key))
        check('a signed newer bundle is accepted', r.returncode == 0 and 'new version is in slot' in r.stdout, r.stdout + r.stderr)

        # A configured source: manifest and bundle on a web server, checked by the pinned key.
        site = WORK + '/site'
        os.makedirs(site, exist_ok=True)
        newer = signed(bundle('x', release='version=5.2.0\nserial=20260801000000\n'), sign_key)
        with open(site + '/moorust-5.2.0.bundle', 'wb') as f:
            f.write(newer)
        subprocess.run([ROOT + '/scripts/make-release.sh', site + '/moorust-5.2.0.bundle', site + '/out'],
                       check=True, capture_output=True, env=dict(os.environ, UPDATE_KEY=sign_key))
        handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=site + '/out')
        handler.log_message = lambda *a: None
        server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        base = 'http://10.0.2.2:%d' % server.server_address[1]
        r = ssh('moorust update source %s; moorust update check' % base)
        check('the update source offers the newer build', 'update available: 5.2.0' in r.stdout, r.stdout + r.stderr)
        r = ssh('moorust update apply; cat /run/moorust/update.progress; cat /var/log/update.last')
        check('the update is downloaded, checked and staged', r.returncode == 0 and 'slot' in r.stdout and 'done 100' in r.stdout, r.stdout + r.stderr)
        # The same source after the running image caught up: nothing to do.
        ssh('printf "version=5.2.0\\nserial=20260801000000\\n" > /usr/lib/moorust/release')
        r = ssh('moorust update check; moorust update apply')
        check('up to date is reported and not reinstalled', 'up to date' in r.stdout and 'already running' in r.stderr, r.stdout + r.stderr)
        # A manifest edited on the way is refused (its signature no longer fits).
        with open(site + '/out/manifest') as f:
            text = f.read()
        with open(site + '/out/manifest', 'w') as f:
            f.write(text.replace('20260801000000', '20990101000000'))
        r = ssh('moorust update check')
        check('a tampered manifest is refused', r.returncode != 0 and 'not signed' in r.stderr, r.stdout + r.stderr)
        server.shutdown()
        ssh('rm /usr/lib/moorust/update.pub /usr/lib/moorust/release /etc/update.conf')

        # Scheduled, encrypted backups: no key, no backup; refused on the same disk unless accepted.
        r = ssh('moorust autobackup set target=/data/stick schedule=daily time=03:00 keep=2; mkdir -p /data/stick;'
                ' moorust autobackup run; echo rc=$?')
        check('a backup without a key is refused', 'no backup key' in r.stdout + r.stderr, r.stdout + r.stderr)
        r = ssh('moorust autobackup key generate; ls -l /etc/backup.key')
        check('a key is made, for root only', '-rw-------' in r.stdout and 'WRITE THIS DOWN' in r.stderr, r.stdout + r.stderr)
        r = ssh('moorust autobackup run; echo rc=$?')
        check('a backup to the same disk is refused', 'same disk' in r.stdout + r.stderr and 'rc=0' not in r.stdout, r.stdout + r.stderr)
        r = ssh('moorust autobackup set same-disk=yes; for i in 1 2 3; do moorust autobackup run; sleep 1; done;'
                ' ls /data/stick/MooRust-backups/*.tar.gz.enc | wc -l; moorust autobackup verify;'
                ' service timers | grep autobackup; tail -3 /var/log/backup.log;'
                ' grep -c "ssh-ed25519\\|AAAA\\|passwd" /data/stick/MooRust-backups/*.enc | head -1')
        check('backups are encrypted, checked and rotated to 2', 'encrypted and checked' in r.stdout and '\n2\n' in r.stdout and 'complete and readable' in r.stdout, r.stdout + r.stderr)
        check('the schedule is a timer and the log says it is the same disk', 'autobackup' in r.stdout and 'same disk' in r.stdout, r.stdout)
        r = ssh('echo changed > /etc/hostname; moorust autobackup restore; cat /etc/hostname')
        check('restore puts the saved files back', 'kantor-uji' in r.stdout, r.stdout + r.stderr)
        r = ssh('cp /etc/backup.key /tmp/k; echo "salah-salah-salah" > /etc/backup.key; echo changed2 > /etc/hostname;'
                ' moorust autobackup restore; cat /etc/hostname; cp /tmp/k /etc/backup.key')
        check('a wrong key restores nothing', 'wrong passphrase' in r.stderr and 'changed2' in r.stdout, r.stdout + r.stderr)
        # The same backup to an SFTP server (this machine's own sshd), with the host key pinned.
        r = ssh('mkdir -p /data/sftpdest; moorust autobackup set target=sftp://root@127.0.0.1/data/sftpdest same-disk=no;'
                ' moorust autobackup sftp-key > /tmp/pub; tail -1 /tmp/pub | cut -c1-12;'
                ' cat /tmp/pub >> /root/.ssh/authorized_keys; moorust autobackup run; echo rc=$?')
        check('an unknown server key is refused', 'not known' in r.stdout + r.stderr and 'rc=0' not in r.stdout, r.stdout + r.stderr)
        r = ssh('moorust autobackup sftp-trust; echo rc=$?; moorust autobackup sftp-trust --yes; moorust autobackup run; echo rc=$?;'
                ' moorust autobackup list | head -2; ls /data/sftpdest')
        check('the host key is shown, then pinned', 'not trusted yet' in r.stderr and 'is now pinned' in r.stdout, r.stdout + r.stderr)
        check('the backup reaches the server, encrypted', 'rc=0' in r.stdout and '.tar.gz.enc' in r.stdout and 'encrypted and checked' in r.stdout, r.stdout + r.stderr)
        r = ssh('moorust autobackup verify; cp /etc/backup.d/.ssh/known_hosts /tmp/kh; echo "127.0.0.1 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" > /etc/backup.d/.ssh/known_hosts;'
                ' moorust autobackup run; echo rc=$?; cp /tmp/kh /etc/backup.d/.ssh/known_hosts')
        check('a changed server key is refused', 'complete and readable' in r.stdout and 'rc=0' not in r.stdout, r.stdout + r.stderr)
        ssh('moorust autobackup set schedule=off')

        damaged = bytearray(bundle('x'))
        damaged[len(damaged) // 2] ^= 1
        r = ssh('moorust update - --unsigned', bytes(damaged))
        check('a damaged bundle is refused', r.returncode != 0 and 'damaged' in r.stderr, r.stderr)

        def survives(label, data, evidence=None):
            before = len(vm.log)
            r = ssh('moorust update - --reboot --unsigned', data)
            if not check(label + ': accepted', r.returncode == 0, r.stderr):
                return
            seen = ''
            end = time.time() + 420
            while time.time() < end:
                seen += ANSI.sub('', vm.term.read(10))
                if 'running slot : b' in seen:
                    break
                if 'Booting' in seen or 'MooRust CLI' in seen:
                    try:
                        status = ssh('uptime; moorust status; cat /etc/moorust-release').stdout
                    except subprocess.TimeoutExpired:
                        continue
                    # Back on b after the bad slot a was tried.
                    if 'running slot : b' in status and (evidence is None or evidence in seen):
                        seen += status
                        break
            # The whole console, for finding out why a case failed.
            with open('%s/build/console-%s.log' % (ROOT, label.replace(' ', '-')), 'w') as f:
                f.write(seen)
            check(label + ': the old version is back',
                  'running slot : b' in seen and 'versi-dua' in seen, seen[-3000:])
            if evidence:
                check(label + ': the bad version really was tried', evidence in seen, seen[-3000:])

        survives('unloadable kernel', bundle('k', kernel=os.urandom(1 << 20)), 'invalid magic')
        # The panic text can be lost on a slow serial port, so look for the boot of slot a.
        survives('init cannot start', bundle('i', modified_initrd({'init': b'bukan program\n'})),
                 'moorust.slot=a')
        # No network tool means no address: the system runs but cannot be reached.
        survives('boots but has no network',
                 bundle('n', modified_initrd({'bin/netctl': b'#!/bin/sh\nexit 1\n'})),
                 'not reachable')
        # An address but a router that does not answer is not healthy either (the default
        # route is moved to an address nobody has, then back).
        r = ssh('moorust health')
        check('health: a working system passes', r.returncode == 0 and 'router answers' in r.stdout, r.stdout + r.stderr)
        r = ssh('route del default; route add default gw 10.0.2.99 dev eth0; moorust health;'
                ' route del default; route add default gw 10.0.2.2 dev eth0')
        check('health: a silent router fails it', 'router (default gateway) does not answer' in r.stderr,
              r.stdout + r.stderr)
        r = ssh('moorust status; cat /var/log/update.log; ls /var/log')
        check('still on the good version', 'default slot : b' in r.stdout, r.stdout)
        check('update decisions are kept in update.log',
              'works and is now the default' in r.stdout and 'is not reachable' in r.stdout, r.stdout)
        check('the kernel log of the boot before is kept', 'kernel.prev.log' in r.stdout, r.stdout)
        ssh('poweroff')
        vm.term.exited(60)
    finally:
        vm.kill()


def usb():
    """A live USB stick that gets a data partition, and keeps it across a new ISO."""
    iso_image = iso_path('virt')
    if not os.path.exists(iso_image):
        check('ISO present', False, 'run scripts/make-iso.sh')
        return
    image = WORK + '/stick.img'

    def flash():
        """Like `dd`: only the first part of the stick is overwritten."""
        with open(iso_image, 'rb') as source, open(image, 'r+b') as stick:
            shutil.copyfileobj(source, stick)

    with open(image, 'wb') as f:
        f.truncate(4 << 30)
    flash()
    hardware = ['-device', 'qemu-xhci', '-drive', 'if=none,id=stick,format=raw,file=' + image,
                '-device', 'usb-storage,drive=stick,bootindex=0']

    def session(label, body, firmware=()):
        vm = VM(boot=list(firmware) + hardware)
        try:
            if check(label + ': boots', serial_entry(vm), vm.term.screen()):
                body(vm)
                check(label + ': poweroff', vm.poweroff())
        finally:
            vm.kill()

    def create(vm):
        check('live system has no data disk yet', 'Storage: RAM only' in vm.log, vm.log)
        out = vm.send('moorust usb-data\r', 30, r'to continue: ')
        check('asks first', 'data partition' in out, out)
        out = vm.send('tidak\r', 20)
        check('anything else cancels', 'nothing was changed' in out, out)
        vm.run('echo rahasia > /root/sebelum')
        vm.run("mkdir -p /etc/services; echo 'command true' > /etc/services/x.conf")
        out = vm.run('moorust usb-data --yes', 120)
        check('creates the data partition', 'is ready' in out, out)

    def use(vm):
        out = vm.run('df -k /data | tail -n 1; ls /etc/services; firewall status')
        check('data partition is mounted and fills the stick',
              int(out.split()[2]) > 3_000_000, out)
        check('settings were carried over, firewall unchanged',
              'x.conf' in out and 'firewall: off' in out, out)
        vm.run('echo tersimpan > /data/catatan')
        out = vm.run('moorust usb-data --yes')
        check('refuses to do it twice', 'already exists' in out or 'in use' in out, out)

    def reattach(vm):
        check('a new ISO hides the old partition', 'Storage: RAM only' in vm.log, vm.log)
        out = vm.run('moorust usb-data --yes', 120)
        check('finds the old data again', 'Existing MooRust data' in out and 'is ready' in out, out)

    def kept(vm):
        out = vm.run('cat /data/catatan')
        check('data survived the new ISO', out == 'tersimpan', out)

    session('new stick', create)
    session('second boot', use)
    if os.path.exists(OVMF):
        session('UEFI', kept, ['-drive', 'if=pflash,format=raw,readonly=on,file=' + OVMF])
    flash()
    session('after writing the ISO again', reattach)
    session('next boot', kept)


def wifi_vm():
    """The real-hardware kernel with a simulated radio."""
    initrd = wifi.build_initrd(WORK, ROOT + '/build/lts/initramfs.cpio.gz')
    return ['-kernel', ROOT + '/build/lts/bzImage', '-initrd', initrd, '-m', '768M',
            '-append', 'console=ttyS0 panic=10']


def usb_eject():
    """Hotplug, and the SCSI eject that switches adapters out of "CD" mode."""
    disc = WORK + '/driver-cd.iso'
    with open(disc, 'wb') as f:
        f.write(b'x' * 2048 * 64)
    mon = WORK + '/eject.sock'
    vm = VM(extra=['-device', 'qemu-xhci', '-drive', 'if=none,id=cd,media=cdrom,format=raw,file=' + disc,
                   '-device', 'usb-storage,drive=cd,removable=on',
                   '-monitor', 'unix:%s,server,nowait' % mon])
    try:
        if not check('boots', vm.wait_boot(), vm.log):
            return
        out = vm.run('sleep 5; cat /sys/class/block/sr0/size', 60)
        check('the virtual CD is there', re.search(r'^[1-9][0-9]*\s*$', out, re.M), out)
        out = vm.run('wifi usb-eject 1111:2222')
        check('other devices are left alone', 'no drive on USB device' in out, out)
        out = vm.run('wifi usb-eject 46f4:0001; sleep 3; head -c 16 /dev/sr0', 60)
        check('the eject command opens the drive', 'No medium' in out, out)

        loaded = vm.run('cat /proc/modules')
        extra = [m for m in ('e1000', 'nvme', 'mlx5_core', 'megaraid_sas', 'bnxt_en', 'vmxnet3')
                 if re.search('^%s ' % m, loaded, re.M)]
        check('drivers for absent hardware are not loaded', not extra and 'virtio_net' in loaded,
              str(extra) + loaded)
        monitor(mon, 'device_add e1000,id=hot')
        out = vm.run('sleep 8; cat /proc/modules; ls /sys/class/net', 60)
        check('a card plugged in later gets its driver',
              re.search('^e1000 ', out, re.M) and 'eth1' in out, out)
    finally:
        vm.kill()


def sound():
    """Sound goes to the card, to the stand-in earbuds of `bt audio-test` while that runs, and
    back to the card in the middle of a file."""
    def wav(samples):
        data = struct.pack('<%dh' % len(samples), *samples)
        return (b'RIFF' + struct.pack('<I', 36 + len(data)) + b'WAVEfmt ' +
                struct.pack('<IHHIIHH', 16, 1, 2, 48000, 192000, 4, 16) +
                b'data' + struct.pack('<I', len(data)) + data)

    # Six seconds of a square wave, louder than the 8000 of `sound test`.
    long = wav([12000 if (i // 48) % 2 else -12000 for i in range(6 * 48000) for _ in (0, 1)])
    initrd = initrd_with(WORK, {'/root/long.wav': long})
    played = WORK + '/speakers.wav'
    vm = VM(initrd=initrd, extra=['-audiodev', 'wav,id=a0,path=%s,out.frequency=48000' % played,
                                  '-device', 'virtio-sound-pci,audiodev=a0'])
    try:
        if not check('boots', vm.wait_boot(), vm.log):
            return
        # QEMU's virtio card reports an I/O error when `sound test` waits for the end, though
        # the tone is played; what reached the speakers is checked below.
        vm.run('modprobe virtio_snd; sleep 2; sound test', 60)
        vm.run('bt audio-test /tmp/buds.sbc 5 > /tmp/at.log 2>&1 &')
        out = vm.run('sleep 1; cat /run/bluetooth.route; sound volume 50; sound volume', 60)
        check('the stand-in earbuds take over, with their own volume', 'audio-test' in out and '50%' in out, out)
        out = vm.run('sound volume 100; sound test; sleep 0.5; wc -c /tmp/buds.sbc', 60)
        size = re.search(r'(\d+)\s+/tmp/buds.sbc', out)
        check('sound arrives there as SBC', size and int(size.group(1)) > 20000, out)
        out = vm.run('sound play /root/long.wav; echo done=$?; cat /tmp/at.log; ls /run', 90)
        check('a file plays on when the earbuds go', 'done=0' in out and 'bluetooth.route' not in out, out)
        vm.poweroff()
    finally:
        vm.kill()
    with open(played, 'rb') as f:
        raw = f.read()[44:]
    left = struct.unpack('<%dh' % (len(raw) // 2), raw[:len(raw) // 2 * 2])[0::2]
    tone = sum(1 for v in left if 1000 < abs(v) < 9000) / 48000.0
    rest = sum(1 for v in left if abs(v) > 11000) / 48000.0
    check('only the first test tone reached the speakers', 0.2 < tone < 0.7, 'seconds: %.2f' % tone)
    check('the rest of the file came out of the speakers', 0.5 < rest < 5.5, 'seconds: %.2f' % rest)


def microphone():
    """Recording from the stand-in headset of `bt audio-test` (its microphone hears 1 kHz)
    switches it to the voice link, which then also carries what is played."""
    silence = struct.pack('<%dh' % (20 * 48000 * 2), *([3000] * (20 * 48000 * 2)))
    long = (b'RIFF' + struct.pack('<I', 36 + len(silence)) + b'WAVEfmt ' +
            struct.pack('<IHHIIHH', 16, 1, 2, 48000, 192000, 4, 16) +
            b'data' + struct.pack('<I', len(silence)) + silence)
    initrd = initrd_with(WORK, {'/root/long.wav': long})
    played = WORK + '/microphone.wav'
    vm = VM(initrd=initrd, extra=['-audiodev', 'wav,id=a0,path=%s,out.frequency=48000' % played,
                                  '-device', 'virtio-sound-pci,audiodev=a0'])
    try:
        if not check('boots', vm.wait_boot(), vm.log):
            return
        vm.run('modprobe virtio_snd; sleep 2')
        vm.run('bt audio-test /tmp/buds.sbc 40 > /tmp/at.log 2>&1 &')
        vm.run('sleep 3; sound play /root/long.wav > /dev/null 2>&1 &', 60)
        out = vm.run('sleep 2; sound record /tmp/mic.wav 3; echo done=$?; wc -c /tmp/mic.wav /tmp/buds.sbc.voice; cat /var/log/bluetooth.log', 90)
        voice = re.search(r'(\d+)\s+/tmp/buds.sbc.voice', out)
        check('the headset microphone is recorded', 'done=0' in out and '576044' in out and 'microphone on' in out, out)
        check('what plays goes over the voice link meanwhile', voice and int(voice.group(1)) > 30000, out)
        # Their buttons: volume goes straight to the earbuds' level, the others become
        # keys of an input device.
        out = vm.run('sound volume 50; echo up > /tmp/buds.sbc.tap; sleep 2; sound volume; echo next > /tmp/buds.sbc.tap; sleep 2; '
                     'grep Name= /proc/bus/input/devices; grep button /var/log/bluetooth.log', 60)
        check("a tap on the earbuds changes their volume", '57%' in out, out)
        check('and next is a key of an input device', 'audio-test buttons' in out and 'button Next' in out, out)
        vm.run('sound volume 100')
        out = vm.run('sleep 1; cat /var/log/bluetooth.log; wc -c /tmp/buds.sbc; sleep 2; wc -c /tmp/buds.sbc', 60)
        sizes = re.findall(r'(\d+)\s+/tmp/buds.sbc', out)
        check('then back to music', 'microphone off' in out and len(sizes) == 2 and int(sizes[1]) > int(sizes[0]), out)
        # The earbuds leave; the recording is played on the speakers to be listened to here.
        out = vm.run('sleep 40; cat /run/bluetooth.route; killall sound; sound volume 100; sound play /tmp/mic.wav; echo played=$?', 120)
        # (The virtio card may report an error at the end; what it played is checked below.)
        check('the earbuds are gone', 'audio-test' not in out and 'played=' in out, out)
        vm.poweroff()
    finally:
        vm.kill()
    with open(played, 'rb') as f:
        raw = f.read()[44:]
    left = struct.unpack('<%dh' % (len(raw) // 2), raw[:len(raw) // 2 * 2])[0::2]

    def thousand_hertz(part):
        crossings = sum((a < 0) != (b < 0) for a, b in zip(part, part[1:]))
        return max(map(abs, part)) > 4000 and abs(crossings - 400) < 20
    # Fifths of a second of a 1 kHz tone.
    heard = sum(thousand_hertz(left[at:at + 9600]) for at in range(0, len(left) - 9600, 9600)) / 5.0
    check('it holds what the microphone heard (1 kHz)', heard > 1.5, 'seconds: %.1f' % heard)


def wireless():
    """WPA2, PMF and Enterprise logins against a real hostapd."""
    if not os.path.exists(ROOT + '/build/lts/initramfs.cpio.gz'):
        check('lts image present', False, 'KERNEL_FLAVOR=lts ./scripts/make-iso.sh')
        return
    # The access point logs to a second serial port, which the host can read.
    ap_log = WORK + '/hostapd.log'
    vm = VM(boot=wifi_vm() + ['-serial', 'mon:stdio', '-serial', 'file:' + ap_log])
    try:
        if not check('boots', vm.wait_boot(300), vm.log):
            return
        out = vm.run('modprobe rtw89_8852au rtw89_8852bu rtw89_8851bu iwlmvm && echo all-loaded', 120)
        check('all wireless drivers load', re.search(r'^all-loaded', out, re.M), out)
        out = vm.run('ls /sys/class/net')
        if not check('the simulated radios exist', 'wlan0' in out and 'wlan1' in out, out + vm.log[-2000:]):
            return

        def access_point(kind):
            vm.run('kill $(ps | grep "[h]ostapd " | sed "s/^ *//" | cut -d" " -f1); sleep 1')
            # In the foreground mode its output is not discarded.
            out = vm.run('hostapd /etc/hostapd/%s.conf > /dev/ttyS1 2>&1 & sleep 3' % kind, 40)
            return out

        def connect(arguments, password, expect, timeout=100):
            vm.send('wifi connect %s\r' % arguments, 40, r'Password: ')
            return vm.send(password + '\r', timeout, expect + r'[\s\S]*# $')

        def station_log():
            if not os.path.exists(ap_log):
                return ''
            with open(ap_log, errors='replace') as f:
                return f.read()

        def encrypted_traffic():
            """Frames from the station arrive at the access point, so the keys match."""
            count = 'cat /sys/class/net/wlan1/statistics/rx_packets'
            before = int(vm.run(count).split()[-1])
            vm.run('netctl dhclient wlan0 > /dev/null 2>&1', 60)
            return int(vm.run(count).split()[-1]) > before

        out = access_point('psk')
        running = vm.run('hostapd_cli -p /run/hostapd -i wlan1 status | grep state')
        if not check('the test access point is up', 'state=ENABLED' in running, out + running):
            return
        out = vm.run('wifi scan', 40)
        check('scan lists the network', 'Rumah Uji' in out and 'WPA2' in out, out)

        out = connect('"Rumah Uji"', 'sandi-yang-salah', r'wifi: ')
        check('a wrong WPA2 password is reported', 'wrong password' in out or 'no answer' in out, out)
        out = vm.run('ls /etc/wifi.conf')
        check('and nothing is saved', 'No such file' in out, out)

        out = connect('"Rumah Uji"', wifi.PASSWORD, r'connected to Rumah Uji on wlan0')
        check('WPA2 connects', 'connected to Rumah Uji on wlan0' in out, out + station_log())
        out = vm.run('hostapd_cli -p /run/hostapd -i wlan1 all_sta | grep flags')
        check('the access point sees an authorised station', '[AUTHORIZED]' in out, out)
        check('encrypted traffic gets through', encrypted_traffic())
        out = vm.run('cat /etc/wifi.conf; ls -l /etc/wifi.conf')
        check('the password is not stored, the file is private',
              wifi.PASSWORD not in out and '-rw-------' in out, out)
        out = vm.run('sleep 30; wifi status', 60)
        check('group key renewal is answered',
              'connected to Rumah Uji' in out and 'group key handshake completed' in station_log(),
              out + station_log()[-2000:])
        check('traffic still works after the renewal', encrypted_traffic())
        out = vm.run('hostapd_cli -p /run/hostapd -i wlan1 deauthenticate $(cat /sys/class/net/wlan0/address);'
                     ' sleep 30; wifi status', 90)
        check('reconnects after being thrown off', 'connected to Rumah Uji' in out, out)
        # Connected and addressed, but the router is gone (nobody has 192.168.77.1): the
        # daemon notices, and after three minutes connects again.
        vm.run('netctl add wlan0 192.168.77.2/24; route add default gw 192.168.77.1 dev wlan0 metric 1')
        out = vm.run('sleep 45; wifi status', 90)
        check('a silent router is noticed', 'router does not answer' in out, out)
        out = vm.run('sleep 190; grep -c "connecting again" /var/log/wifi.log; wifi status', 260)
        check('and the connection is made again', out.split()[0].isdigit() and int(out.split()[0]) >= 1
              and 'connected to Rumah Uji' in out, out)
        vm.run('route del default gw 192.168.77.1 dev wlan0')
        vm.run('wifi forget "Rumah Uji"')

        access_point('pmf')
        out = connect('"Rumah PMF"', wifi.PASSWORD, r'connected to Rumah PMF on')
        check('protected management frames (SHA-256) connect', 'connected to Rumah PMF' in out,
              out + station_log())
        check('PMF traffic gets through', encrypted_traffic())
        vm.run('wifi forget "Rumah PMF"')

        access_point('sae')
        out = connect('"Rumah WPA3"', 'sandi-yang-salah', r'wifi: ')
        check('a wrong WPA3 password is reported', 'wrong password' in out or 'no answer' in out or 'refused' in out, out)
        out = vm.run('cat /etc/wifi.conf')
        check('and a failed WPA3 login saves nothing', 'Rumah WPA3' not in out and 'sandi-yang-salah' not in out, out)
        out = connect('"Rumah WPA3"', wifi.PASSWORD, r'connected to Rumah WPA3 on')
        check('WPA3 (SAE) connects', 'connected to Rumah WPA3' in out, out + station_log())
        out = vm.run('grep -c wpa3 /etc/wifi.conf; ls -l /etc/wifi.conf')
        check('the WPA3 password is kept in a private file', out.split()[0] == '1' and '-rw-------' in out, out)
        out = vm.run('hostapd_cli -p /run/hostapd -i wlan1 all_sta | grep -E "flags|AKMSuiteSelector"')
        check('the access point sees an authorised WPA3 station', '[AUTHORIZED]' in out, out)
        check('WPA3 traffic gets through', encrypted_traffic())
        vm.run('wifi forget "Rumah WPA3"')

        access_point('eap')
        base = '"Kantor Uji" --identity %s' % wifi.USER
        out = connect(base + ' --domain lain.test --ca /etc/hostapd/test-ca.pem', wifi.USER_PASSWORD,
                      r'wifi: [\s\S]*sha256')
        check('a server for another domain is refused', 'not for lain.test' in out, out)
        out = connect(base + ' --domain contoh.test', wifi.USER_PASSWORD, r'wifi: [\s\S]*sha256')
        check('an unknown certificate authority is refused', 'UnknownIssuer' in out, out)
        good = base + ' --domain contoh.test --ca /etc/hostapd/test-ca.pem'
        out = connect(good, 'sandi-salah', r'wifi: ')
        check('a wrong Enterprise password is reported', 'wrong user name' in out, out)
        out = connect(good, wifi.USER_PASSWORD, r'connected to Kantor Uji on')
        check('Enterprise EAP-TTLS/MSCHAPv2 connects', 'connected to Kantor Uji' in out,
              out + station_log())
        check('Enterprise traffic gets through', encrypted_traffic())
        out = vm.run('cat /etc/wifi.conf')
        check('only the NT hash is stored', wifi.USER_PASSWORD not in out and 'nt-hash' in out, out)
        vm.run('wifi forget "Kantor Uji"')

        out = connect(base + ' --domain lain.test', wifi.USER_PASSWORD, r'sha256: [0-9a-f]{64}')
        pin = out.split('sha256:')[-1].split()[0]
        out = connect(base + ' --pin ' + pin, wifi.USER_PASSWORD, r'connected to Kantor Uji on')
        check('a certificate trusted by fingerprint connects', 'connected to Kantor Uji' in out, out)
        out = vm.run('dmesg | grep -c "Call Trace"')
        check('no kernel errors', re.search(r'^0\s*$', out, re.M) and 'Kernel panic' not in vm.log,
              out + vm.log)
    finally:
        vm.kill()


def datadisk():
    """Data on a second disk, kept when the system is installed again."""
    iso_image = iso_path('virt')
    if not check('ISO present', os.path.exists(iso_image), iso_image):
        return
    disks = []
    for name in ('system', 'data'):
        path = '%s/%s.img' % (WORK, name)
        with open(path, 'wb') as f:
            f.truncate(2 << 30)
        disks += ['-drive', 'file=%s,format=raw,if=virtio' % path]

    def live(install, wanted, entry=1):
        # The CD first: after the first install the disk is bootable too.
        vm = VM(boot=['-cdrom', iso_image, '-boot', 'd'], extra=disks)
        try:
            if not check('live system boots', serial_entry(vm, entry), vm.term.screen()):
                return False
            out = vm.run(install, 240)
            ok = check(wanted, '[install] done' in out, out)
            vm.poweroff()
            return ok
        finally:
            vm.kill()

    def disk_boot(command):
        vm = VM(boot=[], extra=disks)
        try:
            # With a second account the console asks who is there.
            seen = ANSI.sub('', vm.term.read(240, until=r'moorust login:|Perintah yang sering', idle=3.0))
            if not check('boots from the system disk', 'moorust login:' in seen or 'Perintah yang sering' in seen, seen):
                return ''
            vm.send('root\r' if 'moorust login:' in seen else '\r')
            out = vm.run(command, 60)
            vm.poweroff()
            return out
        finally:
            vm.kill()

    if not live('moorust install /dev/vda --data /dev/vdb --serial --yes', 'installs with a data disk'):
        return
    out = disk_boot('adduser tono; echo disimpan > /data/f; grep " /persist " /proc/mounts')
    check('data lives on the second disk', '/dev/vdb1' in out, out)
    if not live('moorust install /dev/vda --data /dev/vdb --keep-data --serial --yes', 'installs again keeping the data', entry=3):
        return
    out = disk_boot('cat /data/f; grep -c ^tono: /etc/passwd')
    check('files and accounts survive', out.split() == ['disimpan', '1'], out)


GROUPS = {'sound': sound, 'microphone': microphone, 'datadisk': datadisk, 'eject': usb_eject, 'wifi': wireless, 'usb': usb, 'firewall': firewall, 'install': install, 'box': box, 'server': server, 'basic': basic, 'storage': storage, 'router': router, 'iso': iso}

if __name__ == '__main__':
    try:
        for name in sys.argv[1:] or GROUPS:
            print(name, flush=True)
            GROUPS[name]()
    finally:
        shutil.rmtree(WORK, ignore_errors=True)
    finish()
