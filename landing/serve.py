#!/usr/bin/env python3
"""正式官网本地预览：强制 text/* 带 charset=utf-8。用法：python3 serve.py [端口]（默认 8232）"""
import http.server
import os
import socketserver
import sys

DIR = os.path.dirname(os.path.abspath(__file__))
PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 8232


class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=DIR, **kwargs)

    def guess_type(self, path):
        ct = super().guess_type(path)
        if 'charset=' not in ct and (ct.startswith('text/') or ct in
                                      ('application/javascript', 'application/json', 'image/svg+xml')):
            ct += '; charset=utf-8'
        return ct

    def log_message(self, fmt, *args):
        pass


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


if __name__ == '__main__':
    with Server(('0.0.0.0', PORT), Handler) as httpd:
        print(f'landing on http://0.0.0.0:{PORT}/  (dir={DIR})', flush=True)
        httpd.serve_forever()
