#!/usr/bin/env bash
#
# Build a release snapshot, install it into ~/.local/bin, then remove the
# release-profile artifacts. Extra arguments are forwarded to hird, so
# `scripts/install.sh --install-skill` installs the bundled skill in the same
# run.
#
# `--server` also builds hird-server, the central queue and the software
# factory, and installs it beside hird as ~/.local/bin/hird-server.

set -euo pipefail

# `--server` is this script's own; everything else goes to `hird --install`.
server=no
hird_args=()
for arg in "$@"; do
    case "$arg" in
        --server) server=yes ;;
        *) hird_args+=("$arg") ;;
    esac
done

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

cleanup_release() {
    local status=$?
    trap - EXIT
    if ! cargo clean --release --locked; then
        if (( status == 0 )); then
            status=1
        fi
    fi
    exit "$status"
}
trap cleanup_release EXIT

if [[ "$server" == yes ]]; then
    cargo build --release --locked -p hird -p hird-server
else
    cargo build --release --locked
fi

target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"
if [[ "$target_dir" != /* ]]; then
    target_dir="$repo_root/$target_dir"
fi

"$target_dir/release/hird" --install ${hird_args[@]+"${hird_args[@]}"}

if [[ "$server" == yes ]]; then
    bin_dir="$HOME/.local/bin"
    mkdir -p "$bin_dir"
    # Copied to a temporary name and renamed over the old one, so a server
    # that is running keeps the binary it started from.
    cp "$target_dir/release/hird-server" "$bin_dir/.hird-server.new"
    chmod 755 "$bin_dir/.hird-server.new"
    mv -f "$bin_dir/.hird-server.new" "$bin_dir/hird-server"
    echo "installed $bin_dir/hird-server — try: hird-server quickstart --tour"
fi
