"""Every kind of request `hird-server` answers, one after the other.

`transcript(port)` sends them and returns what came back, with the parts that
differ from run to run (ids, times, session names) replaced by stable names.
Two servers that behave the same give equal transcripts.
"""
import base64
import json
import re
import socket

BUILDER = "builder-token-0123456789abcdef"
REVIEWER = "reviewer-token-0123456789abcde"
CI = "ci-token-0123456789abcdef01234"
HUMAN = "human-token-0123456789abcdef0"
GUEST = "guest-token-0123456789abcdef0"
STRANGER = "other-project-0123456789abcd"

BOTH = "application/json, text/event-stream"
OLD, NEW = "2025-06-18", "2026-07-28"


class Reply:
    def __init__(self, status, headers, body, open_):
        self.status, self.headers, self.body, self.open = status, headers, body, open_

    def messages(self):
        """The JSON-RPC messages in the body, as JSON or as an event stream."""
        if self.headers.get("content-type", "").startswith("text/event-stream"):
            lines = [line[5:].strip() for line in self.body.splitlines() if line.startswith("data:")]
            return [json.loads(line) for line in lines if line]
        return [json.loads(self.body)] if self.body.strip().startswith(("{", "[")) else []


def dechunk(data):
    out, rest = b"", data
    while b"\r\n" in rest:
        size, rest = rest.split(b"\r\n", 1)
        n = int(size.split(b";")[0], 16)
        if n == 0:
            return out, True
        if len(rest) < n:
            return out + rest, False
        out, rest = out + rest[:n], rest[n + 2:]
    return out, False


def send(port, method, path, headers=(), body=None, wait=10.0):
    """One request on its own connection. A reply still open after `wait`
    seconds of silence comes back as it stands."""
    if isinstance(body, (dict, list)):
        body = json.dumps(body)
    data = body.encode() if isinstance(body, str) else body
    lines = [f"{method} {path} HTTP/1.1"]
    pairs = list(headers.items()) if isinstance(headers, dict) else list(headers)
    names = {name.lower() for name, _ in pairs}
    if "host" not in names:
        pairs.insert(0, ("Host", f"127.0.0.1:{port}"))
    if data is not None and "content-length" not in names:
        pairs.append(("Content-Length", str(len(data))))
    lines += [f"{name}: {value}" for name, value in pairs if value is not None]
    with socket.create_connection(("127.0.0.1", port), timeout=wait) as sock:
        try:
            sock.sendall("\r\n".join(lines).encode("utf-8") + b"\r\n\r\n" + (data or b""))
        except (BrokenPipeError, ConnectionResetError):
            pass  # refused before all of it was read
        got, ended = b"", False
        while True:
            try:
                piece = sock.recv(65536)
            except (TimeoutError, ConnectionResetError):
                break
            if not piece:
                ended = True
                break
            got += piece
            if b"\r\n\r\n" not in got:
                continue
            head, rest = got.split(b"\r\n\r\n", 1)
            fields = head.decode().lower()
            size = re.search(r"content-length: (\d+)", fields)
            if size and len(rest) >= int(size[1]):
                ended = True
                break
            if "transfer-encoding: chunked" in fields and dechunk(rest)[1]:
                ended = True
                break
    head, _, rest = got.partition(b"\r\n\r\n")
    first, *fields = head.decode().split("\r\n")
    found = {}
    for field in fields:
        name, _, value = field.partition(":")
        found[name.lower()] = value.strip()
    if found.get("transfer-encoding") == "chunked":
        rest, _ = dechunk(rest)
    status = int(first.split(" ")[1]) if first else 0
    return Reply(status, found, rest.decode("utf-8", "replace"), not ended)


def headers(token=BUILDER, session=None, version=None, accept=BOTH, content="application/json", **more):
    out = {"Authorization": f"Bearer {token}" if token else None, "Accept": accept, "Content-Type": content}
    if session:
        out["Mcp-Session-Id"] = session
    if version:
        out["MCP-Protocol-Version"] = version
    out.update({name.replace("_", "-"): value for name, value in more.items()})
    return out


