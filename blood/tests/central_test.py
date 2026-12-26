#!/usr/bin/env python3
"""`hird-server` from the outside: over HTTP, on its command line, on disk.

    blood/tests/central_test.py SERVER [--hird HIRD] [--against OTHER] [-k WORD]

Every check runs on SERVER, the Rust or the Blood binary. With --against, the
same checks run on OTHER too, and then the two are given the same requests,
options and directories and must answer in the same words. HIRD files the work
(default: blood/hird, else target/release/hird, else the `hird` on the PATH).
Standard library only.
"""
import argparse
import collections
import contextlib
import difflib
import json
import os
import pty
import re
import select
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import traceback

import central_wire as wire
from central_wire import BUILDER, CI, GUEST, HUMAN, NEW, OLD, REVIEWER, STRANGER

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
PROJECT = "/srv/acme"

WORKERS = [
    (BUILDER, 'identity = "ana"\nharness = "claude-code"\nmodel = "model-a"\nroles = ["builder"]'),
    (REVIEWER, 'identity = "rae"\nharness = "codex"\nroles = ["reviewer"]'),
    (CI, 'identity = "ci"\nharness = "ci"\nroles = ["ci"]'),
    (HUMAN, 'identity = "dee"\nharness = "human"\nroles = ["human"]'),
    (GUEST, 'identity = "guest"\nharness = "codex"'),
    (STRANGER, 'identity = "zed"\nproject = "/srv/other"'),
]


def roster(workers=WORKERS, top="[factory]\nmax_attempts = 3\n"):
    rows = "".join(f'\n[[worker]]\ntoken = "{token}"\n{rest}\n' for token, rest in workers)
    return f'project = "{PROJECT}"\n{top}{rows}'


PLAIN = roster([(BUILDER, 'identity = "ana"\nharness = "claude-code"')], top="")


def home(where):
    keep = {k: v for k, v in os.environ.items() if not k.startswith(("HIRD_", "XDG_"))}
    return dict(keep, HOME=where, XDG_CONFIG_HOME=where, XDG_DATA_HOME=where, USER="ann")


class Server:
    """One server on a database and a home of its own, on a port it picks."""

    def __init__(self, binary, hird, who=None, config="witness = false\n"):
        self.dir = tempfile.mkdtemp(prefix="central-")
        self.env, self.hird = home(self.dir), hird
        self.db = f"{self.dir}/queue.db"
        os.makedirs(f"{self.dir}/hird")
        write(f"{self.dir}/hird/config.toml", config.replace("@DIR@", self.dir))
        write(f"{self.dir}/roster.toml", who or roster())
        self.process = subprocess.Popen(
            [binary, "--roster", f"{self.dir}/roster.toml", "--db", self.db, "--port", "0"],
            stdout=subprocess.PIPE, text=True, env=self.env)
        self.banner = self.process.stdout.readline()
        self.port = int(re.search(r":(\d+) ", self.banner)[1])

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.process.kill()
        self.process.wait()
        self.process.stdout.close()
        shutil.rmtree(self.dir, ignore_errors=True)

    def add(self, title, *more, project=PROJECT):
        out = subprocess.run([self.hird, "add", "--db", self.db, "--project", project, title, *more],
                             env=self.env, capture_output=True, text=True)
        assert out.returncode == 0, out.stderr
        return int(out.stdout.split()[-1])

    def call(self, token, tool, session=None, **args):
        """(whether it went through, the tool's answer or its refusal)."""
        if session:
            heads, body = wire.headers(token, session, OLD), wire.request("tools/call", {"name": tool, "arguments": args})
        else:
            heads = wire.modern(token, name=tool)
            body = wire.request("tools/call", {"name": tool, "arguments": args}, modern=True)
        reply = wire.send(self.port, "POST", "/mcp", heads, body, wait=60.0)
        assert "mcp-session-id" not in reply.headers
        message = reply.messages()[-1]
        if "result" not in message:
            return False, message["error"]["message"]
        text = message["result"]["content"][0]["text"]
        if message["result"].get("isError"):
            return False, text
        return True, json.loads(text)

    def ok(self, token, tool, session=None, **args):
        went, said = self.call(token, tool, session, **args)
        assert went, f"{tool} was refused: {said}"
        return said

    def refused(self, token, tool, session=None, **args):
        went, said = self.call(token, tool, session, **args)
        assert not went, f"{tool} went through: {said}"
        return said

    def get(self, path, token=HUMAN):
        return wire.send(self.port, "GET", path, wire.headers(token))

    def floor(self, token=HUMAN, after=None):
        reply = self.get("/watch/api/floor" + (f"?after={after}" if after is not None else ""), token)
        assert reply.status == 200, reply.body
        return json.loads(reply.body)

    def trail(self, seq):
        reply = self.get(f"/watch/api/task/{seq}")
        assert reply.status == 200, reply.body
        return json.loads(reply.body)["trail"]

    def stages(self):
        return {t["seq"]: t["stage"] for t in self.ok(HUMAN, "factory_board")["tasks"]}

    def approve(self, seq):
        """Build, pass and uphold `seq`."""
        self.ok(BUILDER, "task_claim", seq=seq)
        review = self.ok(BUILDER, "task_complete", seq=seq, result="done")["review_filed"]
        self.ok(CI, "factory_gate", seq=seq, outcome="pass", evidence="run 1")
        self.ok(REVIEWER, "task_claim", seq=review)
        self.ok(REVIEWER, "task_complete", seq=review, result="fine", verdict="upheld")


