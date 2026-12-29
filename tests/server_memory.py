"""Reproducible RSS comparison for mbs binaries on macOS/Linux. No real providers."""
import argparse
import csv
import json
from pathlib import Path
import socket
import statistics
import subprocess
import sys
import tempfile
import time

STAMP = "2026-01-01T00:00:00Z"


def seed(directory, count, size):
    directory.mkdir(parents=True)
    directory.parent.chmod(0o700)
    members = [dict(alias=name, provider=name, seen_seqs=list(range(1, size + 1)))
               for name in ("codex", "agy")]
    messages = [dict(seq=i + 1, sender="agy", provider="agy", text="0123456789abcdef" * 128,
                     tools=[], target={"kind": "discuss"}, timestamp=STAMP, is_error=False)
                for i in range(size)]
    data = json.dumps(dict(id="00000000", title="Example", cwd=str(directory.parent.parent),
                           members=members, created_at=STAMP, updated_at=STAMP, messages=messages,
                           next_seq=size + 1, default_permission="read-only", read_only=True),
                      indent=2)
    for i in range(count):
        (directory / f"{i:08x}.json").write_text(data.replace("00000000", f"{i:08x}", 1))


def rss(pid):
    time.sleep(0.2)
    samples = []
    for _ in range(7):
        samples.append(int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(pid)])))
        time.sleep(0.05)
    return round(statistics.median(samples) / 1024, 2)


def run(binary, root, count, size, trial, writer):
    directory = root / "server/rooms"
    seed(directory, count, size)
    mock = root / "codex"
    mock.write_text("""#!/bin/sh
test "$1" != app-server || exit 2
cat >/dev/null
echo '{"type":"thread.started","thread_id":"mock"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"ok"}}'
""")
    mock.chmod(0o700)
    env = dict(HOME=str(root), MBS_HOME=str(root), PATH=f"{root}:/usr/bin:/bin")
    addr = root / "server/mbs.sock"
    start = time.monotonic()
    proc = subprocess.Popen([binary, "server"], env=env, cwd=root)
    try:
        while not addr.exists():
            if proc.poll() is not None or time.monotonic() - start > 15:
                raise RuntimeError("server not ready")
            time.sleep(0.001)
        ready = round((time.monotonic() - start) * 1000, 1)

        def record(step):
            writer.writerow([binary, trial, count, size, step, rss(proc.pid), ready])
            sys.stdout.flush()

        record("startup")
        if count < 100 or size == 0:
            return
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.connect(str(addr))
            sock.settimeout(15)
            with sock.makefile("rb") as reader:
                def send(request):
                    sock.sendall(json.dumps(request).encode() + b"\n")

                def receive():
                    result = json.loads(reader.readline())
                    if "Error" in result:
                        raise RuntimeError(result["Error"])
                    return result

                assert receive() == {"Hello": 1}
                send("List")
                assert len(receive()["Rooms"]) == count
                record("list")
                for n in range(count):
                    room_id = f"{n:08x}"
                    send({"Open": {"id": room_id, "new": None}})
                    frame = receive()["View"]
                    assert frame["reset"] and len(frame["room"]["messages"]) == size
                    if n in (0, 9, count - 1):
                        record(f"opened_{n+1}")
                for turn in range(50):
                    send({"Send": {"id": room_id, "line": "@codex verify"}})
                    ack = done = False
                    while not (ack and done):
                        reply = receive()
                        if "Ack" in reply:
                            ack = True
                        else:
                            frame = reply["View"]
                            if frame["room"]["next_seq"] == size + 2 * (turn + 1) + 1:
                                assert not frame["room"]["messages"][-1]["is_error"]
                                done = True
                record("after_50_turns")
    finally:
        proc.terminate()
        proc.wait(timeout=15)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binaries", type=Path, nargs="+")
    parser.add_argument("--trials", type=int, default=3)
    args = parser.parse_args()
    output = csv.writer(sys.stdout)
    output.writerow(["binary", "trial", "rooms", "messages_per_room", "step", "rss_mib", "ready_ms"])
    for trial in range(1, args.trials + 1):
        for rooms, messages in [(0, 0), (100, 0), (10, 500), (100, 500)]:
            for binary in args.binaries:
                with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
                    run(binary.resolve(), Path(tmp).resolve(), rooms, messages, trial, output)
