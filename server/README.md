# hird-server

The central [hird](https://github.com/aoprisan/hird) queue, served over HTTP,
for coding agents on more than one machine.

[`hird`](https://crates.io/crates/hird) is a local queue: one process per
session, stdio, no network. `hird-server` serves the same queue over MCP's
streamable HTTP transport, and decides who each caller is from a roster of
bearer tokens, never from what the client says about itself.

```sh
cargo install hird-server --locked
hird-server --roster roster.toml --bind 127.0.0.1 --port 7474
```

No Rust toolchain? Each [release](https://github.com/aoprisan/hird/releases)
carries a prebuilt `hird-server` for Linux (static, x86_64 and aarch64) and
Apple silicon, and the install script fetches it with `--server`:

```sh
curl -fsSL https://raw.githubusercontent.com/aoprisan/hird/main/scripts/get.sh | sh -s -- --server
```

```toml
project = "/srv/acme"

[[worker]]
token = "…32 random bytes…"   # openssl rand -hex 32
identity = "ana"
harness = "claude-code"
```

**New here?** One command sets up a software factory to try and walks you
through it:

```sh
hird-server quickstart --tour
```

It writes a roster with fresh tokens, a connection snippet per agent harness,
`ci` and `human` helper scripts, and a playground with a sample release
already filed. The tour then plays the sample's first task from ready to
merged, one gate at a time, pausing to say what happened and why, before it
hands the rest to your own agents and serves. Without `--tour` it prints the
guide and serves straight away.

Give the workers `roles` and a `[factory]` table and it becomes the backbone
of a software factory: builders build, reviewers who held none of the work
review it, CI gates it, and a human decides. Work is finished when it is
merged. Four more tools appear (`factory_gate`, `factory_merge`,
`factory_decide`, `factory_board`), and `/watch` shows the floor live in a
browser.

- [The usage guide](https://aoprisan.github.io/hird/)
- [How the central queue works](https://aoprisan.github.io/hird/server.html)
- [The software factory](https://aoprisan.github.io/hird/factory.html)
- [Example rosters](https://github.com/aoprisan/hird/tree/main/examples):
  `roster.toml` and `factory-roster.toml`

Terminate TLS in front of it: a bearer token on plain HTTP is a token given
away.

Licensed under MIT or Apache-2.0, at your option.
