"""A MooRust guest on a serial console."""
import gzip
import os
import re
import socket
import subprocess
import time

from common import ANSI, ROOT, Terminal

PROMPT = r'# $'
KERNEL = os.environ.get('KERNEL', ROOT + '/build/bzImage')
INITRD = os.environ.get('INITRD', ROOT + '/build/initramfs.cpio.gz')


def free_port():
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


def user_nic(name='net0', ssh_port=None):
    forward = ',hostfwd=tcp:127.0.0.1:%d-:22' % ssh_port if ssh_port else ''
    return ['-netdev', 'user,id=%s%s' % (name, forward),
            '-device', 'virtio-net-pci,netdev=%s' % name]


def initrd_with(directory, files, base=None, executable=()):
    """A copy of the image with extra files, appended as a second cpio archive.

    `files` maps a path inside the guest to its bytes; the real image is not touched.
    """
    tree = directory + '/extra'
    os.makedirs(tree, exist_ok=True)
    for path, data in files.items():
        full = tree + '/' + path.lstrip('/')
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, 'wb') as f:
            f.write(data)
        if path in executable:
            os.chmod(full, 0o755)
    names = subprocess.run(['find', '.'], cwd=tree, capture_output=True, check=True).stdout
    archive = subprocess.run(['cpio', '-o', '-H', 'newc', '-R', '0:0', '--quiet'], cwd=tree,
                             input=names, capture_output=True, check=True).stdout
    out = directory + '/initramfs.cpio.gz'
    with open(base or INITRD, 'rb') as first, open(out, 'wb') as f:
        f.write(first.read())
        f.write(gzip.compress(archive))
    return out


class VM:
    def __init__(self, nics=None, initrd=None, extra=(), boot=None, append='console=ttyS0',
                 reboots=False):
        args = ['qemu-system-x86_64', '-machine', 'accel=kvm:tcg', '-nographic', '-m', '256M']
        # Normally a reboot ends the VM; update tests need the machine to come back.
        args += [] if reboots else ['-no-reboot']
        if boot is None:
            args += ['-kernel', KERNEL, '-initrd', initrd or INITRD, '-append', append]
        else:
            args += boot
        args += (user_nic() if nics is None else nics) + list(extra)
        self.term = Terminal(args)
        self.log = ''

    def wait_boot(self, timeout=180):
        # Late kernel messages follow the first prompt, so wait for a pause and ask again.
        self.log = ANSI.sub('', self.term.read(timeout, until=r'Perintah yang sering', idle=3.0))
        return re.search(PROMPT, self.send('\r')) is not None

    def send(self, text, timeout=15, until=PROMPT):
        os.write(self.term.fd, text.encode())
        return ANSI.sub('', self.term.read(timeout, until=until, idle=0.6)).replace('\r', '')

    def run(self, command, timeout=30):
        """Run a shell command and return what it printed."""
        out = self.send(command + '; echo "==""END=="\r', timeout, r'==END==')
        return out.split('\n', 1)[-1].split('==END==')[0].strip()

    def keys(self, text, seconds=2.0):
        """Raw output, escape sequences included."""
        os.write(self.term.fd, text.encode())
        return self.term.read(seconds)

    def poweroff(self, timeout=40):
        os.write(self.term.fd, b'poweroff\r')
        return self.term.exited(timeout)

    def kill(self):
        self.term.kill()