def write(path, text):
    with open(path, "w") as f:
        f.write(text)


def read(path):
    with open(path) as f:
        return f.read()


def eventually(what, check, seconds=15):
    end = time.time() + seconds
    while time.time() < end:
        if check():
            return
        time.sleep(0.02)
    raise AssertionError(f"never happened: {what}")


# ---------------------------------------------------- who is who, over HTTP


def test_a_stateless_client_keeps_one_identity_from_claim_to_complete(b, hird):
    with Server(b, hird, PLAIN) as s:
        seq = s.add("port the loader")
        assert s.ok(BUILDER, "task_claim", seq=seq)["holder"].startswith("ana/claude-code:")
        assert s.ok(BUILDER, "task_update", seq=seq, note="halfway")["seq"] == seq
        s.ok(BUILDER, "task_complete", seq=seq, result="ported")
        assert s.ok(BUILDER, "task_get", seq=seq)["status"] == "done"


def test_each_classic_session_is_still_its_own_agent(b, hird):
    with Server(b, hird, PLAIN) as s:
        one, two = s.add("a"), s.add("b")
        first, second = wire.open_session(s.port), wire.open_session(s.port)
        held = s.ok(BUILDER, "task_claim", first, seq=one)["holder"]
        s.ok(BUILDER, "task_update", first, seq=one, note="mine")
        assert "only the lease holder" in s.refused(BUILDER, "task_update", second, seq=one, note="not mine")
        assert s.ok(BUILDER, "task_claim", seq=two)["holder"] != held
        assert "only the lease holder" in s.refused(BUILDER, "task_update", first, seq=two, note="not mine")


def test_a_request_is_stateless_when_it_names_the_revision_and_no_session(b, hird):
    with Server(b, hird, PLAIN) as s:
        listing = wire.request("tools/list", modern=True)
        assert wire.send(s.port, "POST", "/mcp", wire.modern(method="tools/list"), listing).status == 200
        for version in (None, OLD):
            reply = wire.send(s.port, "POST", "/mcp", wire.headers(version=version), wire.request("tools/list"))
            assert (reply.status, reply.body) == (400, "Bad Request: Session ID is required")
        named = wire.headers(session="abc", version=OLD)
        reply = wire.send(s.port, "POST", "/mcp", named, wire.request("tools/list"))
        assert (reply.status, reply.body) == (404, "Not Found: Session not found"), wire.shown(reply)


def test_a_session_belongs_to_the_token_that_opened_it(b, hird):
    with Server(b, hird) as s:
        session = wire.open_session(s.port, BUILDER)
        heads = wire.headers(REVIEWER, session, OLD)
        assert wire.send(s.port, "POST", "/mcp", heads, wire.request("tools/list")).status == 404


def test_ending_a_session_ends_its_stream(b, hird):
    with Server(b, hird) as s:
        session, got = wire.open_session(s.port), []
        listener = threading.Thread(target=lambda: got.append(
            wire.send(s.port, "GET", "/mcp", wire.headers(session=session, version=OLD), wait=30.0)))
        listener.start()
        time.sleep(0.5)
        assert not got, "the stream stays open"
        assert wire.send(s.port, "DELETE", "/mcp", wire.headers(session=session, version=OLD)).status == 202
        listener.join(10)
        assert got and got[0].status == 200


# --------------------------------------------------------------- the factory


def test_work_moves_from_ready_to_merged_through_the_server_and_its_roles(b, hird):
    with Server(b, hird) as s:
        seq = s.add("port the loader")
        s.refused(REVIEWER, "task_claim", seq=seq)
        s.ok(BUILDER, "task_claim", seq=seq)
        review = s.ok(BUILDER, "task_complete", seq=seq, result="done")["review_filed"]
        board = s.ok(HUMAN, "factory_board")
        assert (board["tasks"][0]["stage"], board["roles"]) == ("built", "human")
        passing = dict(seq=seq, outcome="pass", evidence="run 7")
        assert "needs the ci role" in s.refused(BUILDER, "factory_gate", **passing)
        s.ok(CI, "factory_gate", **passing)
        s.refused(BUILDER, "task_claim", seq=review)
        s.ok(REVIEWER, "task_claim", seq=review)
        s.ok(REVIEWER, "task_complete", seq=review, result="fine", verdict="upheld")
        s.refused(BUILDER, "factory_merge", seq=seq, evidence="abc1234")
        merged = s.ok(CI, "factory_merge", seq=seq, evidence="abc1234")
        assert (merged["from"], merged["to"]) == ("approved", "merged")
        trail = s.trail(seq)
        claimed = next(e for e in trail if e["kind"] == "claimed")
        assert (claimed["role"], claimed["model"]) == ("builder", "model-a")
        merge = next(e for e in trail if e["kind"] == "merged")
        assert (merge["role"], merge["evidence"]) == ("ci", "abc1234")


