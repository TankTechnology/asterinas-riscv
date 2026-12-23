#!/bin/sh
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
tools=/data/apps/megrez-rust-1.85.1/bin
workspace=${1:?pass the build workspace directory}
IFS= read -r build < "$workspace/selected-build"
cli=$build/code-oss
profile=/data/asterinas-development/users/$(id -u)/vscodium-rust
export PATH="$tools:$PATH"
test "$(id -u)" -ne 0
test -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}"
session=$(mktemp -d "$profile/workspace.XXXXXX")
test -d "$session" && test -O "$session"
printf 'Workspace evidence: %s\n' "$session"
cp -a "$profile/extensions" "$session/extensions"
mkdir -p "$session/project/cli/src" "$session/user-data/User"
cp "$root/settings.json" "$session/user-data/User/settings.json"
# Trust only the offline fixture in the throwaway acceptance profile.
python3 - "$session" <<'PY'
import json, sqlite3, sys
from pathlib import Path
session = Path(sys.argv[1])
folder = session / "shared-data/sharedStorage"
folder.mkdir(parents=True,exist_ok=True)
with sqlite3.connect(folder / "state.vscdb") as db:
    db.execute("CREATE TABLE IF NOT EXISTS ItemTable(key TEXT PRIMARY KEY, value BLOB)")
    value = {"uriTrustInfo": [{"uri": {"scheme":"file","path":str(session/"project")}, "trusted": True}]}
    db.execute("INSERT OR REPLACE INTO ItemTable VALUES (?,?)", ("content.trust.model.key", json.dumps(value)))
PY
umask 077
mkdir -p "$session/project/lib/src"
cat > "$session/project/Cargo.toml" <<'TOML'
[workspace]
members = ["lib","cli"]
resolver = "2"
TOML
cat > "$session/project/cli/Cargo.toml" <<'TOML'
[package]
name = "night_cli"
version = "0.1.0"
edition = "2021"
[dependencies]
night_lib = { path = "../lib" }
TOML
cat > "$session/project/lib/Cargo.toml" <<'TOML'
[package]
name = "night_lib"
version = "0.1.0"
edition = "2021"
TOML
cat > "$session/project/cli/src/main.rs" <<'RS'
fn main() {
    println!("{}", night_lib::answer());
}

#[test]
fn answer_is_43() {
    assert_eq!(night_lib::answer(), 43);
}
RS
cat > "$session/project/lib/src/lib.rs" <<'RS'
pub fn answer() -> i32 {
    42
}
RS
export MEGREZ_EDITOR_RESULT="$session/result"
CARGO_TARGET_DIR=$(mktemp -d /tmp/mg-target.XXXXXXXX)
export CARGO_TARGET_DIR
export CARGO_NET_OFFLINE=true
trap 'rm -rf -- "$CARGO_TARGET_DIR"' EXIT
timeout -k 10 1100 "$cli" --enable-logging=stderr --new-window \
    --user-data-dir "$session/user-data" --extensions-dir "$session/extensions" \
    --extensionDevelopmentPath="$root/workspace-acceptance" --shared-data-dir "$session/shared-data" \
    "$session/project" > "$session/desktop.log" 2>&1
test ! -f "$session/result.error" || cat "$session/result.error" >&2
test "$(cat "$session/result")" = WORKSPACE_OK
cd "$session/project"
sha256sum Cargo.lock Cargo.toml cli/Cargo.toml cli/src/main.rs lib/Cargo.toml lib/src/lib.rs > ../sources.sha256
sha256sum -c ../sources.sha256
cat ../events.jsonl
echo WORKSPACE_OK
