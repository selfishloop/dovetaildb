#!/usr/bin/env python3
"""
External GCP Linux VM Hard-Reset Durability Verifier (§4C P0).

Runs on the local Windows controller OUTSIDE the GCP VM:
1. Starts dovetail-pgwire on `dovetail-bench-linux` (127.0.0.1:15499, WAL+FULL) backed by an isolated test DB.
2. Runs a lightweight writer over SSH (port 22 via IAP, zero extra firewall ports) that executes durable
   WAL+FULL INSERT transactions against 127.0.0.1:15499 and flushes `ACK <id>` to stdout strictly AFTER
   receiving `ReadyForQuery` from dovetail-pgwire.
3. The local controller reads each `ACK <id>`, persists + fsyncs it to local disk OUTSIDE the VM, and
   while writes are actively streaming in flight, issues `gcloud compute instances reset dovetail-bench-linux`.
4. Waits for VM reboot, restarts dovetail-pgwire on the recovered DB, verifies 100% of externally-recorded
   acknowledged commits survived (`acked_lost == 0`), classifies any in-flight/unacked commits separately as
   `ambiguous_inflight_recovered`, and checks `PRAGMA integrity_check == ok`.
5. Repeats for 3 independent rounds.

Caveat: GCP virtual instance reset simulates abrupt OS kernel halt / power-cut of the VM,
not physical non-volatile disk-controller write-cache loss.
"""
import json
import os
import subprocess
import sys
import threading
import time

GCLOUD = r"C:\Users\Serkan\AppData\Local\Google\Cloud SDK\google-cloud-sdk\bin\gcloud.cmd"
PROJECT = "project-4656e65b-ac18-4014-89b"
ZONE = "europe-west4-a"
VM = "dovetail-bench-linux"
REMOTE_PORT = 15499
SRVB = "/opt/dovetail-bench/recheck_10c5937/target_10c5937/release/dovetail-pgwire"
DB_PATH = "/opt/dovetail-bench/recheck_10c5937/vm_reset_test.dtdb"

REMOTE_WRITER_PY = r"""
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
"""

REMOTE_VERIFY_PY = r"""
import json, socket, struct, sys
port = int(sys.argv[1])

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

s = socket.create_connection(("127.0.0.1", port), timeout=15.0)
body = b"\x00\x03\x00\x00user\x00postgres\x00database\x00dovetail\x00\x00"
s.sendall(struct.pack("!I", 4 + len(body)) + body)
while True:
    h = recv_exact(s, 5)
    ln = struct.unpack("!I", h[1:5])[0]
    if ln > 4: recv_exact(s, ln - 4)
    if h[0:1] == b"Z": break

rows, e1 = query(s, "SELECT id, val FROM reset_t ORDER BY id;")
ic, e2 = query(s, "PRAGMA integrity_check;")
print(json.dumps({"rows": rows, "ic": ic, "e1": e1, "e2": e2}))
"""


def run_ssh(cmd, timeout=90):
    return subprocess.run(
        [GCLOUD, "compute", "ssh", VM, f"--project={PROJECT}", f"--zone={ZONE}",
         "--tunnel-through-iap", "--quiet", f"--command={cmd}"],
        capture_output=True, text=True, timeout=timeout,
    )


def wait_for_ssh(max_secs=180):
    t0 = time.time()
    while time.time() - t0 < max_secs:
        try:
            r = run_ssh("echo VM_UP", timeout=20)
            if r.returncode == 0 and "VM_UP" in r.stdout:
                return round(time.time() - t0, 2)
        except Exception:
            pass
        time.sleep(4)
    raise RuntimeError("VM did not come back up via SSH within timeout")


def start_remote_pgwire():
    cmd = (
        f"sudo systemctl stop dt-reset-srv >/dev/null 2>&1 || true; "
        f"sudo systemctl reset-failed dt-reset-srv >/dev/null 2>&1 || true; "
        f"sudo pkill -9 dovetail-pgwire >/dev/null 2>&1 || true; "
        f"sudo systemd-run --unit=dt-reset-srv "
        f"{SRVB} {DB_PATH} --host 127.0.0.1 --port {REMOTE_PORT} >/dev/null 2>&1; "
        f"for i in $(seq 1 40); do ss -tln | grep -q ':{REMOTE_PORT} ' && echo SRV_UP && exit 0; sleep 0.25; done; "
        f"sudo journalctl -u dt-reset-srv -n 20 --no-pager; exit 1"
    )
    r = run_ssh(cmd, timeout=45)
    if r.returncode != 0 or "SRV_UP" not in r.stdout:
        raise RuntimeError(f"Failed to start remote pgwire: {r.stdout} {r.stderr}")


