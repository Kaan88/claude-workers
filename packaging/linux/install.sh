#!/usr/bin/env bash
# Build and install model-gateway for the current Linux user.
set -euo pipefail

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
    printf '%s\n' 'Usage: packaging/linux/install.sh [model-gateway systemd-unit options]' \
        'Without options an existing user unit is kept. With options the unit is regenerated.'
    exit 0
fi
if [[ $(uname -s) != Linux ]]; then
    printf '%s\n' 'This installer needs Linux.' >&2
    exit 1
fi

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
bin="$HOME/.local/bin"
unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
unit="$unit_dir/model-gateway.service"
target=$(realpath -m -- "${CARGO_TARGET_DIR:-$repo/target}")
exe="$bin/model-gateway"

# A user unit needs the Claude CLI's absolute path. Explicit configuration wins.
options=("$@")
if [[ $# -eq 0 && ! -e "$unit" && ! -L "$unit" ]]; then
    export PATH="$bin:$PATH"
    if [[ -x "$bin/claude" ]]; then
        options=(--claude "$bin/claude")
    elif claude=$(type -P claude) && [[ $claude = /* ]]; then
        options=(--claude "$claude")
    else
        printf '%s\n' 'Install Claude Code and sign in with claude, then run this installer again.' >&2
        exit 1
    fi
fi

# Build for this Linux machine even if Cargo is configured to cross-compile.
host=$(rustc -vV | sed -n 's/^host: //p')
cargo build --release --locked --manifest-path "$repo/Cargo.toml" --bin model-gateway \
    --target "$host" --target-dir "$target"

mkdir -p -- "$bin" "$unit_dir"
tmp_bin=$(mktemp "$bin/.model-gateway.XXXXXX")
tmp_unit=
trap 'rm -f -- "$tmp_bin"; if [[ -n $tmp_unit ]]; then rm -f -- "$tmp_unit"; fi' EXIT
install -m 755 -- "$target/$host/release/model-gateway" "$tmp_bin"
mv -fT -- "$tmp_bin" "$exe"
printf 'Installed %s\n' "$exe"

if [[ $# -gt 0 || ( ! -e "$unit" && ! -L "$unit" ) ]]; then
    tmp_unit=$(mktemp "$unit_dir/.model-gateway.XXXXXX")
    "$exe" systemd-unit "${options[@]}" > "$tmp_unit"
    if ! cmp -s -- "$unit" "$tmp_unit"; then
        chmod 644 -- "$tmp_unit"
        mv -fT -- "$tmp_unit" "$unit"
    fi
fi

printf 'User unit: %s\n\n' "$unit"
cat <<'NEXT'
Run these commands as the current user:
  systemctl --user daemon-reload
  systemctl --user enable --now model-gateway
  systemctl --user restart model-gateway       # if the service was already running
  systemctl --user status model-gateway
  curl http://127.0.0.1:18090/v1/models        # for the default local endpoint

To start the service at boot when you are logged out, run loginctl enable-linger "$USER".
NEXT