def test_a_role_comes_from_the_roster_and_never_from_the_client(b, hird):
    with Server(b, hird) as s:
        seq = s.add("w")
        hello = wire.initialize()
        hello["params"]["clientInfo"]["name"] = "human"
        session = wire.send(s.port, "POST", "/mcp", wire.headers(), hello).headers["mcp-session-id"]
        said = s.refused(BUILDER, "factory_decide", session, seq=seq, action="cancel", text="mine now")
        assert "needs the human role" in said
        assert s.ok(BUILDER, "task_claim", session, seq=seq)["holder"].startswith("ana/claude-code:")
        assert s.ok(HUMAN, "factory_decide", seq=seq, action="cancel", text="not needed")["to"] == "cancelled"


def test_a_token_without_a_role_reads_the_board_and_does_nothing_else(b, hird):
    with Server(b, hird) as s:
        seq = s.add("w")
        s.refused(GUEST, "task_claim", seq=seq)
        board = s.ok(GUEST, "factory_board")
        assert (board["roles"], board["tasks"][0]["stage"]) == ("no role", "ready")


def test_without_a_factory_there_are_no_factory_tools(b, hird):
    def tools(s):
        reply = wire.send(s.port, "POST", "/mcp", wire.modern(method="tools/list"), wire.request("tools/list", modern=True))
        return {tool["name"] for tool in reply.messages()[-1]["result"]["tools"]}
    with Server(b, hird, PLAIN) as plain, Server(b, hird) as factory:
        core, all_ = tools(plain), tools(factory)
        extra = {name for name in all_ if name.startswith("factory_")}
        assert extra == {"factory_board", "factory_decide", "factory_gate", "factory_merge"}
        assert all_ - core <= extra and core - extra == all_ - extra


def test_a_merge_releases_dependents_and_the_herald_hears_only_the_last_one(b, hird):
    config = "witness = false\ndispatch_hook = 'echo \"$HIRD_EVENT $HIRD_TASK\" >> @DIR@/herald.log'\n"
    with Server(b, hird, config=config) as s:
        first, second = s.add("lexer"), s.add("parser")
        nxt = s.add("checker", "--needs", f"{first},{second}")
        s.approve(first)
        s.approve(second)
        s.ok(CI, "factory_merge", seq=first, evidence="sha-1")
        said = s.refused(BUILDER, "task_claim", seq=nxt)
        assert f"{second} (parser)" in said and f"{first} (lexer)" not in said, said
        s.ok(CI, "factory_merge", seq=second, evidence="sha-2")
        log = f"{s.dir}/herald.log"
        eventually("the merge is announced", lambda: os.path.exists(log) and f"unblocked {nxt}" in read(log))
        time.sleep(0.3)
        assert read(log).count(f"unblocked {nxt}") == 1, read(log)
        s.ok(BUILDER, "task_claim", seq=nxt)


# ----------------------------------------------------------------- the floor


def test_the_page_is_public_and_holds_no_data(b, hird):
    with Server(b, hird) as s:
        reply = s.get("/watch", None)
        assert reply.status == 200 and "factory floor" in reply.body and PROJECT not in reply.body
        assert reply.body == read(f"{ROOT}/server/src/watch.html"), "the page is the one in the repository"


def test_the_floor_is_refused_without_a_rostered_token(b, hird):
    with Server(b, hird) as s:
        for path in ("/watch/api/floor", "/watch/api/task/1"):
            for token in (None, "not-a-token-at-all-0123456789"):
                reply = s.get(path, token)
                assert reply.status == 401 and "not open to unnamed callers" in reply.body


def test_the_floor_shows_the_crew_and_board_and_never_a_token(b, hird):
    with Server(b, hird) as s:
        seq = s.add("port the loader")
        s.add("not ours", project="/srv/other")
        floor = s.floor()
        shown = json.dumps(floor)
        assert not any(token in shown for token, _ in WORKERS)
        assert floor["factory"] is True and floor["me"]["identity"] == "dee"
        assert [w["identity"] for w in floor["crew"]] == ["ana", "ci", "dee", "guest", "rae"], floor["crew"]
        assert (floor["crew"][0]["prefix"], floor["crew"][0]["model"]) == ("ana/claude-code:", "model-a")
        assert [(t["seq"], t["stage"]) for t in floor["board"]] == [(seq, "ready")]
        assert floor["trail"][0]["kind"] == "created"


def test_the_trail_is_followed_from_the_cursor_the_last_poll_returned(b, hird):
    with Server(b, hird) as s:
        seq = s.add("port the loader")
        cursor = s.floor()["cursor"]
        quiet = s.floor(after=cursor)
        assert (quiet["trail"], quiet["cursor"]) == ([], cursor)
        holder = s.ok(BUILDER, "task_claim", seq=seq)["holder"]
        floor = s.floor(after=cursor)
        assert [(e["kind"], e["role"], e["model"]) for e in floor["trail"]] == [("claimed", "builder", "model-a")]
        assert (floor["board"][0]["stage"], floor["board"][0]["holder"]) == ("claimed", holder)
        assert isinstance(floor["crew"][0]["last_seen"], str)