def main():
    out_json = sys.argv[1]
    out_dir = os.path.dirname(os.path.abspath(out_json))
    os.makedirs(out_dir, exist_ok=True)

    # Upload tiny writer & verifier scripts via gcloud compute scp (zero shell-quoting risk)
    w_local = os.path.join(out_dir, "_reset_writer.py")
    v_local = os.path.join(out_dir, "_reset_verify.py")
    with open(w_local, "w", newline="\n") as f:
        f.write(REMOTE_WRITER_PY)
    with open(v_local, "w", newline="\n") as f:
        f.write(REMOTE_VERIFY_PY)
    r_scp = subprocess.run(
        [GCLOUD, "compute", "scp", w_local, v_local, f"{VM}:/tmp/",
         f"--project={PROJECT}", f"--zone={ZONE}", "--tunnel-through-iap", "--quiet"],
        capture_output=True, text=True, timeout=60,
    )
    assert r_scp.returncode == 0, f"SCP failed: {r_scp.stdout} {r_scp.stderr}"
    setup_cmd = (
        f"sudo mkdir -p /opt/dovetail-bench/recheck_10c5937 && "
        f"sudo mv /tmp/_reset_writer.py /opt/dovetail-bench/recheck_10c5937/reset_writer.py && "
        f"sudo mv /tmp/_reset_verify.py /opt/dovetail-bench/recheck_10c5937/reset_verify.py && "
        f"sudo rm -f {DB_PATH} {DB_PATH}.dtwal {DB_PATH}.dtdwb {DB_PATH}.lock {DB_PATH}.dtvacuum {DB_PATH}.dtvacuum.ready {DB_PATH}.dtspill && sudo sync"
    )
    r0 = run_ssh(setup_cmd, timeout=45)
    assert r0.returncode == 0, f"Setup failed: {r0.stderr}"

    all_acked = set()
    rounds_out = []

    for rnd in range(1, 4):
        print(f"=== VM Hard Reset Round {rnd}/3 ===", flush=True)
        start_remote_pgwire()
        ack_file_path = os.path.join(out_dir, f"vm_reset_acked_r{rnd}.txt")
        round_acked = set()
        ckpts = []
        ready_to_reset = threading.Event()

        proc = subprocess.Popen(
            [GCLOUD, "compute", "ssh", VM, f"--project={PROJECT}", f"--zone={ZONE}",
             "--tunnel-through-iap", "--quiet",
             f"--command=python3 -u /opt/dovetail-bench/recheck_10c5937/reset_writer.py {REMOTE_PORT} {rnd}"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, bufsize=1,
        )

        def reader_thread():
            with open(ack_file_path, "w") as af:
                for line in proc.stdout:
                    line = line.strip()
                    if line.startswith("CKPT "):
                        ckpts.append(line)
                    if line.startswith("ERR "):
                        print("  WRITER " + line, flush=True)
                    if line.startswith("ACK "):
                        rid = int(line.split()[1])
                        round_acked.add(rid)
                        af.write(f"{rid}\n")
                        af.flush()
                        os.fsync(af.fileno())
                        if len(round_acked) == 100:
                            ready_to_reset.set()

        rt = threading.Thread(target=reader_thread, daemon=True)
        rt.start()
        ready_to_reset.wait(timeout=60)
        assert ready_to_reset.is_set(), f"Writer did not reach 100 acks (got {len(round_acked)})"
        print(f"  Round {rnd}: {len(round_acked)} acked commits persisted externally — triggering GCP VM HARD RESET NOW...", flush=True)

        t_reset = time.time()
        r_rst = subprocess.run(
            [GCLOUD, "compute", "instances", "reset", VM, f"--project={PROJECT}", f"--zone={ZONE}", "--quiet"],
            capture_output=True, text=True, timeout=120,
        )
        assert r_rst.returncode == 0, f"VM reset failed: {r_rst.stderr}"
        try:
            proc.wait(timeout=15)
        except Exception:
            proc.kill()
        rt.join(timeout=5)

        reboot_s = wait_for_ssh(180)
        all_acked.update(round_acked)

        # Restart server on recovered DB & verify 100% acked durability + integrity_check
        start_remote_pgwire()
        rv = run_ssh(f"python3 /opt/dovetail-bench/recheck_10c5937/reset_verify.py {REMOTE_PORT}", timeout=60)
        assert rv.returncode == 0, f"Verify failed: {rv.stdout} {rv.stderr}"
        vdata = json.loads(rv.stdout.strip().splitlines()[-1])

        found = set()
        val_bad = 0
        for r in vdata["rows"]:
            rid = int(r[0])
            rv_val = int(r[1])
            found.add(rid)
            if rv_val != rid * 7:
                val_bad += 1
        acked_lost = len(all_acked - found)
        ambiguous = len(found - all_acked)
        all_acked.update(found)
        ic_ok = (vdata["e1"] is None and vdata["e2"] is None and len(vdata["ic"]) == 1 and vdata["ic"][0][0] == "ok")
        passed = (acked_lost == 0 and val_bad == 0 and ic_ok and len(round_acked) >= 100)
        rec = {
            "round": rnd,
            "status": "PASS" if passed else "FAIL",
            "round_acked_external": len(round_acked),
            "cumulative_acked": len(all_acked) - ambiguous,
            "recovered_rows": len(found),
            "checkpoints_completed": len(ckpts),
            "acked_lost": acked_lost,
            "ambiguous_inflight_recovered": ambiguous,
            "val_mismatch": val_bad,
            "integrity_ok": ic_ok,
            "reboot_and_ssh_s": reboot_s,
            "reset_elapsed_s": round(time.time() - t_reset, 2),
        }
        rounds_out.append(rec)
        print("  RESULT:", json.dumps(rec), flush=True)

    run_ssh(f"sudo systemctl stop dt-reset-srv >/dev/null 2>&1 || true; sudo pkill -9 dovetail-pgwire >/dev/null 2>&1 || true; sudo rm -f {DB_PATH} {DB_PATH}.dtwal {DB_PATH}.dtdwb {DB_PATH}.dtspill {DB_PATH}.lock")

    report = {
        "vm": VM,
        "zone": ZONE,
        "sync_mode": "WAL+FULL",
        "commit": "10c5937",
        "checkpoint_every_n_inserts": 10,
        "caveat": "GCP Compute Engine virtual instance reset simulates abrupt OS halt/crash, NOT physical NVMe volatile write-cache loss.",
        "all_pass": all(r["status"] == "PASS" for r in rounds_out),
        "rounds": rounds_out,
    }
    with open(out_json, "w") as f:
        json.dump(report, f, indent=2)
    print(f"Wrote VM hard reset report to {out_json}", flush=True)


if __name__ == "__main__":
    main()
