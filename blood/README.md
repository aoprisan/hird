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

Some things here are copies, all made by `sync.py` and committed: the SQLite
source in `vendor/`, from the `libsqlite3-sys` crate, so both servers run the
same version, `catalog.blood`, from the tool descriptions the Rust server
serves, `schema.blood`, from the migrations, `assets.blood`, the skill and
the OpenCode plugin that installing writes out, and `page.blood`, the page in
`src/web/index.html`. After upgrading that crate, or
changing any of those, copy them again:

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

## Where it differs

- A request that cannot open a connection is refused, but the server stays up
  for the client's next try. The Rust server exits.
- It speaks MCP 2025-06-18, 2025-11-25 and 2026-07-28. The Rust server also
  speaks the older revisions.
- Arguments of the wrong type are refused in different words.

## Adding a migration

Port whatever the new schema changes, then raise `KNOWN_SCHEMA` in
`server.blood`. Until then this server refuses the migrated database.
