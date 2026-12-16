# mp_https_probe: scriptable HTTPS discriminator for DragOS.
# Exercises DNS (getaddrinfo AF_UNSPEC) -> TCP connect (getaddrinfo
# sockaddr, MicroPython-style) -> TLS handshake (ssl.wrap_socket,
# connect-first) -> HTTP/1.0 GET example.com. Host-verified pattern;
# in-guest this separates kernel network/TLS faults from Firefox's
# process model with near-instant iteration.
import socket
import ssl
import sys

HOST = "example.com"
PORT = 443

err = None
ok = False
for fam, typ, proto, canon, sa in socket.getaddrinfo(HOST, PORT):
    try:
        s = socket.socket(fam, typ, proto)
        s.settimeout(10)
        s.connect(sa)
        print("MP_TCP_OK fam=", fam)
        ss = ssl.wrap_socket(s, server_hostname=HOST)
        print("MP_WRAP_OK fam=", fam)
        ss.write(b"GET / HTTP/1.0\r\nHost: example.com\r\n\r\n")
        line = ss.readline()
        print("MP_TLS_OK", line.strip())
        data = b""
        try:
            while len(data) < 8192:
                chunk = ss.read(1024)
                if not chunk:
                    break
                data += chunk
        except Exception as e:
            print("MP_READ_PARTIAL", repr(e))
        if b"Example Domain" in data:
            print("MP_BODY_OK len=", len(data))
        else:
            print("MP_BODY_MISS len=", len(data))
        ss.close()
        ok = True
        break
    except Exception as e:
        err = e
        print("MP_TRY_FAIL fam=", fam, repr(e))

if not ok:
    print("MP_TLS_FAIL", repr(err))
    sys.stdout.flush()
    raise SystemExit(1)
print("MP_DONE")
