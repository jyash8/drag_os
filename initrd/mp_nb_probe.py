# mp_nb_probe: nonblocking recv/poll semantics discriminator.
# NSS/NSPR drives TLS handshake + HTTP/2 preface reads on NONBLOCKING
# sockets: reads must yield EAGAIN (WOULD_BLOCK) when no data is
# ready, data when ready, and b'' ONLY at real EOF. FF's first
# post-handshake Http2 ReadSegments returned NS_ERROR_FAILURE where
# WOULD_BLOCK or data was expected -- this probe reproduces the
# exact transitions (idle -> data -> drained -> EOF) in-guest.
# Part 3 (keep-alive) checks the FF-shaped failure: poll HUP bits or
# EOF returns while the peer connection is still OPEN.
import socket
import select


def nb_recv(s, label):
    try:
        r = s.recv(64)
        print(label, "RET", repr(r))
        return r
    except OSError as e:
        print(label, "ERR", e.errno, repr(e))
        return None


def first_addr(host, port):
    return socket.getaddrinfo(host, port, socket.AF_INET, socket.SOCK_STREAM)[0][-1]


# --- TCP 443: connected but idle (TLS server sends nothing first) ----
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.connect(first_addr("example.com", 443))
print("MP_TCP_CONNECTED")
s.setblocking(False)
nb_recv(s, "MP_TCP_EMPTY")
pt = select.poll()
pt.register(s, select.POLLIN)
print("MP_TCP_POLL_EMPTY", [(ev) for (sk, ev) in pt.poll(200)])
s.close()

# --- TCP 80: request/response, nonblock drain-to-EOF ------------------
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.settimeout(10)
s.connect(first_addr("example.com", 80))
s.sendall(b"GET / HTTP/1.0\r\nHost: example.com\r\n\r\n")
print("MP_HTTP_SENT")
s.setblocking(False)
p = select.poll()
p.register(s, select.POLLIN)
total = 0
chunks = 0
status = b""
outcome = "none"
for _outer in range(60):
    evs = p.poll(3000)
    if not evs:
        outcome = "poll_timeout"
        break
    ev = evs[0][1]
    if ev & ~select.POLLIN:
        print("MP_DRAIN_EVENT", ev)
    # drain until EAGAIN or EOF
    while True:
        try:
            data = s.recv(256)
        except OSError as e:
            if e.errno in (11, 110):
                outcome = "eagain_between_segments"
                break
            outcome = "err_" + str(e.errno)
            print("MP_DRAIN_ERR", repr(e))
            break
        if data == b"":
            outcome = "eof"
            break
        chunks += 1
        total += len(data)
        if not status:
            status = data.split(b"\n")[0].strip()
        if outcome == "eagain_between_segments":
            outcome = "data_after_eagain"
    if outcome in ("eof", "poll_timeout") or outcome.startswith("err"):
        break
    if outcome == "data_after_eagain":
        outcome = "none"  # continue outer poll loop
print("MP_DRAIN_OUTCOME", outcome)
print("MP_DRAIN_TOTAL", total, "CHUNKS", chunks)
print("MP_HTTP_STATUS", status)
s.close()

# --- TCP 80 HTTP/1.1 keep-alive: NO HUP/EOF while peer stays open -----
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.settimeout(10)
s.connect(first_addr("example.com", 80))
s.sendall(
    b"GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive\r\n\r\n"
)
print("MP_KA_SENT")
s.setblocking(False)
pk = select.poll()
pk.register(s, select.POLLIN)
evs = pk.poll(3000)
print("MP_KA_EVENT", evs[0][1] if evs else "none")
total = 0
outcome = "none"
for _outer in range(60):
    while True:
        try:
            data = s.recv(256)
        except OSError as e:
            if e.errno in (11, 110):
                outcome = "eagain_drained"
                break
            outcome = "err_" + str(e.errno)
            break
        if data == b"":
            outcome = "EOF_OPEN_CONN"
            break
        total += len(data)
    if outcome != "eagain_drained":
        break
    evs = pk.poll(300)
    if not evs:
        break
    if evs[0][1] & ~select.POLLIN:
        print("MP_KA_EVENT2", evs[0][1])
print("MP_KA_OUTCOME", outcome, "TOTAL", total)
print("MP_KA_POLL_AFTER", [(ev) for (sk, ev) in pk.poll(200)])
nb_recv(s, "MP_KA_EMPTY_AFTER_DRAIN")
s.close()
print("MP_NB_DONE")
