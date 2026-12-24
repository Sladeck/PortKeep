"""The web server of the tests: python3 web.py PORT

Not `python3 -m http.server`: that one looks up the name of its address before it listens,
which takes longer than a test waits on a machine where the lookup is slow.
"""

import socketserver
import sys
from http.server import SimpleHTTPRequestHandler


class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


Server(("127.0.0.1", int(sys.argv[1])), SimpleHTTPRequestHandler).serve_forever()
