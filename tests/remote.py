"""Black-box tests for mbs server, SSH bridge, TUI and workers. No network or API calls."""
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unittest

MBS = str(Path(sys.argv.pop(1)).resolve()) if len(sys.argv) > 1 else "target/debug/mbs"
CODEX = r"""
test "$1" != app-server || { touch "$ROOT/probed"; exit 2; }
cat >>"$ROOT/prompts"
echo "$*" >>"$ROOT/codex.args"
echo '{"type":"thread.started","thread_id":"server-session"}'
while test -f "$ROOT/pause-codex"; do sleep 0.05; done
echo '{"type":"item.completed","item":{"type":"agent_message","text":"server says hello"}}'
"""
AGY = r"""
case "$*" in *--input-format*) touch "$ROOT/probed"; exit 2 ;; esac
pwd -P >>"$ROOT/agy.cwd"
echo "$*" >>"$ROOT/agy.args"
echo '{"event":"init","conversation_id":"worker-session"}'
echo '{"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"你好"}}'
while test -f "$ROOT/pause-agy"; do sleep 0.05; done
echo '{"event":"result","result":{"response":"worker says hello"}}'
"""
SSH = r"""
for arg; do cmd=$arg; done
case "$*" in *"ClearAllForwardings=yes"*) ;; *) exit 10 ;; esac
export MBS_HOME="$ROOT/server-home"
exec /bin/sh -c "$cmd"
"""


def wait_for(check):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.04)
    raise AssertionError(f"Timed out waiting for {check}")


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


