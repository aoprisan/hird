# `hird mcp` in Blood

A second implementation of the MCP server, written in
[Blood](https://github.com/anomalyco/blood) 0.0.23. The Rust `hird` is still
the one to install; this one is an experiment, on a pre-alpha compiler.

It serves the same eighteen tools over stdio, reads the same `config.toml` and
environment, and works the same database, so agents on either server can share
a queue. It does nothing else: the CLI, the TUI and the web board are Rust.

The database belongs to the Rust binary. This server never creates or migrates
one, and will not open a schema other than the version it was written for. Run
any `hird` command, such as `hird ls`, to create or migrate it.

## Building

```sh
cd blood && blood build  # writes ./server
```

Two things here are copies, both made by `sync.py` and committed: the SQLite
source in `vendor/`, from the `libsqlite3-sys` crate, so both servers run the
same version, and `catalog.blood`, from the tool descriptions the Rust server
serves. After upgrading that crate, or changing a tool's description or
arguments, copy them again:

```sh
cargo build
python3 blood/sync.py target/debug/hird
```

`prose.blood` holds the instructions and is kept by hand.

Register it as you would `hird`: the command is `blood/server mcp`, and it
takes the same flags.

## Testing

```sh
just test-blood
```

This runs Blood's own checks, then the Rust suite's MCP tests against this
server. `HIRD_MCP_BIN` is what points them here. One of them requires both
servers to offer identical tools and instructions, so a change to one that
misses the other fails.

## The central queue

`hird-server` is here too: the roster, the factory, `/watch`, `quickstart` and
its tour. It is a second program in the same package, and the only one that
links HTTP:

```sh
cd blood && blood build central.main -o hird-server
```

`sync.py` copies the watch page from `server/src/watch.html`, and, given the
Rust server as well, the factory's tools and the help text:

```sh
python3 blood/sync.py target/debug/hird target/debug/hird-server
```

`tests/central_test.py` checks a server from the outside, whichever language
it is written in, and compares two of them reply by reply:

```sh
python3 blood/tests/central_test.py blood/hird-server --hird target/debug/hird --against target/debug/hird-server
```

It differs from the Rust server in these ways:

- A roster that is not TOML, or has a value of the wrong type, is refused in
  different words, as is a body that is not JSON.
- A mistyped option is refused without a suggestion of the one it resembles.
- Ctrl-C ends open event streams at once and gives other connections five
  seconds to finish. The Rust server waits for as long as either stays open.
- Request headers may take 8 KiB and 32 lines.

## Where it differs

- A request that cannot open a connection is refused, but the server stays up
  for the client's next try. The Rust server exits.
- It speaks MCP 2025-06-18, 2025-11-25 and 2026-07-28. The Rust server also
  speaks the older revisions.
- When several arguments are wrong, the one named first may differ, and a
  whole number too large for 64 bits is named as it was written.

## Adding a migration

Port whatever the new schema changes, then raise `KNOWN_SCHEMA` in
`server.blood`. Until then this server refuses the migrated database.
