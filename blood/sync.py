#!/usr/bin/env python3
"""Bring in what the Blood hird shares with the Rust one.

  python3 blood/sync.py [path/to/hird [path/to/hird-server]]

Copies SQLite's source out of the libsqlite3-sys crate the Rust build already
uses, so both run the same SQLite; schema.blood from the migrations in
src/db.rs; assets.blood from the skill and the OpenCode plugin the Rust binary
embeds; page.blood and watch_page.blood from the pages in src/web/index.html and
server/src/watch.html; and, from the given Rust binaries, catalog.blood and
factory_catalog.blood with the tool descriptions they serve and
central_help.blood with what `hird-server --help` says. Without a binary its
files are left alone.
"""
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent


def vendor_sqlite():
    lock = (HERE.parent / "Cargo.lock").read_text()
    version = lock.split('name = "libsqlite3-sys"\nversion = "')[1].split('"')[0]
    home = pathlib.Path(os.environ.get("CARGO_HOME", pathlib.Path.home() / ".cargo"))
    found = sorted(home.glob(f"registry/src/*/libsqlite3-sys-{version}/sqlite3"))
    if not found:
        sys.exit(f"libsqlite3-sys {version} is not in {home}; run `cargo fetch` first")
    (HERE / "vendor").mkdir(exist_ok=True)
    for name in ("sqlite3.c", "sqlite3.h"):
        shutil.copy(found[0] / name, HERE / "vendor" / name)
    print(f"vendor/: SQLite from libsqlite3-sys {version}")


def write_schema():
    source = (HERE.parent / "src/db.rs").read_text()
    body = source.split("const MIGRATIONS: &[&str] = &[\n")[1].split("\n];")[0]
    out = [
        "/// The database schema, as the numbered migrations every hird applies in order.",
        "/// Copied from `src/db.rs` by sync.py; do not edit it by hand.",
        "namespace schema",
        "",
        "pub fn migrations() -> Vec<str> {",
        "    [",
    ]
    steps = re.findall(r'((?:    //[^\n]*\n)+)    r#"\n(.*?)"#,', body, re.S)
    assert len(steps) == body.count('r#"')
    for comment, sql in steps:
        out += ["        " + line.strip() for line in comment.splitlines()]
        out.append('        r#"\n' + sql + '"#,')
    out += ["    ]", "}", ""]
    (HERE / "schema.blood").write_text("\n".join(out))
    print(f"schema.blood: {len(steps)} migrations")


def write_assets():
    out = [
        "/// The files the installer writes out, copied whole by sync.py from the ones the",
        "/// Rust binary embeds; do not edit them here.",
        "namespace assets",
        "",
    ]
    for name, path in (("SKILL", "skills/hird/SKILL.md"), ("OPENCODE_PLUGIN", "src/usage_hook/opencode.js")):
        text = (HERE.parent / path).read_text()
        assert '"##' not in text and "\r" not in text
        out += [f"/// `{path}`", f'pub const {name}: str = r##"{text}"##', ""]
    (HERE / "assets.blood").write_text("\n".join(out))
    print("assets.blood: the skill and the OpenCode plugin")


def write_page():
    html = (HERE.parent / "src/web/index.html").read_text()
    fence = "#"
    while '"' + fence in html:
        fence += "#"
    out = [
        "/// The page `hird web` serves. Copied from `src/web/index.html` by sync.py; do",
        "/// not edit it by hand.",
        "namespace page",
        "",
        f'pub const HTML: str = r{fence}"{html}"{fence}',
        "",
        'test "the page is the one in src/web" {',
        "    provide { std.sys.SystemFs } {",
        '        assert std.sys.Fs.read_text("../src/web/index.html")? == HTML',
        "    }",
        "}",
        "",
    ]
    (HERE / "page.blood").write_text("\n".join(out))
    print("page.blood: written")


