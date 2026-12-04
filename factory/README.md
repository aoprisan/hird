# hird-factory

The policy behind [hird](https://github.com/aoprisan/hird)'s software
factory: roles, derived stages, and the transition table between them.

This crate is a library for
[`hird-server`](https://crates.io/crates/hird-server), which is the only way
into a factory. To run one, install the server:

```sh
cargo install hird-server --locked
hird-server quickstart --tour   # a factory to try, a guided tour, and a server
```

What it holds:

- **Roles**: `builder`, `reviewer`, `ci` and `human`, granted by the
  server's roster and nowhere else.
- **Stages**: `ready → claimed → built → in_review → approved → merged`,
  plus `escalated` and `cancelled`. They are derived from what the queue
  already records, never stored.
- **The gate**: consulted inside the transactions that claim and finish
  work. It keeps builders off reviews, keeps any harness that held the work
  from reviewing it, and holds dependents until what they wait on is
  merged.
- **The transitions**: every allowed move as data, tested against every
  action at every stage under every role.

The design is
[DESIGN.md §33](https://github.com/aoprisan/hird/blob/main/DESIGN.md), and
[the factory page](https://aoprisan.github.io/hird/factory.html) steps
through a release.

Licensed under MIT or Apache-2.0, at your option.
