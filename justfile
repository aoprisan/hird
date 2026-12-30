# hird — development tasks.
# `just` with no arguments lists what is available.

default:
    @just --list

# Everything CI would check: formatting, lints, the test suite and the site.
check: fmt-check lint test site-check

build:
    cargo build

release:
    cargo build --release

test:
    cargo test --workspace --all-targets

# Serve a queue over HTTP from a roster (the factory example by default;
# replace its REPLACE-ME tokens before exposing it to anyone).
serve roster="examples/factory-roster.toml" port="7474":
    cargo run --quiet -p hird-server -- --roster {{roster}} --port {{port}}

# Set up a software factory to try (in ./hird-factory), print the guide, and serve it.
quickstart *args:
    cargo run --quiet -p hird-server -- quickstart {{args}}

# Watch a factory run live: a throwaway hird-server, a crew of builders,
# reviewers, CI and a human working it, and the floor at /watch.
floor port="7474": build
    cargo build --quiet -p hird-server
    python3 examples/factory-floor.py --port {{port}}

# The factory's own tests: every transition against the table, and the races.
test-factory:
    cargo test -p hird-factory

# Build the Blood `hird` and put it through the same integration tests.
# Needs the Blood 0.0.27 toolchain; `check` does not run this.
test-blood: build
    cargo build -p hird-server
    python3 blood/sync.py target/debug/hird target/debug/hird-server
    cd blood && blood check --all-errors && blood test && blood build
    HIRD_BIN="$PWD/blood/hird" cargo test --tests

# Build the Blood `hird-server` and hold it against the Rust one: the same
# checks on both, then the same requests, options and directories to each.
test-blood-server: build
    cargo build -p hird-server
    cd blood && blood build central.main -o hird-server
    python3 blood/tests/central_test.py blood/hird-server --hird target/debug/hird --against target/debug/hird-server

# Just the fast in-process tests, without spawning the binary.
test-unit:
    cargo test --lib

lint:
    cargo clippy --workspace --all-targets -- -D warnings

fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all --check

# Install `hird` into ~/.cargo/bin.
install:
    cargo install --path . --locked

docs:
    cargo doc --no-deps --open

# Open the static usage guide — the same files GitHub Pages publishes.
site:
    #!/usr/bin/env bash
    set -euo pipefail
    for opener in xdg-open open; do
        if command -v "$opener" >/dev/null; then exec "$opener" docs/index.html; fi
    done
    echo "open docs/index.html in a browser"

# Check the site's own links and assets, the way CI does.
site-check:
    .github/scripts/check-docs-links.sh

# Run the example scripts end to end against throwaway databases.
examples: build
    #!/usr/bin/env bash
    set -euo pipefail
    export HIRD_BIN="$PWD/target/debug/hird"
    ./examples/manual-dispatch.sh
    ./examples/swarm-plan.sh
    ./examples/plan-file.sh
    ./examples/witness.sh
    ./examples/exhibit.sh
    ./examples/tenure.sh
    ./examples/question.sh
    ./examples/footing.sh
    ./examples/review.sh
    ./examples/verdict.sh
    ./examples/dispatch-hook.sh
    ./examples/recess.sh
    ./examples/events.sh
    ./examples/protocol.sh
    ./examples/links.sh

# Where this machine's database lives.
db-path:
    cargo run --quiet -- db-path

# Run the TUI against a throwaway database seeded with sample tasks.
demo:
    #!/usr/bin/env bash
    set -euo pipefail
    db="$(mktemp -d)/hird.db"
    export HIRD_DB="$db"
    cargo build --quiet
    bin="target/debug/hird"
    "$bin" add "Port the config loader to serde" --priority 3 \
        --path "src/config.rs" --path "tests/config.rs" \
        --body "Keep the env-var precedence. Tests in tests/config.rs must pass." >/dev/null
    "$bin" add "Fix the flaky renderer test" --path "src/tui/**" >/dev/null
    "$bin" add "Write the release notes" --priority -1 --needs 1,2 >/dev/null
    # Someone is already in the config loader, so the board has a live overlap
    # and one blocked task to show off.
    "$bin" add "Audit the config tests" --path "tests/**" >/dev/null
    # Linked to task 1, which declares tests/config.rs — so opening task 4
    # (tests/**) shows recall carrying this fact across, with its provenance.
    "$bin" mem add "Integration tests need HIRD_DB set or they touch the real database" \
        --tags testing --task 1 >/dev/null
    # Anchored to files that really exist in this checkout, so the Memory tab
    # has a footing to show — `f` there filters to whatever has moved since.
    "$bin" mem add "The witness only fingerprints what git already calls dirty" \
        --tags witness --path src/witness.rs >/dev/null
    "$bin" mem add "Every migration is numbered and applied on open" \
        --tags schema --path src/db.rs >/dev/null
    echo "demo database: $db"
    "$bin" tui

# Delete build artifacts.
clean:
    cargo clean