def initialize(version=OLD, id_=0):
    return {"jsonrpc": "2.0", "id": id_, "method": "initialize", "params": {
        "protocolVersion": version, "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}}


def meta(version=NEW):
    return {"io.modelcontextprotocol/protocolVersion": version,
            "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "0"},
            "io.modelcontextprotocol/clientCapabilities": {}}


def request(method, params=None, id_=1, modern=False):
    params = dict(params or {})
    if modern:
        params["_meta"] = meta()
    out = {"jsonrpc": "2.0", "id": id_, "method": method}
    if params:
        out["params"] = params
    return out


def modern(token=BUILDER, method="tools/call", name=None, **more):
    out = headers(token, version=NEW, **more)
    out["Mcp-Method"] = method
    if name:
        out["Mcp-Name"] = name
    return out


def steady(text):
    """The text with what differs from run to run given a fixed name."""
    text = re.sub(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", "<uuid>", text)
    text = re.sub(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z", "<time>", text)
    text = re.sub(r"\b01[0-9A-HJKMNP-TV-Z]{24}\b", "<ulid>", text)
    text = re.sub(r"((?:claude-code|codex|ci|human|test):)[0-9a-z]{4}\b", r"\1<sfx>", text)
    return re.sub(r"127\.0\.0\.1:\d+", "127.0.0.1:<port>", text)


def shown(reply):
    """A reply as text: its status, the headers that matter, its body."""
    kept = ["content-type", "allow", "www-authenticate", "cache-control", "x-accel-buffering", "mcp-session-id"]
    lines = [str(reply.status) + (" (still open)" if reply.open else "")]
    lines += [f"{name}: {reply.headers[name]}" for name in kept if name in reply.headers]
    return steady("\n".join(lines) + "\n\n" + reply.body)


def open_session(port, token=BUILDER, version=OLD):
    reply = send(port, "POST", "/mcp", headers(token), initialize(version))
    session = reply.headers["mcp-session-id"]
    send(port, "POST", "/mcp", headers(token, session, version), {"jsonrpc": "2.0", "method": "notifications/initialized"})
    return session


def transcript(port):
    out = []

    def go(name, method="POST", path="/mcp", heads=None, body=None, wait=10.0, hide=None):
        reply = send(port, method, path, headers() if heads is None else heads, body, wait)
        text = shown(reply)
        out.append((name, hide(text) if hide else text))
        return reply

    ping = request("ping")
    listing = request("tools/list")

    # Who gets in.
    go("no token", heads=headers(None), body=ping)
    go("an unknown token", heads=headers("nobody-0123456789abcdef0123"), body=ping)
    go("the wrong scheme", heads={**headers(None), "Authorization": f"Basic {BUILDER}"}, body=ping)
    go("a lower-case scheme", heads={**headers(None), "Authorization": f"bearer {BUILDER}"}, body=ping)
    go("a token with spaces around it", heads={**headers(None), "Authorization": f"Bearer   {BUILDER} "}, body=ping)
    go("no token and a bad host", heads={**headers(None), "Host": "evil.example"}, body=ping)
    go("a foreign host", heads={**headers(), "Host": "evil.example"}, body=ping)
    go("localhost", heads={**headers(), "Host": "localhost:1"}, body=ping)
    go("the IPv6 loopback", heads={**headers(), "Host": "[::1]:7474"}, body=ping)
    go("a bad host", heads={**headers(), "Host": "a b"}, body=ping)
    go("a foreign origin", heads={**headers(), "Origin": "https://evil.example"}, body=ping)

    # What a request must look like.
    go("PUT", "PUT", body=ping)
    go("PATCH", "PATCH", body=ping)
    go("HEAD", "HEAD")
    go("OPTIONS", "OPTIONS")
    go("PUT with no token", "PUT", heads=headers(None), body=ping)
    for accept in (None, "application/json", "text/event-stream", "*/*", "application/*, text/*",
                   "text/event-stream;q=0, application/json", "text/event-stream; q=0.5, application/json;q=0.1",
                   "APPLICATION/JSON, Text/Event-Stream"):
        go(f"accept {accept}", heads=headers(accept=accept), body=ping)
    for content in (None, "text/plain", "application/json; charset=utf-8", "Application/JSON", "application/jsonp"):
        go(f"content type {content}", heads=headers(content=content), body=ping)
    # Where the parser stopped is its own business; that it did is not.
    vague = lambda text: re.sub(r"(Parse error|Invalid request): [^\"]*(\\\"[^\"]*)*", r"\1: ...", text)
    go("not JSON", body="{nope", hide=vague)
    go("nothing at all", body="", hide=vague)
    go("a number", body="3", hide=vague)
    go("an empty batch", body="[]", hide=vague)
    go("a batch", body=[ping, ping], hide=vague)
    go("no method", body={"jsonrpc": "2.0", "id": 1}, hide=vague)
    go("the wrong jsonrpc", body={"jsonrpc": "1.0", "id": 1, "method": "ping"}, hide=vague)
    go("too long", body=" " * (4 * 1024 * 1024 + 1))
    go("too long and of the wrong type", heads=headers(content="text/plain"), body=" " * (4 * 1024 * 1024 + 1))
    go("as long as may be", body=" " * (4 * 1024 * 1024), hide=vague)
    go("another path", path="/anything/at?all=1", body=ping)
    go("the root", path="/", body=initialize())

    # Sessions.
    go("a request with no session", body=listing)
    go("a call with no session", body=request("tools/call", {"name": "task_list", "arguments": {}}))
    go("a notification with no session", body={"jsonrpc": "2.0", "method": "notifications/initialized"})
    go("a response with no session", body={"jsonrpc": "2.0", "id": 1, "result": {}})
    go("an unknown method with no session", body=request("no/such"))
    go("an unknown session", heads=headers(session="nope", version=OLD), body=listing)
    go("an unknown version", heads=headers(version="1999-01-01"), body=initialize())
    go("a version that is not the body's", heads=headers(version="2025-11-25"), body=initialize())
    go("a version that is the body's", heads=headers(version=OLD), body=initialize())
    for version in ("2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25", "2026-07-28", "2099-01-01", "x"):
        go(f"initialize at {version}", body=initialize(version))
    go("initialize without parameters", body=request("initialize"), hide=vague)
    session = open_session(port)
    mine = headers(session=session, version=OLD)
    go("the initialized notification", heads=mine, body={"jsonrpc": "2.0", "method": "notifications/initialized"})
    go("ping", heads=mine, body=ping)
    go("ping without a version", heads=headers(session=session), body=ping)
    go("a session with an unknown version", heads=headers(session=session, version="1999-01-01"), body=ping)
    go("a session with another version", heads=headers(session=session, version="2025-11-25"), body=ping)
    go("another token's session", heads=headers(HUMAN, session, OLD), body=ping)
    go("tools/list", heads=mine, body=listing)
    go("an unknown method", heads=mine, body=request("no/such"))
    go("resources/list", heads=mine, body=request("resources/list"))
    go("resources/templates/list", heads=mine, body=request("resources/templates/list"))
    go("prompts/list", heads=mine, body=request("prompts/list"))
    go("a string id", heads=mine, body=request("ping", id_="seven"))
    go("a call", heads=mine, body=request("tools/call", {"name": "task_list", "arguments": {}}))
    go("a call without arguments", heads=mine, body=request("tools/call", {"name": "task_list"}))
    go("a refused call", heads=mine, body=request("tools/call", {"name": "task_get", "arguments": {"seq": 999}}))
    go("an unknown tool", heads=mine, body=request("tools/call", {"name": "nope", "arguments": {}}))
    go("a call without a name", heads=mine, body=request("tools/call", {"arguments": {}}))
    go("a call without parameters", heads=mine, body=request("tools/call"))
    go("a call with a list of arguments", heads=mine, body=request("tools/call", {"name": "task_list", "arguments": []}))
    go("a call with null arguments", heads=mine, body=request("tools/call", {"name": "task_list", "arguments": None}))
    go("a null id", heads=mine, body=request("ping", id_=None))
    go("a fractional id", heads=mine, body=request("ping", id_=1.5))
    go("a negative id", heads=mine, body=request("ping", id_=-3))
    go("an error in a session", heads=mine, body={"jsonrpc": "2.0", "id": 9, "error": {"code": -1, "message": "no"}})
    go("logging/setLevel", heads=mine, body=request("logging/setLevel", {"level": "info"}))
    go("completion/complete", heads=mine, body=request("completion/complete", {
        "ref": {"type": "ref/prompt", "name": "x"}, "argument": {"name": "a", "value": "b"}}))
    go("a second initialize in a session", heads=mine, body=initialize())
    go("a response in a session", heads=mine, body={"jsonrpc": "2.0", "id": 9, "result": {}})
    go("an unknown notification", heads=mine, body={"jsonrpc": "2.0", "method": "notifications/none"})
    go("a cancellation", heads=mine, body={"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}})
    go("a call before initialized", heads=headers(session=send(port, "POST", "/mcp", headers(), initialize()).headers["mcp-session-id"], version=OLD), body=listing)

    # Streams.
    stream = headers(session=session, version=OLD, accept="text/event-stream", content=None)
    go("listening", "GET", heads=stream, wait=1.0)
    go("listening again", "GET", heads=stream, wait=1.0)
    go("listening without a session", "GET", heads=headers(accept="text/event-stream", version=OLD))
    go("listening to an unknown session", "GET", heads=headers(session="nope", accept="text/event-stream", version=OLD))
    go("listening for JSON", "GET", heads=headers(session=session, accept="application/json", version=OLD))
    go("listening at an unknown version", "GET", heads=headers(session=session, accept="text/event-stream", version="1999-01-01"))
    go("listening statelessly", "GET", heads=headers(accept="text/event-stream", version=NEW))
    answered = send(port, "POST", "/mcp", mine, ping)
    ids = re.findall(r"^id: ?(\S+)", answered.body, re.M)
    out.append(("event ids", " ".join(ids)))
    for number, last in enumerate(ids + ["9/999", "x", "0"]):
        go(f"resuming after event {number}", "GET", heads={**stream, "Last-Event-ID": last}, wait=1.0)

    # Goodbyes.
    go("deleting without a session", "DELETE", heads=headers(version=OLD))
    go("deleting an unknown session", "DELETE", heads=headers(session="nope", version=OLD))
    go("deleting at an unknown version", "DELETE", heads=headers(session=session, version="1999-01-01"))
    go("deleting statelessly", "DELETE", heads=headers(version=NEW))
    go("deleting", "DELETE", heads=mine)
    go("a call after deleting", heads=mine, body=ping)

    # Without sessions, as 2026-07-28 has it.
    go("discover", heads=modern(method="server/discover"), body=request("server/discover", modern=True))
    go("discover without a version", body=request("server/discover", modern=True))
    go("discover the old way", heads=headers(version=OLD), body=request("server/discover"))
    go("discover bare", body=request("server/discover"))
    go("a stateless list", heads=modern(method="tools/list"), body=request("tools/list", modern=True))
    call = request("tools/call", {"name": "task_list", "arguments": {}}, modern=True)
    go("a stateless call", heads=modern(name="task_list"), body=call)
    go("a stateless call without _meta", heads=modern(name="task_list"), body=request("tools/call", {"name": "task_list", "arguments": {}}))
    half = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "task_list", "arguments": {}, "_meta": {"io.modelcontextprotocol/protocolVersion": NEW}}}
    go("a stateless call with half its _meta", heads=modern(name="task_list"), body=half)
    odd = json.loads(json.dumps(call))
    odd["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"] = 3
    go("a stateless call with odd _meta", heads=modern(name="task_list"), body=odd)
    go("a stateless call with no version header", heads={**headers(), "Mcp-Method": "tools/call", "Mcp-Name": "task_list"}, body=call)
    go("a stateless call naming another version", heads={**modern(name="task_list"), "MCP-Protocol-Version": "2025-11-25"}, body=call)
    late = json.loads(json.dumps(call))
    late["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = "2099-01-01"
    go("a stateless call from the future", heads={**modern(name="task_list"), "MCP-Protocol-Version": "2099-01-01"}, body=late)
    go("a stateless call with versions that differ", heads=modern(name="task_list"), body=late)
    go("no method header", heads=headers(version=NEW, Mcp_Name="task_list"), body=call)
    go("another method header", heads={**modern(name="task_list"), "Mcp-Method": "tools/list"}, body=call)
    go("two method headers", heads=list(modern(name="task_list").items()) + [("Mcp-Method", "tools/call")], body=call)
    go("no name header", heads=modern(), body=call)
    go("another name header", heads=modern(name="task_get"), body=call)
    go("a name header in Base64", heads=modern(name="=?base64?" + base64.b64encode(b"task_list").decode() + "?="), body=call)
    go("a name header in bad Base64", heads=modern(name="=?base64?!!?="), body=call)
    go("a stateless ping", heads=modern(method="ping"), body=request("ping", modern=True))
    go("a stateless initialize", heads=modern(method="initialize"), body=initialize(NEW))
    go("a stateless unknown method", heads=modern(method="no/such"), body=request("no/such", modern=True))
    go("a stateless unknown tool", heads=modern(name="nope"), body=request("tools/call", {"name": "nope", "arguments": {}}, modern=True))
    go("a stateless refusal", heads=modern(name="task_get"), body=request("tools/call", {"name": "task_get", "arguments": {"seq": 999}}, modern=True))
    go("a stateless notification", heads=modern(method="notifications/cancelled"), body={
        "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1, "_meta": meta()}})
    go("a stateless response", heads=headers(version=NEW), body={"jsonrpc": "2.0", "id": 1, "result": {}})
    go("a version header alone", heads=headers(version=NEW), body=ping)

    # The floor.
    go("the page", "GET", "/watch", heads={}, hide=lambda text: text[:80] + str(len(text)))
    go("the page, posted to", "POST", "/watch", heads={}, body="")
    go("the page, by its head", "HEAD", "/watch", heads={})
    go("the page with a slash", "GET", "/watch/", heads={})
    for method, path in (("GET", "/watch/api/floor"), ("GET", "/watch/api/task/1"), ("POST", "/watch/api/floor"),
                         ("GET", "/watch/api/floor?after=x"), ("GET", "/watch/api/task/x"), ("GET", "/watch/api/task/"),
                         ("GET", "/watch/api/task/1/2"), ("GET", "/watch/api/floor?after="), ("DELETE", "/watch/api/task/1"),
                         ("GET", "/watch/api/floor?after=1&after=2"), ("GET", "/watch/api/task/99999999999999999999"),
                         ("GET", "/watch/api/task/%31"), ("GET", "/watch/api/floor?other=1&after=%31")):
        for token in (None, HUMAN):
            go(f"{method} {path} {'signed' if token else 'unsigned'}", method, path,
               heads={"Authorization": f"Bearer {token}"} if token else {})
    go("the floor, elsewhere", "GET", "/watch/api/floor", heads={"Authorization": f"Bearer {STRANGER}"})
    go("a task from elsewhere", "GET", "/watch/api/task/1", heads={"Authorization": f"Bearer {STRANGER}"})
    go("the floor's head", "HEAD", "/watch/api/floor", heads={"Authorization": f"Bearer {HUMAN}"})
    return out
