#!/usr/bin/env bash
# Build and install model-gateway for the current Linux user.
set -euo pipefail

if [[ ${1:-} == --help || ${1:-} == -h ]]; then
    printf '%s\n' 'Usage: gateway/packaging/linux/install.sh [model-gateway systemd-unit options]' \
        'Without options an existing user unit is kept. With options the unit is regenerated.'
    exit 0
fi
if [[ $(uname -s) != Linux ]]; then
    printf '%s\n' 'This installer needs Linux.' >&2
    exit 1
fi

crate=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
bin="$HOME/.local/bin"
unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
unit="$unit_dir/model-gateway.service"
target=$(realpath -m -- "${CARGO_TARGET_DIR:-$crate/target}")
exe="$bin/model-gateway"

# Accept only unit/serving options. Help and version in the gateway CLI can exit
# successfully without generating a unit.
options=()
has_claude=false
config=
while (($#)); do
    case $1 in
        --allow-public)
            options+=("$1")
            shift
            ;;
        --host|--port|--mcp-port|--keys|--state-dir|--cors-origin|--trusted-proxy|--client-ip-header|\
--key-file|--claude|--model|--codex|--codex-model|--image-model|--effort|--config|--limits-in|\
--max-runs|--max-body|--max-messages|--max-tools|--max-schema|--max-system|--max-calls|\
--max-rounds|--max-images|--max-image-bytes|--output-tokens|--ignore-max-tokens-from|--client-note|\
--thinking|--followup-timeout|--session-idle-timeout|--codex-session-idle-timeout|--agy-session-idle-timeout|--run-timeout|--auth-failures|--lockout|--heartbeat)
            if (($# < 2)) || [[ -z $2 || $2 == --* ]]; then
                printf 'Missing value for %s.\n' "$1" >&2
                exit 2
            fi
            if [[ $1 == --claude ]]; then has_claude=true; fi
            if [[ $1 == --config ]]; then config=$2; fi
            options+=("$1" "$2")
            shift 2
            ;;
        *)
            printf 'Unknown installer option: %s\n' "$1" >&2
            exit 2
            ;;
    esac
done

write_unit=false
if (("${#options[@]}")) || [[ ! -e "$unit" && ! -L "$unit" ]]; then
    write_unit=true
fi

# Respect a CLI path supplied in a gateway configuration file as well.
if [[ -n $config ]] && grep -Eq '^[[:space:]]*claude[[:space:]]*=' -- "$config"; then
    has_claude=true
fi
if $write_unit && ! $has_claude; then
    export PATH="$bin:$PATH"
    if claude=$(type -P claude); then
        # Keep the CLI's symlink so it follows updates. The unit needs an absolute path.
        [[ $claude = /* ]] || claude="$PWD/$claude"
        options+=(--claude "$claude")
    else
        printf '%s\n' 'Install Claude Code and sign in with claude, then run this installer again.' >&2
        exit 1
    fi
fi

# Build for this Linux machine even if Cargo is configured to cross-compile.
host=$(rustc -vV | sed -n 's/^host: //p')
cargo build --release --locked --manifest-path "$crate/Cargo.toml" --bin model-gateway \
    --target "$host" --target-dir "$target"

mkdir -p -- "$bin" "$unit_dir"
tmp_bin=$(mktemp "$bin/.model-gateway.XXXXXX")
tmp_unit=
tmp_backup=
cleanup() {
    rm -f -- "$tmp_bin"
    if [[ -n $tmp_unit ]]; then rm -f -- "$tmp_unit"; fi
    if [[ -n $tmp_backup ]]; then rm -f -- "$tmp_backup"; fi
}
trap cleanup EXIT
install -m 755 -- "$target/$host/release/model-gateway" "$tmp_bin"
mv -fT -- "$tmp_bin" "$exe"
printf 'Installed %s\n' "$exe"

if $write_unit; then
    tmp_unit=$(mktemp "$unit_dir/.model-gateway.XXXXXX")
    "$exe" systemd-unit "${options[@]}" > "$tmp_unit"
    if ! grep -Fxq '[Service]' "$tmp_unit" || ! grep -Eq '^ExecStart=.+' "$tmp_unit"; then
        printf '%s\n' 'model-gateway did not generate a service unit with ExecStart.' >&2
        exit 1
    fi
    if ! cmp -s -- "$unit" "$tmp_unit"; then
        chmod 644 -- "$tmp_unit"
        if [[ -e "$unit" || -L "$unit" ]]; then
            tmp_backup=$(mktemp "$unit_dir/.model-gateway-backup.XXXXXX")
            cp -pL -- "$unit" "$tmp_backup"
            mv -fT -- "$tmp_backup" "$unit.bak"
            printf 'Previous user unit: %s\n' "$unit.bak"
        fi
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
