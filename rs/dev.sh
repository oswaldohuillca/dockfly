#!/bin/sh
# Run a command in the Rust dev container, e.g. `rs/dev.sh cargo test`.
# The repo (or worktree) is mounted at its own path so ../internal and ../web resolve.
set -e
root=$(git rev-parse --show-toplevel)
docker image inspect dockfly-rs-dev >/dev/null 2>&1 || docker build -t dockfly-rs-dev -f "$root/rs/Dockerfile.dev" "$root/rs"
cargo_home="${XDG_CACHE_HOME:-$HOME/.cache}/dockfly-rs-cargo"
mkdir -p "$cargo_home"
# One container at a time across all worktrees, with capped memory and CPU: parallel builds
# once used up the RAM and systemd-oomd killed the desktop session.
exec 9>"$cargo_home/dev.lock"
flock 9
exec docker run --rm -i $( [ -t 0 ] && echo -t ) \
  --user "$(id -u):$(id -g)" \
  -v "$cargo_home:/cargo" -e CARGO_HOME=/cargo \
  -e CARGO_TARGET_DIR="$root/rs/target/dev" \
  -v "$root:$root" -w "$root/rs" \
  --network host \
  --memory 7g --memory-swap 7g --cpus 6 -e CARGO_BUILD_JOBS=4 \
  dockfly-rs-dev "$@"
