
import socket, struct, sys, time
port = int(sys.argv[1])
rnd = int(sys.argv[2])

def recv_exact(s, n):
    b = bytearray()
    while len(b) < n:
        c = s.recv(n - len(b))
        if not c: raise EOFError()
        b.extend(c)
    return bytes(b)

def query(s, sql):
    p = sql.encode() + b"\x00"
    s.sendall(b"Q" + struct.pack("!I", 4 + len(p)) + p)
    rows, err = [], None
    while True:
        h = recv_exact(s, 5)
        tag = h[0:1]
        ln = struct.unpack("!I", h[1:5])[0]
        body = recv_exact(s, ln - 4) if ln > 4 else b""
        if tag == b"D":
            nc = struct.unpack("!H", body[0:2])[0]
            pos = 2; row = []
            for _ in range(nc):
                fl = struct.unpack("!i", body[pos:pos+4])[0]; pos += 4
                row.append(None if fl < 0 else body[pos:pos+fl].decode())
                if fl >= 0: pos += fl
            rows.append(row)
        elif tag == b"E":
            err = body.decode(errors="replace")
        elif tag == b"Z":
            return rows, err

s = socket.create_connection(("127.0.0.1", port), timeout=10.0)
s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
body = b"\x00\x03\x00\x00user\x00postgres\x00database\x00dovetail\x00\x00"
s.sendall(struct.pack("!I", 4 + len(body)) + body)
# consume startup until ReadyForQuery
while True:
    h = recv_exact(s, 5)
    ln = struct.unpack("!I", h[1:5])[0]
    if ln > 4: recv_exact(s, ln - 4)
    if h[0:1] == b"Z": break

if rnd == 1:
    _, e = query(s, "CREATE TABLE IF NOT EXISTS reset_t (id BIGINT PRIMARY KEY, rnd BIGINT, val BIGINT);")
    if e:
        print("ERR " + e, flush=True); sys.exit(2)

base_id = rnd * 100000
for seq in range(1, 20000):
    rid = base_id + seq
    _, e = query(s, f"INSERT INTO reset_t VALUES ({rid}, {rnd}, {rid * 7});")
    if e:
        print("ERR " + e, flush=True); sys.exit(3)
    print(f"ACK {rid}", flush=True)
    if seq % 10 == 0:
        _, e = query(s, "CHECKPOINT;")
        if e:
            print("ERR " + e, flush=True); sys.exit(4)
        print(f"CKPT {seq}", flush=True)
    time.sleep(0.005)
