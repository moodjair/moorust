"""Pieces for the WiFi tests: an access point (Alpine's hostapd) on a simulated radio
inside the guest, with a test certificate authority."""
import io
import os
import subprocess
import sys
import tarfile
import urllib.request

from common import ROOT
from vm import initrd_with

MIRROR = 'https://dl-cdn.alpinelinux.org/alpine/latest-stable/main/x86_64'
CACHE = ROOT + '/build/test-apks'
PACKAGES = ['musl', 'libcrypto3', 'libssl3', 'libnl3', 'hostapd']
PASSWORD = 'sandi-uji-wifi'
USER, USER_PASSWORD = 'budi@contoh.test', 'rahasia-kantor'


def alpine_files():
    """Files of the access point packages, verified against Alpine's signature."""
    os.makedirs(CACHE, exist_ok=True)
    verify = ROOT + '/scripts/verify-apk.py'
    index = CACHE + '/APKINDEX.tar.gz'
    urllib.request.urlretrieve(MIRROR + '/APKINDEX.tar.gz', index)
    files = {}
    for name in PACKAGES:
        version = subprocess.run([sys.executable, '-I', verify, 'index', index, name],
                                 check=True, capture_output=True, text=True).stdout.strip()
        path = '%s/%s-%s.apk' % (CACHE, name, version)
        if not os.path.exists(path):
            urllib.request.urlretrieve('%s/%s-%s.apk' % (MIRROR, name, version), path)
        subprocess.run([sys.executable, '-I', verify, 'package', index, name, path], check=True)
        # Concatenated gzip streams; ignore_zeros reads past the end of each tar part.
        with tarfile.open(path, 'r:gz', ignore_zeros=True) as tar:
            links = {}
            for member in tar:
                wanted = member.name.startswith(('lib/ld-musl', 'usr/lib/', 'usr/sbin/', 'usr/bin/'))
                if wanted and member.isfile():
                    files[member.name] = tar.extractfile(member).read()
                elif wanted and member.issym():
                    links[member.name] = member.linkname
            for link, target in links.items():
                full = os.path.normpath(os.path.join(os.path.dirname(link), target))
                if full in files:
                    files[link] = files[full]
    return files


def certificates(work):
    """A CA, and a certificate for the login server radius.contoh.test."""
    def openssl(*args):
        subprocess.run(['openssl'] + list(args), check=True, capture_output=True, cwd=work)

    openssl('req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '30000', '-keyout', 'ca.key',
            '-out', 'ca.pem', '-subj', '/CN=Uji CA')
    openssl('req', '-newkey', 'rsa:2048', '-nodes', '-keyout', 'server.key', '-out', 'server.csr',
            '-subj', '/CN=radius.contoh.test')
    with open(work + '/ext', 'w') as f:
        f.write('subjectAltName=DNS:radius.contoh.test\nextendedKeyUsage=serverAuth\n'
                'basicConstraints=CA:FALSE\n')
    openssl('x509', '-req', '-in', 'server.csr', '-CA', 'ca.pem', '-CAkey', 'ca.key', '-CAcreateserial',
            '-out', 'server.pem', '-days', '29000', '-extfile', 'ext')
    return {name: open('%s/%s' % (work, name), 'rb').read() for name in ('ca.pem', 'server.pem', 'server.key')}


def access_points():
    common = 'interface=wlan1\ndriver=nl80211\nhw_mode=g\nchannel=6\nctrl_interface=/run/hostapd\n'
    wpa2 = 'wpa=2\nrsn_pairwise=CCMP\n'
    enterprise = (wpa2 + 'ieee8021x=1\neap_server=1\neap_user_file=/etc/hostapd/users\n'
                  'ca_cert=/etc/hostapd/ca.pem\nserver_cert=/etc/hostapd/server.pem\n'
                  'private_key=/etc/hostapd/server.key\n')
    return {
        # A short group key lifetime, so that a rekey happens during the test.
        'psk': common + 'ssid=Rumah Uji\n' + wpa2 + 'wpa_key_mgmt=WPA-PSK\nwpa_group_rekey=20\n'
               'wpa_passphrase=%s\n' % PASSWORD,
        'pmf': common + 'ssid=Rumah PMF\n' + wpa2 + 'wpa_key_mgmt=WPA-PSK-SHA256\nieee80211w=2\n'
               'wpa_passphrase=%s\n' % PASSWORD,
        # WPA3-Personal only, with the hunt-and-peck password element every access point accepts.
        'sae': common + 'ssid=Rumah WPA3\n' + wpa2 + 'wpa_key_mgmt=SAE\nieee80211w=2\nsae_pwe=0\n'
               'sae_password=%s\n' % PASSWORD,
        'eap': common + 'ssid=Kantor Uji\n' + enterprise + 'wpa_key_mgmt=WPA-EAP\n',
    }


def build_initrd(work, base):
    """The system image plus the simulated radio and the access point."""
    files = alpine_files()
    # The guest only searches /bin.
    for path in [p for p in files if p.startswith(('usr/sbin/', 'usr/bin/'))]:
        files['bin/' + os.path.basename(path)] = files.pop(path)
    programs = [p for p in files if p.startswith(('bin/', 'lib/ld-musl'))]
    with open(ROOT + '/build/lts/test-modules/mac80211_hwsim.ko.gz', 'rb') as f:
        files['lib/modules/mac80211_hwsim.ko.gz'] = f.read()
    # No hardware asks for the simulated radio, so name it.
    files['etc/modules'] = b'mac80211_hwsim\n'
    dep = b''
    for path in ('/build/lts/modules/modules.dep', '/build/lts/test-modules/modules.dep'):
        with open(ROOT + path, 'rb') as f:
            dep += f.read()
    files['lib/modules/modules.dep'] = dep
    certs = certificates(work)
    for name, data in certs.items():
        files['etc/hostapd/' + name] = data
    files['etc/hostapd/test-ca.pem'] = certs['ca.pem']
    for name, text in access_points().items():
        files['etc/hostapd/%s.conf' % name] = text.encode()
    files['etc/hostapd/users'] = (
        '* TTLS\n"%s" TTLS-MSCHAPV2 "%s" [2]\n' % (USER, USER_PASSWORD)).encode()
    return initrd_with(work + '/wifi-image', files, base=base, executable=programs)