def test_a_task_opens_in_full_and_only_in_the_callers_project(b, hird):
    with Server(b, hird) as s:
        ours, theirs = s.add("port the loader", "--body", "the brief"), s.add("not ours", project="/srv/other")
        view = json.loads(s.get(f"/watch/api/task/{ours}", BUILDER).body)
        assert (view["body"], view["stage"], view["attempts_detail"]) == ("the brief", "ready", [])
        assert view["trail"][0]["kind"] == "created"
        assert [s.get(f"/watch/api/task/{n}", BUILDER).status for n in (theirs, 999)] == [404, 404]


def test_watching_sweeps_expired_leases_before_drawing(b, hird):
    with Server(b, hird) as s:
        seq = s.add("port the loader")
        s.ok(BUILDER, "task_claim", seq=seq)
        with contextlib.closing(sqlite3.connect(s.db)) as db, db:
            db.execute("UPDATE tasks SET lease_expires_at = '2020-01-01T00:00:00Z' WHERE seq = ?", (seq,))
        assert [(t["seq"], t["stage"]) for t in s.floor()["board"]] == [(seq, "ready")]


# ----------------------------------------------------------- many at a time


def test_many_workers_never_hold_the_same_task(b, hird):
    count, tasks = 12, 36
    names = [f"worker-{n:02}-token-0123456789abcdef" for n in range(count)]
    crew = [(t, f'identity = "w{n}"\nharness = "{("alpha", "beta")[n % 2]}"\nroles = ["builder", "reviewer"]')
            for n, t in enumerate(names)] + [(CI, 'identity = "ci"\nharness = "ci"\nroles = ["ci"]'),
                                             (HUMAN, 'identity = "dee"\nharness = "human"\nroles = ["human"]')]
    with Server(b, hird, roster(crew)) as s:
        filed = [s.add(f"task {n}") for n in range(tasks)]
        lock, holding, faults, finished = threading.Lock(), {}, [], collections.Counter()

        def work(token, is_session):
            try:
                session = wire.open_session(s.port, token) if is_session else None
                quiet = 0
                while quiet < 40:
                    got = s.ok(token, "task_next", session).get("claimed")
                    if not got:
                        quiet += 1
                        time.sleep(0.05)
                        continue
                    quiet, seq = 0, got["claimed"]
                    with lock:
                        if seq in holding:
                            faults.append(f"{seq} held by {holding[seq]} and {token}")
                        holding[seq] = token
                    s.ok(token, "task_update", session, seq=seq, note="on it")
                    with lock:
                        del holding[seq]
                    verdict = {} if seq in filed else {"verdict": "upheld"}
                    s.ok(token, "task_complete", session, seq=seq, result="done", **verdict)
                    with lock:
                        finished[seq] += 1
            except Exception:
                faults.append(traceback.format_exc())

        run_all([threading.Thread(target=work, args=(t, n % 3 != 0)) for n, t in enumerate(names)])
        assert not faults, "\n".join(faults)
        assert set(finished.values()) == {1} and len(finished) == 2 * tasks, finished
        assert {stage for seq, stage in s.stages().items() if seq in filed} == {"approved"}

        # Several runs of CI race to merge the same work: one of them does.
        won = collections.Counter()

        def merge():
            for seq in filed:
                s.call(CI, "factory_gate", seq=seq, outcome="pass")
                if s.call(CI, "factory_merge", seq=seq, evidence="sha")[0]:
                    with lock:
                        won[seq] += 1

        run_all([threading.Thread(target=merge) for _ in range(4)])
        assert won == {seq: 1 for seq in filed}, won


def test_one_task_goes_to_one_of_many(b, hird):
    with Server(b, hird, PLAIN) as s:
        for _ in range(5):
            seq, won = s.add("wanted"), []
            sessions = [wire.open_session(s.port) for _ in range(10)]
            ready = threading.Barrier(len(sessions))

            def grab(session):
                ready.wait()
                won.append(s.call(BUILDER, "task_claim", session, seq=seq)[0])

            run_all([threading.Thread(target=grab, args=(each,)) for each in sessions])
            assert won.count(True) == 1 and len(won) == len(sessions), won


def run_all(threads):
    for each in threads:
        each.start()
    for each in threads:
        each.join()


# ------------------------------------------------- starting and stopping


def test_the_shipped_example_rosters_are_served(b, hird):
    for name, is_factory in (("roster.toml", False), ("factory-roster.toml", True)):
        with Server(b, hird, read(f"{ROOT}/examples/{name}")) as s:
            lines = [s.process.stdout.readline() for _ in range(3 if is_factory else 2)]
            assert is_factory == any(line.startswith("factory: on") for line in lines)


def test_ctrl_c_stops_it_cleanly(b, hird):
    with Server(b, hird) as s:
        s.floor()
        s.process.send_signal(signal.SIGINT)
        assert s.process.wait(10) == 0


