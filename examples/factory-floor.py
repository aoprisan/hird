#!/usr/bin/env python3
"""A factory run you can watch: hird-server, a crew, and the floor in a browser.

Starts `hird-server` on a throwaway database with a factory roster, prints the
URL of its /watch page, and then plays a crew through the work over real MCP
calls: two builders, two reviewers, CI and a human. Nothing here is
simulated on the page's side. Every move is a tool call the server checks
against the caller's roles, exactly as a real harness's would be.

    just floor            # or: python3 examples/factory-floor.py [--port 7474]

What to look for on the floor:
  - work moving ready → claimed → built → in review → approved → merged;
  - a dependency held at `ready` until what it waits on is merged;
  - CI failing work and a reviewer sending work back, each an attempt;
  - a builder that goes silent, and its lease lapsing back to `ready`;
  - flaky work escalating to the human after three rejections.

Standard library only. Ctrl-C stops the crew and the server.
"""

import argparse
import json
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

PROJECT = "/srv/acme"
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# (name, harness, model, roles). Tokens are made up per run.
CREW = [
    ("ana", "claude-code", "builder-model-a", ["builder"]),
    ("ben", "opencode", "builder-model-b", ["builder"]),
    ("cy", "codex", "reviewer-model-c", ["reviewer"]),
    ("eve", "copilot", "reviewer-model-d", ["reviewer"]),
    ("ci", "ci", None, ["ci"]),
    ("dee", "human", None, ["human"]),
]

# One release: (key, title, keys it needs). Filed again, renamed, when done.
RELEASE = [
    ("parse", "Parse the config format", []),
    ("env", "Read overrides from the environment", []),
    ("validate", "Validate config values", ["parse"]),
    ("wire", "Wire the config into the server", ["validate", "env"]),
    ("flaky", "Fix the flaky lease-expiry test", []),
    ("docs", "Document every config key", ["wire"]),
]


def say(who, text):
    print(f"{time.strftime('%H:%M:%S')}  {who:<4} {text}", flush=True)


def slug(title):
    return re.sub(r"[^a-z0-9]+", "-", title.lower()).strip("-")[:32]


