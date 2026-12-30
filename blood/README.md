# hird in Blood

A second implementation of hird, written in
[Blood](https://github.com/anomalyco/blood) 0.0.28: the whole `hird` command,
with its MCP server, terminal board, web board, hooks and installer, and
`hird-server`. The Rust programs are still the ones to install. This is an
experiment on a pre-alpha compiler, whose TLS and cryptography nobody has
audited; nothing here uses either.

It reads the same `config.toml` and environment and works the same database, so
agents on either one can share a queue. Either one creates the database, and
either one migrates it.

## Building

```sh
cd blood
blood build                               # writes ./hird
blood build central.main -o hird-server   # writes ./hird-server
```

They are two programs in one package, and only `hird-server` links HTTP.

Some files are copies, made by `sync.py` and committed:

| File | Copied from |
|---|---|
| `vendor/` | the SQLite source in the `libsqlite3-sys` crate, so all run the same version |
| `schema.blood` | the migrations in `src/db.rs` |
| `assets.blood` | the skill and the OpenCode plugin that installing writes out |
| `page.blood`, `watch_page.blood` | `src/web/index.html` and `server/src/watch.html` |
| `catalog.blood`, `factory_catalog.blood` | the tool descriptions the Rust servers serve |
| `central_help.blood` | what the Rust `hird-server --help` prints |

After changing any of those, copy them again:

```sh
cargo build --workspace
python3 blood/sync.py target/debug/hird target/debug/hird-server
```

`prose.blood` holds the server's instructions and is kept by hand.

## Testing

```sh
just test-blood
just test-blood-server
```

The first runs Blood's own checks, then every Rust integration test against
`blood/hird`; `HIRD_BIN` is what points them here. One of those tests requires
both programs to offer identical tools and instructions, so a change to one that
misses the other fails.

The second runs `tests/central_test.py`, which checks a server from the outside
whichever language it is written in, then sends the same requests, options and
directories to the Rust and the Blood server and compares what comes back.

The example scripts take `HIRD_BIN` too:

```sh
HIRD_BIN=$PWD/blood/hird ./examples/review.sh
```

## Where it differs

What the commands do, print and store is the same, and so are exit codes.
These are not:

- **Words for mistakes.** A mistyped option or number is refused in Blood's
  words, not clap's, and mostly without suggesting the option it resembles, and
  so is a request body that is not JSON. When several arguments of a tool are
  wrong, the one named first may differ.
- **Broken TOML.** When a Codex config or a roster has two mistakes, each may
  name a different one. A line break right beside the `=` inside an inline
  table is refused here. Either way the file is left alone.
- **`hird mcp`** stays up when a request cannot open a connection. The Rust
  server exits.
- **`hird tui`** does not blink what is overdue or clashing; it only colours
  it.
- **`hird web`** drops a request over 64 KiB.
- **`hird-server`** takes at most 8 KiB and 32 lines of request headers, and on
  Ctrl-C gives open connections five seconds to finish. The Rust server waits
  for as long as they stay open.
- **`hird-server` is one thread** and answers one request at a time. How it does
  under load has not been measured.

## Adding a migration

Run `sync.py`, which copies the new one into `schema.blood`, then port whatever
reads or writes what changed.
