#!/usr/bin/env python3
"""Check an Alpine package against Alpine's signing key (stdlib and openssl only).

  verify-apk.py index APKINDEX.tar.gz PACKAGE            prints the signed version
  verify-apk.py package APKINDEX.tar.gz PACKAGE FILE.apk exits 0 if FILE is that package

An APK index is two gzip streams (signature, content); a package is three
(signature, control, data). The index signature covers the content stream, the
index records the SHA-1 of each package's control stream, and the control stream
records the SHA-256 of the data stream.
"""
import base64
import hashlib
import io
import os
import subprocess
import sys
import tarfile
import tempfile
import zlib

KEYS = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'keys')


def fail(message):
    sys.exit('verify-apk: ' + message)


def streams(data):
    """Split concatenated gzip streams into (raw bytes, decompressed bytes)."""
    out = []
    while data:
        z = zlib.decompressobj(wbits=31)
        try:
            plain = z.decompress(data) + z.flush()
        except zlib.error:
            fail('corrupt file')
        if not z.eof:
            fail('truncated file')
        used = len(data) - len(z.unused_data)
        out.append((data[:used], plain))
        data = data[used:]
    return out


def members(plain):
    with tarfile.open(fileobj=io.BytesIO(plain), mode='r:') as tar:
        return {m.name: tar.extractfile(m).read() for m in tar if m.isfile()}


def signed_index(path):
    with open(path, 'rb') as f:
        parts = streams(f.read())
    if len(parts) != 2:
        fail('unexpected index layout')
    for name, signature in members(parts[0][1]).items():
        if not name.startswith('.SIGN.RSA.'):
            continue
        key = os.path.join(KEYS, os.path.basename(name[len('.SIGN.RSA.'):]))
        if not os.path.exists(key):
            fail('index is signed by an unknown key: ' + os.path.basename(key))
        with tempfile.NamedTemporaryFile() as sig:
            sig.write(signature)
            sig.flush()
            r = subprocess.run(['openssl', 'dgst', '-sha1', '-verify', key, '-signature', sig.name],
                               input=parts[1][0], capture_output=True)
        if r.returncode != 0:
            fail('BAD index signature')
        return members(parts[1][1])['APKINDEX'].decode()
    fail('index has no RSA signature')


def entry(index, package):
    for block in index.split('\n\n'):
        fields = dict(line.split(':', 1) for line in block.splitlines() if ':' in line)
        if fields.get('P') == package:
            return fields
    fail('package %s is not in the index' % package)


def check_package(fields, path):
    with open(path, 'rb') as f:
        parts = streams(f.read())
    if len(parts) != 3:
        fail('unexpected package layout')
    control, data = parts[1], parts[2]
    expected = 'Q1' + base64.b64encode(hashlib.sha1(control[0]).digest()).decode()
    if fields.get('C') != expected:
        fail('package does not match the signed index')
    info = members(control[1])['.PKGINFO'].decode()
    datahash = [l.split('=', 1)[1].strip() for l in info.splitlines() if l.startswith('datahash')]
    if datahash != [hashlib.sha256(data[0]).hexdigest()]:
        fail('package content is corrupt or was altered')


if __name__ == '__main__':
    if len(sys.argv) == 4 and sys.argv[1] == 'index':
        print(entry(signed_index(sys.argv[2]), sys.argv[3])['V'])
    elif len(sys.argv) == 5 and sys.argv[1] == 'package':
        check_package(entry(signed_index(sys.argv[2]), sys.argv[3]), sys.argv[4])
    else:
        fail('usage: verify-apk.py index INDEX PACKAGE | package INDEX PACKAGE FILE')