class Remote(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(dir="/tmp")
        self.addCleanup(temp.cleanup)
        self.root = root = Path(temp.name).resolve()
        for name in ["server-home", "project", "laptop", "bin"]:
            (root / name).mkdir()
        for name, body in [("codex", CODEX), ("agy", AGY), ("ssh", SSH)]:
            exe = root / "bin" / name
            exe.write_text("#!/bin/sh\nset -eu\n" + body)
            exe.chmod(0o755)
        (root / "bin" / "mbs").symlink_to(MBS)
        self.env = dict(PATH=f"{root}/bin:/usr/bin:/bin", ROOT=str(root),
                        HOME=str(root), TERM="xterm-256color", LANG="en_US.UTF-8",
                        MBS_HOME=str(root / "client-home"), TOKIO_WORKER_THREADS="2")
        self.server_env = dict(self.env, MBS_HOME=str(root / "server-home"))
        self.start_server()

    def spawn(self, *args, env=None, **kwargs):
        proc = subprocess.Popen([MBS, *args], env=env or self.env, cwd=self.root, **kwargs)
        self.addCleanup(stop, proc)
        return proc

    def start_server(self, *options):
        self.server = self.spawn("-C", "project", "server", *options, env=self.server_env)
        wait_for(lambda: (self.root / "server-home/server/mbs.sock").exists())

    def worker(self, path="laptop"):
        worker = self.spawn("worker", "mac", "--host", "test", "-C", path, "--agents", "agy")
        wait_for(lambda: "mac" in self.remote("workers"))
        return worker

    def remote(self, *args, error=False):
        proc = subprocess.run([MBS, "remote", "--host", "test", *args], cwd=self.root,
                              env=self.env, capture_output=True, timeout=6, text=True)
        self.assertEqual(proc.returncode != 0, error, (args, proc.stdout, proc.stderr))
        return (proc.stderr if error else proc.stdout).strip()

    def new(self, agents="codex"):
        return self.remote("new", "--agents", agents)

    def show(self, room):
        return json.loads(self.remote("show", room))

    def done(self, room):
        def idle():
            view = self.show(room)
            if not view["active"] and not view["discussion"]:
                return view["room"]
        return wait_for(idle)

    def streams(self):
        for name in ("codex", "agy"):
            path = self.root / "bin" / name
            path.write_text(f"#!{sys.executable}\n" + Path(__file__).with_name("stream_cli.py").read_text())

    def events(self, name, kind):
        return [line.split()[1] for line in (self.root / f"{name}.events").read_text().splitlines()
                if line.split()[0] == kind]

    def prompts(self, provider):
        return [json.loads(s) for s in (self.root / f"{provider}.prompts").read_text().splitlines()]

    def test_room_memory_snapshot(self):
        self.streams()
        self.worker()
        room = self.new("codex,agy@mac")
        path = Path(self.remote("send", room, "/memory path"))
        self.assertEqual(path.parent, self.root / "server-home/server/rooms")
        self.assertFalse(path.exists())
        self.remote("send", room, "/remember decision 本轮固定版本 v42")
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.done(room)["messages"], [])
        self.assertIn("v42", self.remote("send", room, "/memory"))
        self.remote("send", room, "/remember decision 本轮固定版本 v42", error=True)
        hold = self.root / "hold-agy"
        hold.touch()
        self.remote("send", room, "/blind verify")
        wait_for(lambda: set(self.show(room)["active"]) == {"agy"})
        self.remote("send", room, "/remember premature", error=True)
        path.write_text("# 新版本\n- update v43\n")
        hold.unlink()
        self.done(room)
        self.remote("send", room, "again")
        self.done(room)
        for name in ("codex", "agy"):
            initial, review, updated = self.prompts(name)
            self.assertIn("v42", initial)
            self.assertNotIn("Room memory", review)
            self.assertNotIn("v43", review)
            self.assertIn("update v43", updated)
            self.assertNotIn("v42", updated)
        self.remote("send", room, "/remember evidence #2")
        self.assertIn("codex done (codex #2)", path.read_text())
        self.remote("send", room, "/forget 2")
        self.assertNotIn("update v43", path.read_text())
        self.remote("send", room, "/forget 1", error=True)
        other = self.new()
        self.remote("send", other, "test isolation")
        self.done(other)
        self.assertNotIn("Room memory", self.prompts("codex")[-1])
        stop(self.server)
        self.start_server()
        self.remote("send", room, "@codex after restart")
        self.done(room)
        prompt = self.prompts("codex")[-1]
        self.assertIn("codex done (Agent-A #2)", prompt)
        self.assertNotIn("(codex #2)", prompt)

    def test_memory_limit_and_retry(self):
        self.streams()
        room = self.new()
        self.remote("send", room, "/remember rule keep logs")
        path = Path(self.remote("send", room, "/memory path"))
        before = path.read_text()
        self.remote("send", room, "/remember " + "汉" * 3000, error=True)
        self.assertEqual(path.read_text(), before)
        path.write_text("x" * 8193)
        self.remote("send", room, "bad memory", error=True)
        self.assertEqual(self.done(room)["messages"], [])
        path.write_text(before)
        crash = self.root / "crash"
        crash.touch()
        self.remote("send", room, "first")
        self.assertTrue(self.done(room)["messages"][-1]["is_error"])
        self.remote("send", room, "/remember #2", error=True)
        crash.unlink()
        self.remote("send", room, "retry")
        self.done(room)
        self.assertEqual([p.count("keep logs") for p in self.prompts("codex")], [1, 1])

    def test_anonymous_names(self):
        self.streams()
        self.worker()
        room = self.new("Einstein=codex,Newton=agy@mac")
        sessions = self.remote("send", room, "/sessions")
        self.assertIn("Einstein = Agent-A", sessions)
        self.assertIn("Newton@mac = Agent-B", sessions)
        self.remote("send", room, "/blind design")
        messages = self.done(room)["messages"]
        self.assertEqual({m["sender"] for m in messages}, {"You", "Einstein", "Newton"})
        for name, own, peer in (("codex", "A", "B"), ("agy", "B", "A")):
            first, review = self.prompts(name)
            self.assertIn(f"as 'Agent-{own}'", first)
            self.assertIn(f"Agent-{peer}", first)
            self.assertIn(f"[Agent-{peer}]:", review)
            self.assertNotIn("Einstein", first + review)
            self.assertNotIn("Newton", first + review)

        self.remote("send", room, "/remove Einstein")
        self.remote("send", room, "/add codex Einstein")
        stop(self.server)
        self.start_server()
        self.remote("send", room, "@Einstein check")
        self.assertEqual(self.done(room)["messages"][-1]["sender"], "Einstein")
        prompt = self.prompts("codex")[-1]
        self.assertIn("as 'Agent-C'", prompt)
        self.assertIn("[Agent-A]: codex done", prompt)
        self.assertIn("[Agent-B]: agy done", prompt)
        self.assertNotIn("Einstein", prompt)
        self.assertNotIn("Newton", prompt)
        self.assertEqual(len(self.prompts("agy")), 2)

    def test_blind_review(self):
        self.streams()
        self.worker()
        room = self.new("codex,agy@mac")
        self.remote("send", room, "/mode seq")
        self.remote("send", room, "/perm codex workspace")
        hold = self.root / "hold-agy"
        hold.touch()
        self.remote("send", room, "/blind design Ω")
        wait_for(lambda: len(self.show(room)["room"]["messages"]) == 2)
        self.assertEqual(set(self.show(room)["active"]), {"agy"})
        self.remote("send", room, "check retries")
        self.assertEqual(len(self.prompts("codex")), 1)
        hold.unlink()
        messages = self.done(room)["messages"]
        self.assertEqual([m.get("blind_round") for m in messages], [1, 1, None, 1, 2, 2])
        for name, peer in (("codex", "agy"), ("agy", "codex")):
            first, review = self.prompts(name)
            self.assertIn("design Ω", first)
            self.assertNotIn(peer + " done", first)
            self.assertNotIn("check retries", first)
            self.assertEqual(review.count(peer + " done"), 1)
            self.assertIn("check retries", review)
        self.remote("send", room, "/blind 1 new issue")
        self.assertEqual(len(self.done(room)["messages"]), 9)
        self.assertNotIn("agy done", self.prompts("codex")[-1])

    def test_blind_failure_and_stop(self):
        self.streams()
        self.worker()
        self.remote("send", self.new(), "/blind alone", error=True)
        room = self.new("codex,agy@mac")
        self.remote("send", room, "/blind", error=True)
        for fail in (True, False):
            hold = self.root / "hold-agy"
            hold.touch()
            crash = self.root / "crash"
            if fail:
                crash.touch()
            self.remote("send", room, "/blind check this")
            wait_for(lambda: set(self.show(room)["active"]) == {"agy"})
            if fail:
                crash.unlink()
            else:
                self.remote("stop", room)
            hold.unlink()
            msgs = self.done(room)["messages"]
            self.assertEqual(msgs[-2]["is_error"], fail)
            self.assertFalse(msgs[-1]["is_error"])
            self.assertEqual(len(msgs), 3 if fail else 6)

    def test_bidirectional(self):
        self.streams()
        self.worker()
        room = self.new("codex,agy@mac")
        self.remote("send", room, "/discuss 2 test")
        msgs = self.done(room)["messages"]
        self.assertEqual([m["text"] for m in msgs[1:]], ["codex done", "agy done"] * 2)
        other = self.new("codex,agy@mac")
        self.remote("send", other, "/discuss 1 isolated")
        self.done(other)
        for name, event in [("codex", "turn/start"), ("agy", "prompt")]:
            first, second, third = self.events(name, event)
            self.assertEqual(first, second)
            self.assertNotEqual(second, third)

    def test_interrupt_and_crash(self):
        self.streams()
        room = self.new()
        pause = self.root / "pause-codex"
        pause.touch()
        self.remote("send", room, "one")
        wait_for(lambda: self.show(room)["active"]["codex"]["text"] == "part")
        self.remote("stop", room, "--now")
        first = self.done(room)
        self.assertTrue(first["messages"][-1]["is_error"])
        self.assertEqual(len(self.events("codex", "turn/interrupt")), 1)
        pause.unlink()
        crash = self.root / "crash"
        crash.touch()
        self.remote("send", room, "two")
        failed = self.done(room)["messages"][-1]
        self.assertTrue(failed["is_error"])
        self.assertIn("part", failed["text"])
        self.assertEqual(len(self.events("codex", "turn/start")), 2)
        crash.unlink()
        self.remote("send", room, "three")
        last = self.done(room)
        self.assertEqual(last["messages"][-1]["text"], "codex done")
        self.assertEqual(last["members"][0]["session_id"], first["members"][0]["session_id"])
        self.assertEqual(len(set(self.events("codex", "thread/resume"))), 2)

    def test_idle_and_model_change(self):
        self.streams()
        stop(self.server)
        self.start_server("--agent-idle-secs", "1")
        room = self.new()
        for prompt in ["one", "two", "three"]:
            self.remote("send", room, prompt)
            self.done(room)
            if prompt == "one":
                time.sleep(1.2)
            if prompt == "two":
                self.remote("send", room, "/model codex other")
        self.assertEqual(len(set(self.events("codex", "turn/start"))), 3)
        self.assertEqual(len(self.events("codex", "thread/resume")), 2)

    def test_idle_graceful_close_and_worker_resume(self):
        self.streams()
        stop(self.server)
        self.start_server("--agent-idle-secs", "1", "--cache-rooms", "0")
        self.worker()
        room = self.new("codex,agy@mac")
        self.remote("send", room, "/discuss 1 start")
        before = self.done(room)
        original = self.events("agy", "prompt")[0]
        hold = self.root / "hold-agy"
        hold.touch()
        self.remote("send", room, "@agy keep busy")
        wait_for(lambda: len(self.events("agy", "prompt")) == 2)
        time.sleep(1.2)
        # The previous timer must not interrupt a turn in progress. The other
        # alias, on the coordinator, should independently see a clean EOF.
        self.assertFalse(self.events("agy", "eof"))
        self.assertEqual(self.events("agy", "prompt"), [original, original])
        wait_for(lambda: self.events("codex", "eof"))
        self.assertIn("agy", self.show(room)["active"])
        hold.unlink()
        self.assertFalse(self.done(room)["messages"][-1]["is_error"])
        self.assertEqual(wait_for(lambda: self.events("agy", "eof")), [original])
        self.remote("send", room, "/discuss 1 continue")
        after = self.done(room)
        self.assertEqual([m["session_id"] for m in before["members"]],
                         [m["session_id"] for m in after["members"]])
        self.assertNotEqual(self.events("agy", "prompt")[-1], original)
        self.assertEqual(len(self.events("codex", "thread/resume")), 1)
        self.assertFalse(any(m["is_error"] for m in after["messages"]))

    def test_idle_unresponsive_child_is_reaped(self):
        self.streams()
        stop(self.server)
        self.start_server("--agent-idle-secs", "1")
        (self.root / "ignore-eof").touch()
        room = self.new()
        self.remote("send", room, "one")
        self.done(room)
        pid = int(wait_for(lambda: self.events("codex", "eof"))[0])

        def exited():
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return True
            return False

        wait_for(exited)
        self.assertFalse(self.done(room)["messages"][-1]["is_error"])

    def test_force_oneshot(self):
        stop(self.server)
        self.start_server("--agent-idle-secs", "0")
        self.worker()
        room = self.new("codex,agy@mac")
        self.remote("send", room, "/discuss 2 test")
        self.assertEqual(len(self.done(room)["messages"]), 5)
        self.assertFalse((self.root / "probed").exists())
        self.assertEqual(len((self.root / "codex.args").read_text().splitlines()), 2)
        self.assertIn("--resume worker-session", (self.root / "agy.args").read_text())

    def test_rooms(self):
        self.worker()
        room = self.new("codex,review=agy@mac")
        other = self.new("agy@mac")
        pause = self.root / "pause-codex"
        pause.touch()
        self.remote("send", room, "/discuss 2 测试")
        self.assertIn("codex", self.show(room)["active"])
        self.remote("send", room, "human comment")
        self.remote("send", other, "@agy separate")
        self.assertEqual(len(self.done(other)["messages"]), 2)
        self.assertIn("review@mac", self.remote("list"))
        pause.unlink()
        result = self.done(room)
        self.assertEqual([m["sender"] for m in result["messages"]],
                         ["You", "You", "codex", "review", "codex", "review"])
        self.assertEqual([m["session_id"] for m in result["members"]],
                         ["server-session", "worker-session"])
        self.assertIn("resume --json server-session", (self.root / "codex.args").read_text())
        self.assertIn(str(self.root / "project"), (self.root / "codex.args").read_text())
        args = (self.root / "agy.args").read_text()
        self.assertIn("--resume worker-session", args)
        self.assertIn("human comment", args)
        self.assertEqual(set((self.root / "agy.cwd").read_text().splitlines()),
                         {str(self.root / "laptop")})
        self.assertFalse(list((self.root / "client-home").rglob("*.json")))
        stop(self.server)
        self.start_server()
        self.assertEqual(self.done(room), result)
        wait_for(lambda: "mac" in self.remote("workers"))
        self.remote("send", room, "@review continue")
        self.assertEqual(self.done(room)["messages"][-1]["text"], "worker says hello")

    def test_subscribers(self):
        self.worker()
        room = self.new("agy@mac")

        def subscribe():
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self.addCleanup(sock.close)
            sock.settimeout(5)
            sock.connect(str(self.root / "server-home/server/mbs.sock"))
            stream = sock.makefile("rb")
            self.addCleanup(stream.close)
            self.assertEqual(json.loads(stream.readline()), {"Hello": 1})
            sock.sendall(json.dumps({"Open": {"id": room, "new": None}}).encode() + b"\n")

            def view():
                return json.loads(stream.readline())["View"]
            return view

        early = subscribe()
        self.assertTrue(early()["reset"])
        pause = self.root / "pause-agy"
        pause.touch()
        self.remote("send", room, "/discuss 1 first")
        messages = []
        while True:
            frame = early()
            self.assertFalse(frame["reset"])
            messages.extend(frame["room"]["messages"])
            if frame["active"]["agy"]["text"] == "你好":
                break
        late = subscribe()
        snapshot = late()
        self.assertTrue(snapshot["reset"])
        self.assertEqual(snapshot["active"]["agy"]["text"], "你好")
        self.assertEqual(snapshot["room"]["messages"], messages)
        self.remote("send", room, "second")
        for read in [early, late]:
            while True:
                frame = read()
                if frame["room"]["messages"]:
                    break
            self.assertEqual([m["text"] for m in frame["room"]["messages"]], ["second"])
            self.assertEqual(frame["prefixes"]["agy"], len("你好".encode()))
            self.assertEqual(frame["active"]["agy"]["text"], "")
        pause.unlink()
        self.done(room)

    def test_eviction_and_background_turn(self):
        stop(self.server)
        self.start_server("--cache-rooms", "1")
        room = self.new()
        pause = self.root / "pause-codex"
        pause.touch()
        self.remote("send", room, "first")
        wait_for(lambda: self.show(room)["room"]["members"][0]["session_id"])
        for _ in range(3):
            self.new()
        self.assertIn("codex", self.show(room)["active"])
        pause.unlink()
        original = self.done(room)
        self.new()
        self.new()
        self.assertEqual(original, self.done(room))
        self.remote("send", room, "second")
        restored = self.done(room)
        self.assertEqual(len(restored["messages"]), 4)
        self.assertEqual((self.root / "prompts").read_text().count("first"), 1)
        log = self.root / f"server-home/server/rooms/{room}.jsonl"
        self.assertEqual([json.loads(line)["seq"] for line in log.read_text().splitlines()],
                         [1, 2, 3, 4])
        stop(self.server)
        self.start_server()
        self.assertIn(room, self.remote("list"))
        self.assertEqual(self.done(room), restored)

    def test_server_shutdown(self):
        room = self.new()
        (self.root / "pause-codex").touch()
        self.remote("send", room, "/discuss 3 test")
        wait_for(lambda: self.show(room)["room"]["members"][0]["session_id"])
        stop(self.server)
        self.start_server()
        saved = self.done(room)
        self.assertTrue(saved["messages"][-1]["is_error"])
        self.assertEqual(saved["members"][0]["session_id"], "server-session")
        self.assertEqual(len((self.root / "codex.args").read_text().splitlines()), 1)

    def test_stopping(self):
        self.worker()
        room = self.new("agy@mac,codex")
        pause = self.root / "pause-agy"
        for hard in [False, True]:
            pause.touch()
            self.remote("send", room, "/discuss 3 test")
            wait_for(lambda: self.show(room)["active"]["agy"]["text"] == "你好")
            self.remote("stop", room)
            self.assertIn("agy", self.show(room)["active"])
            if hard:
                self.remote("stop", room, "--now")
            else:
                pause.unlink()
            msg = self.done(room)["messages"][-1]
            self.assertEqual(msg["sender"], "agy")
            self.assertEqual(msg["is_error"], hard)
        self.assertFalse((self.root / "codex.args").exists())

    def test_worker_loss(self):
        worker = self.worker()
        room = self.new("agy@mac")
        self.remote("send", room, "/exec agy workspace test")
        self.assertTrue(self.done(room)["messages"][-1]["is_error"])
        self.assertFalse((self.root / "agy.args").exists())
        pause = self.root / "pause-agy"
        pause.touch()
        self.remote("send", room, "test")
        wait_for(lambda: self.show(room)["active"]["agy"]["text"])
        stop(worker)
        self.assertTrue(self.done(room)["messages"][-1]["is_error"])
        wait_for(lambda: not self.remote("workers"))
        pause.unlink()
        self.remote("send", room, "offline")
        self.assertTrue(self.done(room)["messages"][-1]["is_error"])
        self.worker("project")
        self.remote("send", room, "wrong directory")
        self.assertTrue(self.done(room)["messages"][-1]["is_error"])
        self.assertEqual(len((self.root / "agy.cwd").read_text().splitlines()), 1)

    def test_private_socket(self):
        directory = self.root / "server-home/server"
        self.assertEqual(directory.stat().st_mode & 0o777, 0o700)
        duplicate = self.spawn("server", env=self.server_env, stderr=subprocess.DEVNULL)
        self.assertNotEqual(duplicate.wait(timeout=4), 0)
        self.assertIn("offline", self.remote("new", "--agents", "agy@missing", error=True))
        room = self.new()
        self.remote("send", room, "/attach codex previous")
        self.remote("send", room, "test")
        self.done(room)
        self.assertIn("resume --json previous", (self.root / "codex.args").read_text())

    def test_tui(self):
        room = self.new()
        master, slave = pty.openpty()
        self.addCleanup(os.close, master)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
        tui = self.spawn("connect", "test", "--room", room, "--remote-bin", MBS,
                         stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
        os.close(slave)

        def expect(text):
            output = bytearray()

            def read():
                if select.select([master], [], [], 0.1)[0]:
                    output.extend(os.read(master, 65536))
                return text.encode() in output
            wait_for(read)

        expect(room)
        os.write(master, b"/rooms\r")
        expect("Server rooms")
        os.write(master, b"\r")
        stop(self.server)
        expect("Reconnecting")
        self.start_server()
        self.remote("send", room, "afterrestart")
        expect("afterrestart")
        self.done(room)
        pause = self.root / "pause-codex"
        pause.touch()
        os.write(master, b"/discuss 2 detached\r\x11")
        expect("Detached from room")
        self.assertEqual(tui.wait(timeout=4), 0)
        self.assertTrue(self.show(room)["active"])
        pause.unlink()
        self.assertEqual(self.done(room)["messages"][-1]["text"], "server says hello")


if __name__ == "__main__":
    unittest.main(verbosity=2)