class Session:
    """One stateful MCP session over streamable HTTP, as one harness holds."""

    def __init__(self, url, token):
        self.url, self.token, self.sid, self.next_id = url, token, None, 1
        self._post({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "factory-floor", "version": "0"}}})
        self._post({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def _post(self, body):
        headers = {"Authorization": f"Bearer {self.token}", "Content-Type": "application/json",
                   "Accept": "application/json, text/event-stream"}
        if self.sid:
            headers["Mcp-Session-Id"] = self.sid
            headers["MCP-Protocol-Version"] = "2025-06-18"
        req = urllib.request.Request(self.url, json.dumps(body).encode(), headers, method="POST")
        with urllib.request.urlopen(req, timeout=30) as res:
            self.sid = self.sid or res.headers.get("Mcp-Session-Id")
            text = res.read().decode()
        # An event stream may open with an empty priming event; the answer is
        # the first one that carries a message.
        for line in text.splitlines():
            if line.startswith("data:") and line[5:].strip():
                return json.loads(line[5:])
        return json.loads(text) if text.strip().startswith("{") else None

    def call(self, name, **args):
        """(ok, value): value is the tool's JSON answer, or its refusal."""
        self.next_id += 1
        answer = self._post({"jsonrpc": "2.0", "id": self.next_id, "method": "tools/call",
                             "params": {"name": name, "arguments": args}})
        result = answer.get("result", {})
        text = result.get("content", [{}])[0].get("text", "")
        if result.get("isError") or "error" in answer:
            return False, text or answer.get("error", {}).get("message", "")
        try:
            return True, json.loads(text)
        except ValueError:
            return True, text


class Crew:
    def __init__(self, url, tokens, hird, env, rng):
        self.s = {name: Session(url, tokens[name]) for name, *_ in CREW}
        self.hird, self.env, self.rng = hird, env, rng
        self.holding = {}         # worker -> {"seq", "steps", "title"}
        self.silent_until = {}    # worker -> time it comes back
        self.went_silent = False
        self.reported = set()     # (seq, attempts) CI has run
        self.waited = {}          # seq -> ticks the human has let it sit
        self.release = 0
        self.titles = {}

    # ------------------------------------------------------------ the human

    def file_release(self):
        self.release += 1
        seqs = {}
        say("dee", f"files release {self.release}")
        for key, title, needs in RELEASE:
            title = title if self.release == 1 else f"{title} (r{self.release})"
            args = [self.hird, "add", "--project", PROJECT, title,
                    "--body", f"Release {self.release}: {title.lower()}."]
            if needs:
                args += ["--needs", ",".join(str(seqs[n]) for n in needs)]
            if key == "flaky":
                args += ["--priority", "1"]
            out = subprocess.run(args, env=self.env, capture_output=True, text=True, check=True)
            seqs[key] = int(out.stdout.strip().split()[-1])
            self.titles[seqs[key]] = (key, title)

    def board(self):
        ok, answer = self.s["dee"].call("factory_board")
        return answer["tasks"] if ok else []

    def human(self, rows):
        for row in rows:
            if row["stage"] != "escalated":
                continue
            seq = row["seq"]
            self.waited[seq] = self.waited.get(seq, 0) + 1
            if self.waited[seq] < 4:
                continue
            self.waited.pop(seq)
            ok, _ = self.s["dee"].call("factory_decide", seq=seq, action="answer",
                                       text="It is the runner's clock, not the code: raise the "
                                            "lease slack to 5s in the test and try again.")
            if ok:
                say("dee", f"answers the escalation on #{seq}")
            else:
                self.s["dee"].call("factory_decide", seq=seq, action="reopen",
                                   text="Have another go; the failure was the runner.")
                say("dee", f"reopens #{seq}")
            return
        if rows and all(r["stage"] in ("merged", "cancelled") for r in rows):
            self.file_release()

    # ------------------------------------------------------------ builders

    def builder(self, who):
        if time.time() < self.silent_until.get(who, 0):
            return
        held = self.holding.get(who)
        if held is None:
            ok, answer = self.s[who].call("task_next")
            if ok and answer.get("claimed"):
                c = answer["claimed"]
                self.holding[who] = {"seq": c["claimed"], "steps": 0, "title": c["title"],
                                     "len": self.rng.randint(3, 6)}
                say(who, f"claims #{c['claimed']} {c['title']}")
            return
        seq, held["steps"] = held["seq"], held["steps"] + 1
        branch = f"feat/{slug(held['title'])}"
        # Once, ben walks away from a claim mid-build: its lease lapses.
        if who == "ben" and not self.went_silent and held["steps"] == 2 and self.release == 1:
            self.went_silent = True
            self.holding.pop(who)
            self.silent_until[who] = time.time() + 75
            say(who, f"goes silent holding #{seq}; its lease will lapse")
            return
        if held["steps"] == 1:
            ok, _ = self.s[who].call("task_update", seq=seq, status="in_progress",
                                     note="read the brief; starting on a branch",
                                     branch=branch, worktree=f"/work/{who}/{slug(held['title'])}")
        elif held["steps"] < held["len"]:
            ok, _ = self.s[who].call("task_update", seq=seq, note=f"step {held['steps']}: tests pass locally")
        elif held["steps"] == held["len"]:
            ok, _ = self.s[who].call("task_update", seq=seq, note="opened the pull request",
                                     pr_url=f"https://git.example/acme/app/pull/{seq}")
        else:
            ok, answer = self.s[who].call("task_complete", seq=seq,
                                          result=f"done on {branch}; see the PR")
            self.holding.pop(who)
            if ok:
                say(who, f"completes #{seq}; a review is filed")
            return
        if not ok:
            say(who, f"lost #{seq}")
            self.holding.pop(who, None)

    # ------------------------------------------------------------ reviewers

    def reviewer(self, who):
        held = self.holding.get(who)
        if held is None:
            ok, answer = self.s[who].call("task_next")
            if ok and answer.get("claimed"):
                c = answer["claimed"]
                self.holding[who] = {"seq": c["claimed"], "steps": 0, "title": c["title"]}
                say(who, f"takes review #{c['claimed']}")
            return
        held["steps"] += 1
        if held["steps"] < 3:
            self.s[who].call("task_update", seq=held["seq"], note="reading the diff")
            return
        send_back = self.rng.random() < 0.3
        ok, _ = self.s[who].call(
            "task_complete", seq=held["seq"],
            verdict="sent_back" if send_back else "upheld",
            result="The error path drops the lock; hold it until the write lands."
            if send_back else "Reads well; the tests cover the edge cases.")
        self.holding.pop(who)
        if ok:
            say(who, f"{'sends back' if send_back else 'upholds'} review #{held['seq']}")

    # ------------------------------------------------------------ CI

    def ci(self, rows):
        for row in rows:
            key = (row["seq"], row["attempts"])
            if row["stage"] in ("built", "in_review") and key not in self.reported:
                self.reported.add(key)
                flaky = self.titles.get(row["seq"], ("",))[0] == "flaky"
                fail = row["attempts"] < 3 if flaky else (row["attempts"] == 0 and self.rng.random() < 0.2)
                ok, _ = self.s["ci"].call(
                    "factory_gate", seq=row["seq"], outcome="fail" if fail else "pass",
                    output="test_lease_expiry ... FAILED (timed out after 1.0s)" if fail else "",
                    evidence=f"https://ci.example/acme/runs/{self.rng.randint(1000, 9999)}")
                if ok:
                    say("ci", f"{'fails' if fail else 'passes'} #{row['seq']}")
                return
        for row in rows:
            if row["stage"] == "approved" and row.get("ci") is True:
                sha = "%07x" % self.rng.randrange(16 ** 7)
                ok, _ = self.s["ci"].call("factory_merge", seq=row["seq"], evidence=sha)
                if ok:
                    say("ci", f"merges #{row['seq']} at {sha}")
                return

    def tick(self):
        rows = self.board()
        self.human(rows)
        self.ci(rows)
        for who in ("ana", "ben"):
            self.builder(who)
        for who in ("cy", "eve"):
            self.reviewer(who)


def wait_for(url, seconds=15):
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            urllib.request.urlopen(url, timeout=1).read()
            return
        except (urllib.error.URLError, ConnectionError):
            time.sleep(0.2)
    sys.exit(f"hird-server never answered on {url}")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--port", type=int, default=7474)
    parser.add_argument("--pace", type=float, default=1.5, help="seconds between crew turns")
    parser.add_argument("--seed", type=int, default=7)
    args = parser.parse_args()

    target = os.path.join(ROOT, "target", "debug")
    hird = os.environ.get("HIRD_BIN", os.path.join(target, "hird"))
    server = os.environ.get("HIRD_SERVER_BIN", os.path.join(target, "hird-server"))
    for binary in (hird, server):
        if not os.path.exists(binary):
            sys.exit(f"{binary} is missing: run `cargo build --workspace` first (or `just floor`)")

    work = tempfile.mkdtemp(prefix="hird-floor-")
    os.makedirs(os.path.join(work, "config", "hird"))
    with open(os.path.join(work, "config", "hird", "config.toml"), "w") as f:
        # A one-minute lease, so a builder that walks away visibly lapses.
        f.write("lease_ttl_minutes = 1\nwitness = false\n")
    rng = random.Random(args.seed)
    tokens = {name: "%032x" % rng.getrandbits(128) for name, *_ in CREW}
    with open(os.path.join(work, "roster.toml"), "w") as f:
        f.write(f'project = "{PROJECT}"\n\n[factory]\nmax_attempts = 3\n')
        for name, harness, model, roles in CREW:
            f.write(f'\n[[worker]]\ntoken = "{tokens[name]}"\nidentity = "{name}"\n'
                    f'harness = "{harness}"\nroles = {json.dumps(roles)}\n')
            if model:
                f.write(f'model = "{model}"\n')
    env = dict(os.environ, HIRD_DB=os.path.join(work, "floor.db"),
               XDG_CONFIG_HOME=os.path.join(work, "config"))
    env.pop("HIRD_HARNESS", None)

    proc = subprocess.Popen([server, "--roster", os.path.join(work, "roster.toml"),
                             "--port", str(args.port)], env=env,
                            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    base = f"http://127.0.0.1:{args.port}"
    try:
        wait_for(f"{base}/watch")
        print(f"\n  The floor:  {base}/watch#token={tokens['dee']}\n"
              f"  (that token is dee, the human; any token in {work}/roster.toml works)\n", flush=True)
        crew = Crew(f"{base}/mcp", tokens, hird, env, rng)
        crew.file_release()
        while proc.poll() is None:
            crew.tick()
            time.sleep(args.pace)
        sys.exit(f"hird-server stopped: {proc.stderr.read().decode()}")
    except KeyboardInterrupt:
        print("\nstopping the crew and the server")
    finally:
        proc.send_signal(signal.SIGINT)
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
