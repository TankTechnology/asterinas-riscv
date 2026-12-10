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
export MEGREZ_EDITOR_RESULT
session=$(mktemp -d "$profile/acceptance.XXXXXX")
test -d "$session" && test -O "$session"
MEGREZ_EDITOR_RESULT=$session/result.json
printf 'Acceptance evidence: %s\n' "$session"
cp -a "$profile/extensions" "$session/extensions"
mkdir -p "$session/project/src" "$session/user-data/User"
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
cat > "$session/project/Cargo.toml" <<'TOML'
[package]
name = "megrez_editor_acceptance"
version = "0.1.0"
edition = "2021"
TOML
cat > "$session/project/src/main.rs" <<'RS'
fn answer() -> u32 { 42 }
fn main() { let value = answer(); println!("{}", value); }
RS
"$tools/rust-analyzer" --version
"$tools/cargo" check --offline --manifest-path "$session/project/Cargo.toml"
timeout -k 10 275 "$cli" --enable-logging=stderr --new-window --user-data-dir "$session/user-data" \
    --extensions-dir "$session/extensions" --extensionDevelopmentPath="$root/acceptance" \
    --shared-data-dir="$session/shared-data" "$session/project" > "$session/desktop.log" 2>&1
if [ ! -s "$MEGREZ_EDITOR_RESULT" ]; then
    test ! -f "$MEGREZ_EDITOR_RESULT.error" || cat "$MEGREZ_EDITOR_RESULT.error" >&2
    exit 1
fi
python3 - "$MEGREZ_EDITOR_RESULT" "$build" <<'VERIFY'
import json, sys
from pathlib import Path
proof = json.loads(Path(sys.argv[1]).read_text())
expected = {
    'editor': 'Code - OSS', 'versionCode': '1.143.0', 'architecture': 'riscv64',
    'upstreamCommit': '2d0b7506a36c1d6db9a466440131a8e01eab2289',
    'appRoot': str(Path(sys.argv[2])/'resources/app'), 'active': True,
    'fromLine': 2, 'definitionCursorLine': 1, 'saved': True, 'terminalCargoTest': '1 passed',
}
if any(proof.get(key) != value for key, value in expected.items()):
    sys.exit(f'Unexpected workbench result: {proof}')
print(json.dumps(proof, indent=2))
VERIFY