def test_the_tour_waits_for_enter_and_leaves_on_ctrl_c(b, _hird):
    with tempfile.TemporaryDirectory() as where:
        master, slave = pty.openpty()
        process = subprocess.Popen([b, "quickstart", "--tour", "--port", "0", "--dir", "fac"], cwd=where, env=home(where),
                                   stdin=slave, stdout=slave, stderr=slave)
        os.close(slave)
        seen = ""
        try:
            def until(words):
                nonlocal seen
                end = time.time() + 20
                while words not in seen:
                    assert time.time() < end and select.select([master], [], [], 20)[0], f"no {words!r} in {seen}"
                    seen += os.read(master, 65536).decode("utf-8", "replace")
            until("Step 1 of 8")
            until("Press Enter")
            assert "Step 2 of 8" not in seen
            os.write(master, b"\n")
            until("Step 2 of 8")
            port = int(re.search(r"http://127.0.0.1:(\d+) ", seen)[1])
            assert wire.send(port, "GET", "/watch").status == 200, "the server answers during the tour"
            process.send_signal(signal.SIGINT)
            assert process.wait(10) == 0
        finally:
            process.kill()
            process.wait()
            os.close(master)


def test_the_quickstart_scripts_make_their_moves(b, _hird):
    with quickstart(b) as (where, port, _):
        def script(*args):
            return subprocess.run([f"{where}/fac/{args[0]}", *args[1:]], capture_output=True, text=True, timeout=30)
        board = script("human", "board").stdout
        assert "Write fizzbuzz" in board and "Document fizzbuzz" in board, board
        assert "cancelled" in script("human", "cancel", "1", 'a "quoted" why').stdout
        assert "no ci" not in script("ci", "pass", "2").stdout and script("ci").returncode == 2


@contextlib.contextmanager
def quickstart(binary, *more):
    """A quickstart that serves, on a port that was free a moment ago."""
    with tempfile.TemporaryDirectory() as where:
        port = free_port()
        process = subprocess.Popen([binary, "quickstart", "--port", str(port), "--dir", "fac", *more], cwd=where, env=home(where),
                                   stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True)
        said = []
        try:
            while not said or not said[-1].startswith("Serving." if "--tour" in more else "watch:"):
                said.append(process.stdout.readline())
                assert said[-1], "it stopped: " + "".join(said)
            yield where, port, "".join(said)
            process.send_signal(signal.SIGINT)
            assert process.wait(15) == 0
        finally:
            process.kill()
            process.wait()
            process.stdout.close()


def free_port():
    import socket
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


# --------------------------------------------- the two, side by side

# Blood's http package refuses a Host that cannot be one in its own words, and
# gives a type to the refusal of a body it has not read.
BY_STATUS = {"a bad host"}
TYPED = {"too long", "too long and of the wrong type"}


def meaning(text):
    """The lines of a reply, with JSON read, so the order of keys is free."""
    def deep(v):
        if isinstance(v, dict):
            return {k: deep(x) for k, x in v.items()}
        if isinstance(v, list):
            return [deep(x) for x in v]
        if isinstance(v, str) and v[:1] in ("{", "["):
            with contextlib.suppress(ValueError):
                return deep(json.loads(v))
        return v
    out = []
    for line in text.split("\n"):
        lead = "data: " if line.startswith("data: ") else ""
        with contextlib.suppress(ValueError):
            line = lead + json.dumps(deep(json.loads(line[len(lead):])), sort_keys=True)
        out.append(line)
    return out


def alike(what, mine, theirs):
    if mine != theirs:
        raise AssertionError(what + "\n" + "\n".join(difflib.unified_diff(theirs, mine, "OTHER", "SERVER", lineterm="", n=1)))


def pair_the_wire(mine, theirs, hird):
    said = []
    for binary in (mine, theirs):
        with Server(binary, hird) as s:
            s.add("port the loader", "--body", "the brief")
            said.append(wire.transcript(s.port))
    assert [name for name, _ in said[0]] == [name for name, _ in said[1]]
    faults = []
    for (name, one), (_, two) in zip(*said):
        if name in BY_STATUS:
            one, two = one.split("\n")[0], two.split("\n")[0]
        if name in TYPED:
            one, two = (re.sub("content-type: text/plain.*\n", "", text) for text in (one, two))
        try:
            alike(name, meaning(one), meaning(two))
        except AssertionError as e:
            faults.append(str(e))
    assert not faults, "\n".join(faults)
    print(f"      {len(said[0])} requests")


# Calls no tool can read, and one argument each that is why.
ODD = [
    ("task_get", args) for args in ({}, {"zeq": 1}, *({"seq": v} for v in ("x", 'a "q"\né', None, 1.5, -0.25, 1e3, True, [1], {})))
] + [
    ("task_list", {"all_projects": "yes"}), ("task_list", {"all_projects": 1}), ("task_list", {"status": 3}),
    ("task_scope", {"seq": 1, "paths": "a"}), ("task_scope", {"seq": 1, "paths": [1]}), ("task_scope", {"seq": 1}),
    ("task_split", {"seq": 1}), ("task_split", {"seq": 1, "subtasks": "x"}), ("task_split", {"seq": 1, "subtasks": [{"body": "x"}]}),
    ("task_split", {"seq": 1, "subtasks": [{"title": 3}]}), ("task_complete", {"seq": 1, "result": "x", "verdict": 3}),
    ("mem_store", {}), ("mem_store", {"content": 5}), ("mem_search", {"query": ["a"]}), ("mem_search", {"query": "x", "limit": "5"}),
    ("mem_search", {"query": "x", "limit": -1}), ("mem_search", {"query": "x", "limit": 2.0}),
    ("factory_gate", {"seq": 1, "outcome": None}), ("factory_merge", {"seq": 1}), ("factory_decide", {}), ("factory_board", {"stage": 3}),
]


