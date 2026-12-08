#!/usr/bin/env python3
"""Boot the built image in QEMU and check it. Needs build/bzImage and the initramfs.

Usage: qemu.py [group ...]    (default: every group)
"""
import http.server
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

from common import ANSI, ROOT, check, finish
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
        out = vm.run('cat /var/log/sshd.log')
        check('logins are recorded', 'accepted publickey' in out and 'rejected password' in out, out)
        out = vm.send('exit\r', 15, r'Password for root: ')
        check('the console asks for the password', 'Password for root' in out, out)
        out = vm.send('salah-sandi\r', 20, r'Password for root: ')
        check('a wrong console password is refused', 'Login incorrect' in out, out)
        vm.send('\x03', 2, None)
        out = vm.send('uji-sandi-123\r', 60)
        check('the right password opens the shell (Ctrl+C did not)', out.rstrip().endswith('#'), out)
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


OVMF = '/usr/share/OVMF/OVMF_CODE_4M.fd'


def monitor(path, *commands):
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(path)
        for c in commands:
            s.sendall((c + '\n').encode())
            time.sleep(0.15)


def serial_entry(vm):
    """Pick the second GRUB entry (shell on the serial port)."""
    seen = vm.term.read(90, until=r'serial console', idle=0.2)
    if 'serial console' not in ANSI.sub('', seen):
        return False
    vm.keys('\x1b[B', 0.5)
    vm.keys('\r', 0.5)
    return vm.wait_boot()


def iso():
    """The ISO on emulated PC hardware: BIOS and UEFI, USB, NVMe, SATA, Intel NICs, screen."""
    image = os.environ.get('ISO', ROOT + '/build/moorust-lts.iso')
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

        out = client.run('ssh -w sandi-dari-lan root@192.168.10.1 echo dari-lan', 60)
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
        vm.run('echo isi-data > /data/file')
        vm.run("printf 'echo mulai $GREETING\\nwhile true; do sleep 1; done\\n' > /data/app.sh")
        out = vm.run('service add app --env GREETING=halo -- sh /data/app.sh', 30)
        check('service add starts it', 'running' in out, out)
        out = vm.run('service logs app')
        check('output is logged, environment is passed', 'mulai halo' in out, out)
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
        vm.run('service disable app', 30)
        out = vm.run('service remove once; service list')
        check('disable and remove', 'disabled' in out and 'once' not in out.split('NAME')[-1], out)
        vm.poweroff()
    finally:
        vm.kill()


GROUPS = {'server': server, 'basic': basic, 'storage': storage, 'router': router, 'iso': iso}

if __name__ == '__main__':
    try:
        for name in sys.argv[1:] or GROUPS:
            print(name, flush=True)
            GROUPS[name]()
    finally:
        shutil.rmtree(WORK, ignore_errors=True)
    finish()
