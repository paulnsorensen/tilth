"""Concurrent writers must check the same live bytes they eventually replace."""
import os
import re
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack

import harness


class ConcurrentWrites(unittest.TestCase):
    def setUp(self):
        # Enough syntax to overlap two real Tree-sitter rewrites even on a fast host.
        self.source = (
            "fn alpha() { mark_a(1); }\n\n// independent\n\nfn beta() { mark_b(2); }\n"
            + "".join(f"fn filler_{i}() {{}}\n" for i in range(1500))
        )
        self.cwd = harness.git_fixture(self, {"shared.rs": self.source})
        self.path = self.cwd / "shared.rs"
        self.servers = []
        for name in ("left", "right"):
            env = dict(os.environ, XDG_STATE_HOME=str(self.cwd / ".git" / name),
                       XDG_CACHE_HOME=str(self.cwd / ".git" / "cache"))
            server = harness.Server(env=env)
            self.addCleanup(server.close)
            self.servers.append(server)

    def race(self, second):
        barrier = threading.Barrier(2, timeout=10)

        def rewrite(server, path, old, new):
            read = server.call("tilth_read", {"cwd": str(self.cwd), "paths": [path + "#1-5"]})
            tag = re.search(r"#([0-9A-F]{4})\]", harness.tool_result_text(read))[1]
            op = {"op": "rewrite", "pattern": old + "($X)", "rewrite": new + "($X)", "count": 1}
            barrier.wait()
            return server.call("tilth_write", {
                "cwd": str(self.cwd), "edits": [{"path": path, "tag": tag, "ops": [op]}],
            })

        with ThreadPoolExecutor(2) as pool:
            a = pool.submit(rewrite, self.servers[0], "./shared.rs", "mark_a", "done_a")
            b = pool.submit(rewrite, self.servers[1], str(self.path), second, "done_b")
            return a.result(), b.result()

    def test_disjoint_rewrites_both_survive(self):
        for response in self.race("mark_b"):
            self.assertFalse(harness.tool_is_error(response), response)
            self.assertIn("\napplied", harness.tool_result_text(response))
        self.assertEqual(self.path.read_text(), self.source.replace("mark_", "done_"))

    def test_conflicting_rewrites_cannot_both_succeed(self):
        replies = self.race("mark_a")
        self.assertEqual(sum(map(harness.tool_is_error, replies)), 1, replies)
        winner = "done_b" if harness.tool_is_error(replies[0]) else "done_a"
        self.assertEqual(self.path.read_text(), self.source.replace("mark_a", winner))

    @unittest.skipUnless(os.name == "posix", "requires flock")
    def test_plain_line_edits_refuse_while_another_writer_holds_lock(self):
        import fcntl

        def read_tag(server):
            read = server.call("tilth_read", {"cwd": str(self.cwd), "paths": ["shared.rs#1-5"]})
            return re.search(r"#([0-9A-F]{4})\]", harness.tool_result_text(read))[1]

        def write(server, tag, op):
            return server.call("tilth_write", {
                "cwd": str(self.cwd), "edits": [{"path": "shared.rs", "tag": tag, "ops": [op]}],
            })

        left, right = self.servers
        seed = {"op": "rewrite", "pattern": "mark_a($X)", "rewrite": "mark_a($X)", "count": 1}
        seeded = write(left, read_tag(left), seed)
        self.assertFalse(harness.tool_is_error(seeded), seeded)
        tag = read_tag(left)
        self.assertEqual(tag, read_tag(right))
        edits = [
            {"op": "replace", "start": line, "end": line,
             "content": self.source.splitlines()[line - 1].replace("mark_", "done_")}
            for line in (1, 5)
        ]

        lock_dir = self.cwd / ".git" / "cache" / "tilth" / "write-locks"
        locks = list(lock_dir.glob("*.lock"))
        with ExitStack() as stack:
            # An unlocked build has no lock file and must fail at the write assertion.
            if locks:
                lock, = locks
                guard = stack.enter_context(lock.open("r+b"))
                fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with ThreadPoolExecutor(2) as pool:
                replies = [pool.submit(write, server, tag, op) for server, op in zip(self.servers, edits)]
                for reply in replies:
                    result = reply.result()
                    self.assertTrue(harness.tool_is_error(result), result)
                    self.assertIn("another writer", harness.tool_result_text(result))
            self.assertEqual(self.path.read_text(), self.source)

        for server, op in zip(self.servers, edits):
            result = write(server, tag, op)
            self.assertFalse(harness.tool_is_error(result), result)
        self.assertEqual(self.path.read_text(), self.source.replace("mark_", "done_"))


@unittest.skipUnless(os.name == "posix", "requires flock")
class LockedDestination(unittest.TestCase):
    def test_held_move_can_retry_after_contention(self):
        import fcntl

        source = "first\nsecond\nthird\n"
        cwd = harness.git_fixture(self, {"source.txt": source, "dest.txt": "old\n"})
        cache = cwd / ".git" / "cache"
        env = dict(os.environ, XDG_CACHE_HOME=str(cache), TILTH_TIMEOUT="2")
        server = harness.Server(env=env)
        self.addCleanup(server.close)

        def read_tag(path):
            result = server.call("tilth_read", {"cwd": str(cwd), "paths": [path + "#1-1"]})
            return re.search(r"#([0-9A-F]{4})\]", harness.tool_result_text(result))[1]

        def write(path, tag, *ops):
            return server.call("tilth_write", {
                "cwd": str(cwd), "edits": [{"path": path, "tag": tag, "ops": list(ops)}],
            })

        # The lock must keep its identity after unlink and through a directory alias.
        removed = write("dest.txt", read_tag("dest.txt"), {"op": "delete_file"})
        self.assertFalse(harness.tool_is_error(removed), removed)
        lock, = (cache / "tilth" / "write-locks").iterdir()
        (cwd / "alias").symlink_to(cwd, target_is_directory=True)
        name = "source.txt"
        edit = {"op": "replace", "start": 3, "end": 3, "content": "changed"}
        move = {"op": "move_file", "dest": "alias/dest.txt"}
        refusal = write(name, read_tag(name), edit, move)
        token = re.search(r"holds your edit as (H[0-9A-F]{7})", harness.tool_result_text(refusal))[1]

        with lock.open("r+b") as guard:
            fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
            busy = write(name, token)
            self.assertTrue(harness.tool_is_error(busy), busy)
            self.assertIn("another writer", harness.tool_result_text(busy))
            self.assertEqual((cwd / name).read_text(), source)
            self.assertFalse((cwd / "dest.txt").exists())
            other = write("other.txt", None, {"op": "create_file", "content": "independent\n"})
            self.assertFalse(harness.tool_is_error(other), other)

        retry = write(name, token)
        self.assertFalse(harness.tool_is_error(retry), retry)
        self.assertFalse((cwd / name).exists())
        self.assertEqual((cwd / "dest.txt").read_text(), "first\nsecond\nchanged\n")