def tools(binary):
    with tempfile.TemporaryDirectory() as scratch:
        env = dict(os.environ, HIRD_DB=f"{scratch}/hird.db", XDG_CONFIG_HOME=scratch, HIRD_PROJECT=scratch)
        requests = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "sync", "version": "0"}}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        ]
        server = subprocess.Popen([binary, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=env)
        for request in requests:
            server.stdin.write(json.dumps(request) + "\n")
        server.stdin.flush()
        for line in server.stdout:
            answer = json.loads(line)
            if answer.get("id") == 2:
                server.stdin.close()
                server.wait()
                return answer["result"]["tools"]
    sys.exit("the server never listed its tools")


def write_catalog(name, about, listed):
    out = [
        f"/// {about}, as the Rust server describes them. Written by sync.py; do not",
        "/// edit it by hand.",
        f"namespace {name}",
        "",
        "pub fn tools() -> Vec<mcp.Tool> fails { mcp.Error } {",
        "    [",
    ]
    for tool in listed:
        schema = json.dumps(tool["inputSchema"], ensure_ascii=False, separators=(",", ":"))
        assert '"##' not in schema + tool["description"]
        out.append(f'        mcp.Tool.new("{tool["name"]}", r##"{tool["description"]}"##, mcp.Schema.parse(r##"{schema}"##)?),')
    out += ["    ]", "}", ""]
    (HERE / f"{name}.blood").write_text("\n".join(out))
    print(f"{name}.blood: {len(listed)} tools")


def write_watch_page():
    page = (HERE.parent / "server/src/watch.html").read_text()
    assert '"###' not in page
    (HERE / "watch_page.blood").write_text(
        "/// The page at `/watch`. Copied from `server/src/watch.html` by sync.py; do not\n"
        "/// edit it by hand.\n"
        f'namespace watch_page\n\npub const HTML: str = r###"{page}"###\n')
    print("watch_page.blood: written")


def server_tools(binary):
    """What `hird-server` serves to a worker in a factory."""
    token = "sync-token-0123456789abcdef"
    version = "2026-07-28"
    with tempfile.TemporaryDirectory() as scratch:
        roster = pathlib.Path(scratch, "roster.toml")
        roster.write_text(f'project = "{scratch}"\n[[worker]]\ntoken = "{token}"\nidentity = "sync"\nroles = ["human"]\n')
        env = dict(os.environ, HOME=scratch, XDG_CONFIG_HOME=scratch, XDG_DATA_HOME=scratch)
        server = subprocess.Popen([binary, "--roster", str(roster), "--db", f"{scratch}/q.db", "--port", "0"],
                                  stdout=subprocess.PIPE, text=True, env=env)
        try:
            address = server.stdout.readline().split()[2]
            meta = {f"io.modelcontextprotocol/{key}": value for key, value in (
                ("protocolVersion", version), ("clientInfo", {"name": "sync", "version": "0"}), ("clientCapabilities", {}))}
            body = {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {"_meta": meta}}
            asked = urllib.request.Request(f"{address}/mcp", json.dumps(body).encode(), {
                "Authorization": f"Bearer {token}", "Content-Type": "application/json",
                "Accept": "application/json, text/event-stream", "MCP-Protocol-Version": version,
                "Mcp-Method": "tools/list"})
            local = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            text = local.open(asked, timeout=30).read().decode()
        finally:
            server.kill()
            server.wait()
    said = next(line[5:] for line in text.splitlines() if line.startswith("data:") and line[5:].strip())
    return [tool for tool in json.loads(said)["result"]["tools"] if tool["name"].startswith("factory_")]


def write_help(binary):
    out = [
        "/// What `hird-server --help` prints, taken from the Rust binary by sync.py; do",
        "/// not edit it by hand.",
        "namespace central_help",
    ]
    for name, args in (("LONG", ["--help"]), ("SHORT", ["-h"]), ("QUICKSTART_LONG", ["quickstart", "--help"]),
                       ("QUICKSTART_SHORT", ["quickstart", "-h"])):
        text = subprocess.run([binary, *args], capture_output=True, text=True, check=True).stdout
        assert '"#' not in text
        out += ["", f'pub const {name}: str = r#"{text}"#']
    (HERE / "central_help.blood").write_text("\n".join(out) + "\n")
    print("central_help.blood: written")


vendor_sqlite()
write_schema()
write_assets()
write_page()
write_watch_page()
if len(sys.argv) > 1:
    write_catalog("catalog", "The tools", tools(os.path.abspath(sys.argv[1])))
if len(sys.argv) > 2:
    server = os.path.abspath(sys.argv[2])
    write_catalog("factory_catalog", "The factory's tools", server_tools(server))
    write_help(server)