def pair_arguments_nobody_can_read(mine, theirs, hird):
    said = []
    for binary in (mine, theirs):
        with Server(binary, hird) as s:
            s.add("a")
            said.append([f"{tool} {json.dumps(args)}: {s.refused(BUILDER, tool, **args)}" for tool, args in ODD])
    alike("odd arguments", *said)


def play(s):
    """A factory put through its moves, the refused ones included: what every
    call answered, then the floor and each task as they ended."""
    out = []

    def go(token, tool, session=None, **args):
        went, said = s.call(token, tool, session, **args)
        # Events of one millisecond are listed in any order: their ids decide.
        if went and "events" in said:
            said["events"].sort(key=lambda e: (e["kind"], e["detail"]))
        out.append(wire.steady(f"{tool} {json.dumps(args)}\n{'' if went else 'refused: '}{json.dumps(said)}"))
        return said

    one, two = s.add("lexer", "--body", "the brief", "--path", "src/lex.rs"), s.add("parser", "--priority", "2")
    three = s.add("checker", "--needs", f"{one},{two}")
    theirs = s.add("not ours", project="/srv/other")
    for args in ({}, {"stage": "ready"}, {"stage": "merged"}, {"stage": "nowhere"}, {"stage": ""}, {"stage": 3}):
        go(HUMAN, "factory_board", **args)
    for seq in (one, 999, theirs, 0, -1, "x", None):
        go(CI, "factory_gate", seq=seq, outcome="pass")
        go(CI, "factory_merge", seq=seq, evidence="abc")
        go(HUMAN, "factory_decide", seq=seq, action="approve", text="fine")
    go(CI, "factory_gate")
    go(CI, "factory_merge", seq=one)
    go(HUMAN, "factory_decide", seq=one)
    for seq in (one, two, three):
        go(REVIEWER, "task_claim", seq=seq)
    for token in (BUILDER, REVIEWER, GUEST, STRANGER, CI):
        go(token, "factory_decide", seq=one, action="cancel", text="no")
        go(token, "factory_merge", seq=one, evidence="abc")
        go(token, "task_next")
    held = next(seq for seq in (one, two) if s.stages()[seq] == "claimed")
    free = one + two - held
    go(HUMAN, "factory_decide", seq=held, action="approve", text="too soon")
    go(CI, "factory_gate", seq=held, outcome="pass")
    for outcome in ("maybe", "", "fail"):
        go(CI, "factory_gate", seq=held, outcome=outcome)
    # Three rejections, by CI, by a reviewer and by the human, and an answer.
    review = go(BUILDER, "task_complete", seq=held, result="done")["review_filed"]
    go(BUILDER, "task_claim", seq=review)
    go(CI, "factory_gate", seq=held, outcome="fail")
    go(CI, "factory_gate", seq=held, outcome="fail", output="it broke", evidence="run 1")
    go(BUILDER, "task_claim", seq=held)
    review = go(BUILDER, "task_complete", seq=held, result="again")["review_filed"]
    go(REVIEWER, "task_claim", seq=review)
    go(REVIEWER, "task_complete", seq=review, result="no verdict")
    go(REVIEWER, "task_complete", seq=review, result="wrong", verdict="refuted")
    go(BUILDER, "task_claim", seq=held)
    go(BUILDER, "task_complete", seq=held, result="third")
    go(HUMAN, "factory_decide", seq=held, action="reject", text="")
    go(HUMAN, "factory_decide", seq=held, action="reject", text="still wrong")
    go(BUILDER, "task_claim", seq=held)
    for action, text in (("answer", ""), ("shrug", "x"), ("answer", "do it so")):
        go(HUMAN, "factory_decide", seq=held, action=action, text=text)
    go(BUILDER, "task_claim", seq=held)
    go(BUILDER, "task_release", seq=held, reason="lunch")
    go(BUILDER, "task_claim", seq=held)
    go(BUILDER, "task_fail", seq=held, reason="cannot")
    go(HUMAN, "factory_decide", seq=held, action="reopen", text="try")
    go(BUILDER, "task_claim", seq=free)
    go(BUILDER, "task_complete", seq=free, result="done")
    go(HUMAN, "factory_decide", seq=free, action="approve", text="fine")
    go(CI, "factory_merge", seq=free, evidence="")
    go(CI, "factory_merge", seq=free, evidence="abc")
    go(HUMAN, "factory_merge", seq=free, evidence="abc")
    go(CI, "factory_gate", seq=free, outcome="pass")
    go(CI, "factory_merge", seq=free, evidence="abc")
    go(CI, "factory_merge", seq=free, evidence="abc")
    go(BUILDER, "task_claim", seq=three)
    go(HUMAN, "factory_decide", seq=free, action="reopen", text="it was not")
    go(HUMAN, "factory_decide", seq=three, action="cancel", text="")
    go(HUMAN, "factory_decide", seq=three, action="cancel", text="dropped")
    for token in (BUILDER, HUMAN):
        go(token, "task_split", seq=held, subtasks=[{"title": "a part"}, {"title": "another", "needs": ["#1"]}])
        go(token, "task_split", seq=held, subtasks=[{"title": "more"}, {"title": "yet more", "body": "b"}])
        go(token, "task_get", seq=held)
    go(GUEST, "task_list", all_projects=True)
    go(HUMAN, "factory_board")
    for token in (BUILDER, STRANGER):
        out.append(wire.shown(s.get("/watch/api/floor", token)))
        out += [wire.shown(s.get(f"/watch/api/task/{seq}", token)) for seq in range(1, 16)]
    return out


