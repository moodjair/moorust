"""A fake network printer for the print tests: IPP over HTTP, nothing is printed.

It answers Get-Printer-Attributes like a driverless PDF printer, takes Print-Job (and
Create-Job + Send-Document) and keeps the documents it was sent in `jobs`.
"""
import http.server
import struct
import threading

OPS = {0x0002: 'Print-Job', 0x0004: 'Validate-Job', 0x0005: 'Create-Job', 0x0006: 'Send-Document',
       0x0009: 'Get-Job-Attributes', 0x000a: 'Get-Jobs', 0x000b: 'Get-Printer-Attributes'}


def attribute(tag, name, value):
    return struct.pack('>BH', tag, len(name)) + name.encode() + struct.pack('>H', len(value)) + value


def text(tag, name, value):
    return attribute(tag, name, value.encode())


def integer(tag, name, value):
    return attribute(tag, name, struct.pack('>i', value))


def parse(body):
    """(operation, request id, {name: first value as bytes}, the document after the attributes)."""
    op, request_id = struct.unpack('>HI', body[2:8])
    at, attrs = 8, {}
    while body[at] != 3:
        tag = body[at]
        at += 1
        if tag <= 0x0f:
            continue
        n = struct.unpack('>H', body[at:at + 2])[0]
        name = body[at + 2:at + 2 + n].decode()
        at += 2 + n
        m = struct.unpack('>H', body[at:at + 2])[0]
        attrs.setdefault(name, body[at + 2:at + 2 + m])
        at += 2 + m
    return op, request_id, attrs, body[at + 1:]


class Printer:
    """`Printer().url` is where it listens; `jobs` has (title, format, document) per job."""

    def __init__(self, formats=('application/pdf', 'image/jpeg', 'image/urf'), accepting=True):
        self.jobs = []
        self.requests = []
        self.formats = formats
        self.accepting = accepting
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = 'HTTP/1.1'

            def log_message(self, *args):
                pass

            def do_POST(self):
                if self.headers.get('Transfer-Encoding') == 'chunked':
                    body = b''
                    while True:
                        size = int(self.rfile.readline().split(b';')[0], 16)
                        if not size:
                            self.rfile.readline()
                            break
                        body += self.rfile.read(size)
                        self.rfile.readline()
                else:
                    body = self.rfile.read(int(self.headers.get('Content-Length', 0)))
                answer = outer.answer(body)
                self.send_response(200)
                self.send_header('Content-Type', 'application/ipp')
                self.send_header('Content-Length', str(len(answer)))
                self.end_headers()
                self.wfile.write(answer)

        self.server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.port = self.server.server_port
        self.url = 'ipp://127.0.0.1:%d/ipp/print' % self.port
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def answer(self, body):
        op, request_id, attrs, document = parse(body)
        self.requests.append(OPS.get(op, hex(op)))
        head = struct.pack('>BBHI', 2, 0, 0, request_id) + b'\x01'
        head += text(0x47, 'attributes-charset', 'utf-8') + text(0x48, 'attributes-natural-language', 'en')
        out = head
        if op == 0x000b:
            out += b'\x04' + text(0x42, 'printer-name', 'Fake') + text(0x41, 'printer-make-and-model', 'Fake Laser 9000')
            out += integer(0x23, 'printer-state', 3) + attribute(0x22, 'printer-is-accepting-jobs', bytes([self.accepting]))
            out += text(0x44, 'printer-state-reasons', 'none')
            for i, f in enumerate(self.formats):
                out += text(0x49, 'document-format-supported' if not i else '', f)
            out += text(0x44, 'media-default', 'iso_a4_210x297mm')
            out += text(0x44, 'media-supported', 'iso_a4_210x297mm') + text(0x44, '', 'na_letter_8.5x11in')
            out += text(0x44, 'sides-supported', 'one-sided') + text(0x44, '', 'two-sided-long-edge')
            out += text(0x44, 'print-color-mode-supported', 'color') + text(0x44, '', 'monochrome')
            out += attribute(0x22, 'color-supported', b'\x01') + attribute(0x22, 'page-ranges-supported', b'\x01')
            out += attribute(0x33, 'copies-supported', struct.pack('>ii', 1, 99))
        elif op in (0x0002, 0x0005, 0x0006):
            if op != 0x0005:
                self.jobs.append((attrs.get('job-name', b'').decode(), attrs.get('document-format', b'').decode(), document))
            out += b'\x02' + integer(0x21, 'job-id', len(self.jobs)) + integer(0x23, 'job-state', 9)
        return out + b'\x03'

    def close(self):
        self.server.shutdown()
