#!/usr/bin/env python3
"""Compare the memory use of hx, OpenCode and Hermes chat sessions (macOS only).

Each tool gets its own throwaway HOME, no MCP servers and a mock OpenAI-compatible
provider on localhost. One warm-up launch (first-run installs and caches) is thrown
away. Each run then starts the tool in a pty and sums the physical footprint
(what Activity Monitor calls "Memory"; includes compressed and swapped pages) of
every process the tool started, detached ones too:
  idle   at the prompt, before any message
  reply  after one short prompt was answered

  scripts/bench-memory.py --hx target/release/hx --runs 5 --json out.json
"""
import argparse, ctypes, fcntl, http.server, json, os, pty, re, select, shutil, signal
import statistics, struct, subprocess, sys, tempfile, termios, threading, time

REPLY = "PINEAPPLE"
MARK = "HX_BENCH_RUN"
# Text that is on screen only once the tool accepts a message.
READY = {"hx": "Ask anything", "opencode": "Ask anything", "hermes": "@ files"}
hits = []


class Mock(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass

    def send(self, body, ctype="application/json"):
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        self.send(json.dumps({"object": "list", "data": [{"id": "mock", "object": "model"}]}).encode())

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
        if not self.path.endswith("/chat/completions"):
            return self.send(b"{}")
        hits.append(self.path)
        base = {"id": "m", "created": 0, "model": "mock"}
        usage = {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
        if not req.get("stream"):
            msg = {"role": "assistant", "content": REPLY}
            return self.send(json.dumps({**base, "object": "chat.completion", "usage": usage,
                "choices": [{"index": 0, "message": msg, "finish_reason": "stop"}]}).encode())
        def chunk(delta, fin=None, **kw):
            c = {**base, "object": "chat.completion.chunk", **kw,
                 "choices": [{"index": 0, "delta": delta, "finish_reason": fin}]}
            return b"data: " + json.dumps(c).encode() + b"\n\n"
        self.send(chunk({"role": "assistant", "content": REPLY}) + chunk({}, "stop", usage=usage)
                  + b"data: [DONE]\n\n", "text/event-stream")


def footprint(pid):
    """(ri_phys_footprint, ri_resident_size) from proc_pid_rusage(RUSAGE_INFO_V4), in bytes."""
    buf = ctypes.create_string_buffer(1024)
    if ctypes.CDLL("/usr/lib/libproc.dylib").proc_pid_rusage(pid, 4, buf) != 0:
        return None
    resident, phys = struct.unpack_from("<QQ", buf, 16 + 6 * 8)
    return phys, resident


def processes(root, run_id):
    """Descendants of root, plus detached processes that carry this run's marker."""
    rows = subprocess.run(["/bin/ps", "-axEww", "-o", "pid=,ppid=,command="],
                          capture_output=True, text=True, errors="replace").stdout.splitlines()
    info = {}
    for r in rows:
        p = r.split(None, 2)
        if len(p) == 3:
            info[int(p[0])] = (int(p[1]), p[2])
    found = {root} | {p for p, (_, c) in info.items() if f"{MARK}={run_id}" in c}
    grew = True
    while grew:
        new = {p for p, (pp, _) in info.items() if pp in found} - found
        grew = bool(new)
        found |= new
    names = {}
    for p in found & info.keys():
        out = subprocess.run(["/bin/ps", "-o", "command=", "-p", str(p)], capture_output=True, text=True).stdout
        names[p] = " ".join(out.split())[:260]
    return names


def setup(tool, home, url):
    env = {k: os.environ[k] for k in ("PATH", "USER", "LOGNAME", "SHELL", "LANG", "TMPDIR") if k in os.environ}
    env.update(HOME=home, TERM="xterm-256color", COLORTERM="truecolor")
    for k, d in (("CONFIG", ".config"), ("DATA", ".local/share"), ("STATE", ".local/state"), ("CACHE", ".cache")):
        env[f"XDG_{k}_HOME"] = f"{home}/{d}"
        os.makedirs(f"{home}/{d}")
    os.makedirs(f"{home}/work")
    if tool == "hx":
        env["HX_CONFIG"], env["HX_STATE_DB"] = f"{home}/hx.toml", f"{home}/hx.db"
        open(env["HX_CONFIG"], "w").write(
            f'[model]\nprovider = "openai_compat"\nmodel = "mock"\nbase_url = "{url}"\napi_key = "x"\n')
    elif tool == "opencode":
        os.makedirs(f"{home}/.config/opencode")
        env["OPENCODE_DISABLE_AUTOUPDATE"] = "1"
        json.dump({"$schema": "https://opencode.ai/config.json", "autoupdate": False, "model": "mock/mock",
                   "provider": {"mock": {"npm": "@ai-sdk/openai-compatible", "name": "mock",
                                         "options": {"baseURL": url, "apiKey": "x"},
                                         "models": {"mock": {"name": "mock"}}}}},
                  open(f"{home}/.config/opencode/opencode.json", "w"))
    else:
        env["HERMES_HOME"] = f"{home}/.hermes"
        os.makedirs(env["HERMES_HOME"])
        open(f"{home}/.hermes/config.yaml", "w").write(
            f"model:\n  provider: custom\n  default: mock\n  base_url: {url}\n  api_key: x\n  context_length: 128000\n"
            "telemetry:\n  shared_metrics:\n    enabled: false\n    send: false\nsessions:\n  auto_prune: false\n")
    return env


class Term:
    def __init__(self, argv, env, cwd):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(cwd)
            os.execve(argv[0], argv, env)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
        self.out = b""

    def pump(self, secs, until=None):
        end = time.time() + secs
        while time.time() < end:
            if select.select([self.fd], [], [], 0.1)[0]:
                try:
                    d = os.read(self.fd, 65536)
                except OSError:
                    return False
                self.out += d
                if b"\x1b[6n" in d: os.write(self.fd, b"\x1b[1;1R")
                if b"\x1b[c" in d: os.write(self.fd, b"\x1b[?62c")
            if until and until():
                return True
        return until is None

    def text(self):
        t = re.sub(rb"\x1b\][^\x07\x1b]*(\x07|\x1b\\)|\x1bP.*?\x1b\\|\x1b_.*?\x1b\\", b"", self.out, flags=re.S)
        t = re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]|\x1b[()][A-Z0-9]|\x1b.", b" ", t)
        return re.sub(r"[ \r\n]+", " ", t.decode("utf-8", "replace"))


def measure(root, run_id):
    procs = []
    for pid, cmd in sorted(processes(root, run_id).items()):
        fp = footprint(pid)
        if fp is not None:
            procs.append({"pid": pid, "mb": round(fp[0] / 1e6, 1), "rss_mb": round(fp[1] / 1e6, 1), "cmd": cmd})
    return {"mb": round(sum(p["mb"] for p in procs), 1),
            "rss_mb": round(sum(p["rss_mb"] for p in procs), 1), "procs": procs}


def run(tool, argv, home, env, run_id, settle):
    env = {**env, MARK: run_id}
    t = Term(argv, env, f"{home}/work")
    try:
        ready = t.pump(120, lambda: READY[tool] in t.text())
        t.pump(settle)
        idle = measure(t.pid, run_id)
        screen, n = t.text(), len(hits)
        os.write(t.fd, b"hello")
        t.pump(1)
        os.write(t.fd, b"\r")
        answered = t.pump(30, lambda: len(hits) > n and REPLY in t.text())
        t.pump(4)
        return {"idle": idle, "reply": measure(t.pid, run_id), "answered": bool(ready and answered),
                "screen": screen[-1500:], "after": t.text()[-1500:]}
    finally:
        for sig in (signal.SIGTERM, signal.SIGKILL):
            for pid in processes(t.pid, run_id):
                try: os.kill(pid, sig)
                except OSError: pass
            t.pump(1)
        try: os.waitpid(t.pid, os.WNOHANG)
        except OSError: pass
        os.close(t.fd)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--hx", default=shutil.which("hx"))
    ap.add_argument("--opencode", default=shutil.which("opencode"))
    ap.add_argument("--hermes", default=shutil.which("hermes"))
    ap.add_argument("--runs", type=int, default=5)
    ap.add_argument("--settle", type=float, default=6, help="seconds between the prompt appearing and the idle reading")
    ap.add_argument("--warmup", type=float, default=15, help="same wait for the discarded first launch")
    ap.add_argument("--json", help="write every reading to this file")
    ap.add_argument("--debug", action="store_true", help="print process lists and screens")
    a = ap.parse_args()
    tools = {"hx": [a.hx, "chat"], "opencode": [a.opencode], "hermes": [a.hermes, "chat"]}
    for name, argv in tools.items():
        if not argv[0]: sys.exit(f"{name} not found; pass --{name} PATH")
        argv[0] = os.path.abspath(argv[0])
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Mock)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{srv.server_port}/v1"
    res = {k: [] for k in tools}
    root = os.path.realpath(tempfile.mkdtemp(prefix="bench-memory-"))
    try:
        bench(a, tools, url, res, root)
    finally:
        shutil.rmtree(root, ignore_errors=True)
    if a.json:
        json.dump(res, open(a.json, "w"), indent=1)
    print("\nmedian (min-max), MB")
    for name, rs in res.items():
        cells = []
        for k in ("idle", "reply"):
            v = [r[k]["mb"] for r in rs]
            rss = statistics.median(r[k]["rss_mb"] for r in rs)
            cells.append(f"{k} {statistics.median(v):.1f} ({min(v):.1f}-{max(v):.1f}) rss {rss:.0f}")
        print(f"{name:9} " + "   ".join(cells))
    if not all(r["answered"] for rs in res.values() for r in rs):
        sys.exit("some runs got no reply: numbers are not comparable")


def bench(a, tools, url, res, root):
    homes = {n: f"{root}/{n}" for n in tools}
    for h in homes.values(): os.mkdir(h)
    envs = {n: setup(n, homes[n], url) for n in tools}
    tag = os.path.basename(root)
    warm = [threading.Thread(target=run, args=(n, argv, homes[n], envs[n], f"{tag}-{n}-warm", a.warmup))
            for n, argv in tools.items()]
    for w in warm: w.start()
    for w in warm: w.join()
    for i in range(a.runs):          # interleaved, one at a time
        for name, argv in tools.items():
            r = run(name, argv, homes[name], envs[name], f"{tag}-{name}-{i}", a.settle)
            res[name].append(r)
            print(f"{i + 1} {name:9} idle {r['idle']['mb']:7} MB   reply {r['reply']['mb']:7} MB   answered={r['answered']}", flush=True)
            if a.debug:
                for k in ("idle", "reply"):
                    for p in r[k]["procs"]: print(f"    {k:5} {p['mb']:7} {p['cmd']}")
                print("    SCREEN", r["screen"][-700:], "\n    AFTER", r["after"][-500:])


if __name__ == "__main__":
    main()