def pair_the_factory(mine, theirs, hird):
    said = []
    for binary in (mine, theirs):
        with Server(binary, hird) as s:
            said.append([line for answer in play(s) for line in meaning(answer)])
    alike("the factory", *said)
    print(f"      {len(said[0])} lines of answers")


ASKED = [
    "", "--roster=x --roster y", "--roster x", "--roster x quickstart --no-serve --dir q --bogus", "quickstart extra",
    "quickstart --port", "quickstart --port abc", "--port= --roster x", "--port -5", "--help extra", "--help", "-h", "help",
    "help quickstart", "help help", "help help x", "help bogus", "-hV", "-V", "--version", "-x", "quickstart --help",
    "quickstart -h", "quickstart --tour --no-serve", "quickstart --no-serve --tour", "quickstart --tour --tour",
    "--roster x help", "quickstart help", "--version extra", "quickstart --version", "quickstart -V", "--bind",
    "--port 70000 --roster x", "quickstart --dir a --dir b", "--port +80 --roster x", "--help=1", "quickstart --tour=1", "--db",
    "help quickstart x", "--roster x --roster", "quickstart --harness", "quickstart --project", "--quickstart",
    "--roster x extra", "--roster --port 5", "quickstart --dir --tour", "--bind --db x", "--port 1 --frob", "--port 1",
    "--db x --port 1", "--port 1 --port 2", "--db x --frob", "quickstart --harness a --dir q --frob",
    "quickstart --port 5 --tour --no-serve", "--frob --help", "--port x --frob", "--port 1 --help=1", "quickstart -", "-",
    "bogus", "quickstart --harness human --no-serve", "quickstart --harness : --no-serve", "quickstart --project nope --no-serve",
    "quickstart --tour --port 0 --project .", "--port -x", "--roster --frob", "--port -h", "--port -V", "--roster -",
    "--roster --", "quickstart --dir q --help=1", "--port= --port 5", "--bind= --roster nope", "quickstart --harness= --no-serve",
    "--version=1", "--port 5 --version=1", "--", "--roster nope --", "--roster nope --db x",
]


def pair_the_command_line(mine, theirs, _hird):
    faults = []
    for line in ASKED:
        said = []
        for binary in (mine, theirs):
            with tempfile.TemporaryDirectory() as where:
                got = subprocess.run([binary, *line.split()], cwd=where, env=home(where), stdin=subprocess.DEVNULL,
                                     capture_output=True, text=True, timeout=20)
                said.append([str(got.returncode), *plain(got.stdout, where), *plain(got.stderr, where)])
        try:
            alike("hird-server " + line, *said)
        except AssertionError as e:
            faults.append(str(e))
    assert not faults, "\n".join(faults)
    print(f"      {len(ASKED)} command lines")


TOKENS = [f"token-{c}-0123456789abcdef0123" for c in "abc"]
ONE = f'[[worker]]\ntoken = "{TOKENS[0]}"\nidentity = "ana"\n'
ROSTERS = {
    "no workers": "",
    "no project": ONE,
    "a short token": f'project = "/p"\n[[worker]]\ntoken = "short"\nidentity = "ana"\n',
    "no identity": f'project = "/p"\n[[worker]]\ntoken = "{TOKENS[0]}"\nidentity = " "\n',
    "a shared token": f'project = "/p"\n{ONE}{ONE}',
    "a bad label": f'project = "/p"\n{ONE}capabilities = ["has space"]\n',
    "a bad label in a table": f'project = "/p"\n[harness.pi]\ncapabilities = ["no,commas"]\n{ONE}harness = "pi"\n',
    "a table nobody pins": f'project = "/p"\n[harness.pi]\ncapabilities = ["linux"]\n{ONE}',
    "a pin of nothing": f'project = "/p"\n{ONE}harness = " : "\n',
    "an unknown role": f'project = "/p"\n{ONE}harness = "codex"\nroles = ["admin"]\n',
    "a builder with no harness": f'project = "/p"\n{ONE}roles = ["builder"]\n',
}


def pair_bad_rosters(mine, theirs, _hird):
    for name, text in ROSTERS.items():
        said = []
        for binary in (mine, theirs):
            with tempfile.TemporaryDirectory() as where:
                write(f"{where}/r.toml", text)
                got = subprocess.run([binary, "--roster", "r.toml", "--port", "0"], cwd=where, env=home(where),
                                     capture_output=True, text=True, timeout=20)
                said.append([str(got.returncode), *plain(got.stdout, where), *plain(got.stderr, where)])
        assert said[1][0] == "1", f"{name}: {said[1]}"
        alike(name, *said)
    print(f"      {len(ROSTERS)} rosters")


