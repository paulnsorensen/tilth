"""Stdio JSON-RPC test harness for the tilth --mcp binary (search-v2 oracle)."""
import atexit
import json
import os
import selectors
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
BIN = REPO_ROOT / "target" / "debug" / "tilth"

# tilth saves seen lines under $XDG_STATE_HOME. Every server these tests start
# inherits this throwaway directory, so the suite never writes to the real home.
_STATE_HOME = tempfile.mkdtemp(prefix="tilth-test-state-")
atexit.register(shutil.rmtree, _STATE_HOME, ignore_errors=True)
os.environ["XDG_STATE_HOME"] = _STATE_HOME
os.environ["XDG_CACHE_HOME"] = os.path.join(_STATE_HOME, "cache")

WITNESS = {
    "AC-3": "Mixed per-query paths reorder/drop results or invalid batch accepted",
    "AC-4": "A deterministic fixture resolves through the wrong precedence or needs `kind",
    "AC-5": "Response invalid/missing envelope fields or leaks `routes_tried`; telemetry omits route",
    "AC-6": "Unique symbol lacks bounded core/impact, omitted deep sections lack typed continuations, or ambiguity deep-expands",
    "AC-7": "Stale edge appears, core search fails, or work survives past sub-deadline",
    "AC-8": "Profiles/worktrees share a DB, path unstable, or changed state falsely complete",
    "AC-9": "clientInfo.name ignored (today's behavior) or absent clientInfo panics/unstable key",
    "AC-10": "Any predeclared gate fails yet verdict reads pass, or verdict artifact unparseable",
    "AC-11": "Record missing required field, contains source content, or file grows unbounded",
    "AC-12": "Evaluator reports pass with a missing/`[BLOCKED]` floor or unmet threshold",
    "AC-14": "Library behavior or list behavior changes",
}


def build_if_needed():
    if not BIN.exists():
        subprocess.run(["cargo", "build", "--bin", "tilth"], cwd=REPO_ROOT, check=True)


class Mcp:
    def __init__(self, returncode, responses, stdout, stderr):
        self.returncode = returncode
        self.responses = responses
        self.stdout = stdout
        self.stderr = stderr

    def response_by_id(self, req_id):
        for r in self.responses:
            if isinstance(r, dict) and r.get("id") == req_id:
                return r
        return None

    def tool_names(self):
        for r in self.responses:
            if not isinstance(r, dict):
                continue
            result = r.get("result")
            if not isinstance(result, dict):
                continue
            tools = result.get("tools")
            if isinstance(tools, list):
                return [t["name"] for t in tools if isinstance(t, dict) and "name" in t]
        return []


def run_mcp(flags, requests, timeout=30, env=None, cwd=None):
    stdin_text = "\n".join(json.dumps(r) for r in requests) + "\n"
    try:
        proc = subprocess.run(
            [str(BIN), "--mcp", *flags],
            input=stdin_text,
            capture_output=True,
            text=True,
            timeout=timeout,
            cwd=cwd or REPO_ROOT,
            env=env,
        )
    except subprocess.TimeoutExpired as exc:
        return Mcp(returncode=-1, responses=[], stdout=exc.stdout or "", stderr=str(exc))

    responses = []
    for line in proc.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            responses.append(json.loads(line))
        except json.JSONDecodeError:
            continue

    return Mcp(returncode=proc.returncode, responses=responses, stdout=proc.stdout, stderr=proc.stderr)


def initialize_request(req_id=1, client_info=None):
    params = {}
    if client_info is not None:
        params["clientInfo"] = client_info
    return {"jsonrpc": "2.0", "id": req_id, "method": "initialize", "params": params}


def tools_list_request(req_id=2):
    return {"jsonrpc": "2.0", "id": req_id, "method": "tools/list", "params": {}}


def tools_call_request(req_id, name, arguments):
    return {
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    }


def tool_result_text(response):
    return response["result"]["content"][0]["text"]


def tool_is_error(response):
    return response["result"].get("isError", False)


def estimate_tokens(payload):
    """Mirror `crate::types::estimate_tokens` on the compact JSON of `payload`."""
    text = json.dumps(payload, ensure_ascii=False, separators=(",", ":"))
    return (len(text.encode()) + 3) // 4


def git_fixture(test, files):
    """Make a git repository with `files` for one test and return its path.

    `test.addCleanup` removes the directory after the test.
    """
    build_if_needed()
    tmp = tempfile.TemporaryDirectory()
    test.addCleanup(tmp.cleanup)
    cwd = Path(tmp.name)
    subprocess.run(["git", "init", "-q"], cwd=cwd, check=True)
    for name, text in files.items():
        (cwd / name).write_text(text)
    return cwd


def search_call(cwd, entries, budget=4000):
    """Send one `tilth_search` call after `initialize` and return its response."""
    return run_mcp([], [
        initialize_request(1),
        tools_call_request(2, "tilth_search", {
            "cwd": str(cwd), "queries": entries, "budget": budget,
        }),
    ]).response_by_id(2)


class Server:
    """One `tilth --mcp` process: the server of one agent session.

    Each call waits at most `timeout` seconds, so a hung server fails the test
    instead of hanging it.
    """

    def __init__(self, env=None, cwd=None, timeout=30):
        self.timeout = timeout
        self.next_id = 1
        self.pending = bytearray()
        self.proc = subprocess.Popen(
            [str(BIN), "--mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            env=env,
            cwd=cwd or REPO_ROOT,
        )
        self.selector = selectors.DefaultSelector()
        self.selector.register(self.proc.stdout, selectors.EVENT_READ)
        self.request(initialize_request(self.next_id))

    def request(self, request):
        self.proc.stdin.write((json.dumps(request) + "\n").encode())
        self.proc.stdin.flush()
        deadline = time.monotonic() + self.timeout
        while b"\n" not in self.pending:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not self.selector.select(remaining):
                raise TimeoutError(f"MCP response timed out for {request['id']}")
            chunk = os.read(self.proc.stdout.fileno(), 65536)
            if not chunk:
                raise EOFError(f"MCP closed before response {request['id']}")
            self.pending.extend(chunk)
        line, _, rest = self.pending.partition(b"\n")
        self.pending = bytearray(rest)
        return json.loads(line)

    def call(self, name, arguments):
        self.next_id += 1
        return self.request(tools_call_request(self.next_id, name, arguments))

    def close(self):
        if self.proc.poll() is None:
            try:
                self.proc.stdin.close()
            except BrokenPipeError:
                pass
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        self.selector.close()
        self.proc.stdout.close()
