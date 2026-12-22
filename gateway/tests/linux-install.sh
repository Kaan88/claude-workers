#!/usr/bin/env bash
# Exercises the installer against fake Rust tools and a scratch home. No service is started.
set -euo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
installer="$repo/gateway/packaging/linux/install.sh"
export EXPECTED_MANIFEST="$repo/gateway/Cargo.toml"
tmp_root=$(cd -- "${TMPDIR:-/tmp}" && pwd)
scratch=$(mktemp -d "$tmp_root/model-gateway-install.XXXXXX")
trap 'case "$scratch" in "$tmp_root"/model-gateway-install.*) rm -rf -- "$scratch";; esac' EXIT
export HOME="$scratch/home" XDG_CONFIG_HOME="$scratch/config" CARGO_TARGET_DIR="$scratch/target"
mkdir -p "$scratch/tools" "$HOME/.local/bin"
export PATH="$scratch/tools:$PATH"

cat > "$scratch/tools/uname" <<'SH'
#!/bin/bash
echo Linux
SH
cat > "$scratch/tools/rustc" <<'SH'
#!/bin/bash
echo 'host: fixture-linux'
SH
cat > "$HOME/.local/bin/claude" <<'SH'
#!/bin/bash
exit 0
SH
cat > "$scratch/tools/cargo" <<'SH'
#!/bin/bash
set -e
[[ $# == 11 && $4 == --manifest-path && $5 == "$EXPECTED_MANIFEST" ]]
[[ ${10} == --target-dir && ${11} == "$CARGO_TARGET_DIR" ]]
mkdir -p "$CARGO_TARGET_DIR/fixture-linux/release"
cat > "$CARGO_TARGET_DIR/fixture-linux/release/model-gateway" <<'BIN'
#!/bin/bash
[[ $1 == systemd-unit ]] || exit 1
shift
case "${FAKE_UNIT:-valid}" in
    version) printf '%s\n' 'model-gateway 0.1.0'; exit 0 ;;
    fail) exit 3 ;;
esac
printf '[Service]\nExecStart=%s %s\n' "$0" "$*"
BIN
SH
chmod +x "$scratch/tools/"* "$HOME/.local/bin/claude"

unit="$XDG_CONFIG_HOME/systemd/user/model-gateway.service"
cd -- "$scratch"
bash "$installer" --session-idle-timeout 3200 --codex-session-idle-timeout 1200 --agy-session-idle-timeout 900 --port 18100 > /dev/null
grep -F -- "--agy-session-idle-timeout 900" "$unit"
grep -F -- "--codex-session-idle-timeout 1200" "$unit"
grep -F -- "--session-idle-timeout 3200" "$unit"
grep -F -- "--port 18100 --claude $HOME/.local/bin/claude" "$unit"
cp -- "$unit" "$scratch/original"
bash "$installer" > /dev/null
cmp -- "$scratch/original" "$unit"

for flag in --version --unknown --port; do
    if bash "$installer" "$flag" > /dev/null 2>&1; then
        printf 'Invalid option was accepted: %s\n' "$flag" >&2
        exit 1
    fi
    cmp -- "$scratch/original" "$unit"
done
for kind in version fail; do
    if FAKE_UNIT=$kind bash "$installer" --port 18101 > /dev/null 2>&1; then
        printf 'Invalid generated unit was accepted: %s\n' "$kind" >&2
        exit 1
    fi
    cmp -- "$scratch/original" "$unit"
    [[ ! -e "$unit.bak" ]]
done
bash "$installer" --port 18101 --claude "$HOME/.local/bin/claude" > /dev/null
cmp -- "$scratch/original" "$unit.bak"
grep -F -- "--port 18101 --claude $HOME/.local/bin/claude" "$unit"
[[ $(grep -o -- '--claude' "$unit" | wc -l) -eq 1 ]]
bash "$installer" --port 18101 --claude "$HOME/.local/bin/claude" > /dev/null
cmp -- "$scratch/original" "$unit.bak"
printf '%s\n' 'Linux installer regression tests passed.'