def plain(text, where, port=0):
    """Output without what differs from run to run."""
    text = text.replace(os.path.realpath(where), "<dir>").replace(where, "<dir>")
    text = re.sub(r"\b[0-9a-f]{64}\b", "<token>", text)
    text = re.sub(r"\bas [0-9a-f]{7}\b", "as <sha>", text)
    text = re.sub(r'"evidence":"[0-9a-f]{7}"', '"evidence":"<sha>"', text)
    text = re.sub(r"(claude-code|codex):[0-9a-z]{4}\b", r"\1:<sfx>", text)
    return text.replace(f":{port}", ":<port>").split("\n") if port else text.split("\n")


def pair_the_quickstart(mine, theirs, _hird):
    six = [arg for name in ("claude-code", "codex", "copilot", "copilot-cli", "gemini", "opencode", "other") for arg in ("--harness", name)]
    for name, more in {"a playground": [], "one harness": ["--harness", "codex"], "every harness": six,
                       "a project": ["--project", "mine", "--bind", "0.0.0.0", "--port", "8123"]}.items():
        said = []
        for binary in (mine, theirs):
            with tempfile.TemporaryDirectory() as where:
                os.mkdir(f"{where}/mine")
                out = []
                # Twice: the second run finds the factory the first one made.
                for _ in range(2):
                    got = subprocess.run([binary, "quickstart", "--no-serve", *more], cwd=where, env=home(where),
                                         capture_output=True, text=True, timeout=30)
                    out += [str(got.returncode), *plain(got.stdout, where), *plain(got.stderr, where)]
                got = subprocess.run([binary, "quickstart", "--no-serve", "--project", "."], cwd=where, env=home(where),
                                     capture_output=True, text=True, timeout=30)
                out += [str(got.returncode), *plain(got.stderr, where)]
                out += files(f"{where}/hird-factory", where)
                said.append(out)
        alike(name, *said)


def files(top, where):
    out = []
    for folder, inner, names in os.walk(top):
        inner[:] = sorted(name for name in inner if name != ".git")
        for name in sorted(names):
            path = os.path.join(folder, name)
            if name.startswith("factory.db"):
                continue
            out += [f"{os.path.relpath(path, top)} {os.stat(path).st_mode & 0o777:o}", *plain(read(path), where)]
    if os.path.exists(f"{top}/factory.db"):
        with contextlib.closing(sqlite3.connect(f"{top}/factory.db")) as db:
            for row in db.execute("SELECT seq, project, title, body, priority, status FROM tasks ORDER BY seq"):
                out += plain(repr(row), where)
    if os.path.exists(f"{top}/playground/.git"):
        out.append(subprocess.run(["git", "-C", f"{top}/playground", "log", "--format=%an <%ae> %s"], capture_output=True, text=True).stdout)
    return out


def pair_the_tour(mine, theirs, _hird):
    said = []
    for binary in (mine, theirs):
        with quickstart(binary, "--tour") as (where, port, out):
            seen = [*plain(out, where, port), *files(f"{where}/fac", where)]
            # What was toured is not toured again.
            again = subprocess.Popen([binary, "quickstart", "--tour", "--port", "0", "--dir", "fac"], cwd=where, env=home(where),
                                     stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True)
            try:
                lines = [""]
                while lines[-1] is not None and not lines[-1].startswith("Serving."):
                    lines.append(again.stdout.readline() or None)
                second = int(re.search(r"127.0.0.1:(\d+) ", lines[1])[1])
                seen += plain("".join(lines), where, second)
            finally:
                again.kill()
                again.wait()
                again.stdout.close()
            said.append([re.sub(f":{port}", ":<port>", line) for line in seen])
    alike("the tour", *said)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("server")
    parser.add_argument("--hird")
    parser.add_argument("--against", metavar="OTHER")
    parser.add_argument("-k", default="", metavar="WORD", help="only the checks whose name has WORD in it")
    args = parser.parse_args()
    built = [path for path in (f"{ROOT}/blood/hird", f"{ROOT}/target/release/hird") if os.path.exists(path)]
    hird = os.path.abspath(args.hird) if args.hird else (built + [shutil.which("hird") or "hird"])[0]
    servers = [os.path.abspath(path) for path in (args.server, args.against) if path]
    word, passed, failed = args.k.replace(" ", "_"), 0, []

    def run(name, check, *given):
        nonlocal passed
        started = time.time()
        try:
            check(*given)
            passed += 1
            print(f"ok    {name}  ({time.time() - started:.1f}s)", flush=True)
        except Exception as e:
            failed.append(name)
            print(f"FAIL  {name}\n{e if isinstance(e, AssertionError) and str(e) else traceback.format_exc()}", flush=True)

    checks = {name: value for name, value in globals().items() if callable(value) and word in name}
    for server in servers:
        print(server)
        for name, check in checks.items():
            if name.startswith("test_"):
                run(name[5:].replace("_", " "), check, server, hird)
    if len(servers) == 2:
        print("the two, side by side")
        for name, check in checks.items():
            if name.startswith("pair_"):
                run(name[5:].replace("_", " "), check, *servers, hird)
    print(f"passed={passed} failed={len(failed)}")
    return 1 if failed or not passed else 0


if __name__ == "__main__":
    sys.exit(main())
