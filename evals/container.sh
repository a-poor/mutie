#!/bin/sh
# Run an eval stage on public projects without giving them access to this machine.
# usage: evals/container.sh STAGE [options], e.g. evals/container.sh start --lang rust
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$root/target/evals/public"
exec docker run --rm --init --cap-drop ALL --security-opt no-new-privileges --pids-limit 4096 \
  -v "$root/evals:/evals:ro" -v mutie-evals-work:/work -v "$root/target/evals/public:/out" \
  -e CARGO_BUILD_JOBS=4 -e PYTHONDONTWRITEBYTECODE=1 mutie-evals "$@"
