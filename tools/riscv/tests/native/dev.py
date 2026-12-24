# SPDX-License-Identifier: MPL-2.0
"""Run paired builds and tests on a development host and a Megrez board."""

import argparse
import fcntl
import hashlib
import json
import os
import re
import secrets
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parents[4]
CONFIG = Path(os.environ.get("ASTER_CONFIG", Path.home() / ".config/aster-dev"))
BOARD = "ASTER_BOARD_WORKSPACE" in os.environ
PEER = [str(CONFIG / "board")]
NATIVE = "tools/riscv/tests/native"
QUEUE = Path.home() / ".cache/aster-dev"
ACTIONS = ("build", "run")
REVISION = re.compile(r"[0-9a-f]{40}")


def output(*args, peer=False):
    return subprocess.check_output((PEER if peer else []) + list(args)).decode().strip()


def revision(peer=False):
    def git(*args):
        return output("git", *args, peer=peer)

    side = "board" if peer else "local"
    if git("branch", "--show-current") != "main" or git("status", "--porcelain"):
        raise RuntimeError(f"{side} checkout must be on main and clean")
    rev = git("rev-parse", "HEAD")
    if not REVISION.fullmatch(rev):
        raise RuntimeError(f"invalid {side} revision")
    return rev


def require_pair(rev):
    if revision() != rev or revision(peer=True) != rev:
        raise RuntimeError("different revisions, check status and run sync on the host")


# Both ends perform the same fast-forward checks, including a second check
# after the bundle transfer. No tracking remote or shared Git index is needed.
RECEIVE = r"""
set -euo pipefail
file=$(mktemp)
trap 'rm -f -- "$file"' EXIT
cat >"$file"
git bundle verify "$file"
git fetch --no-tags "$file" refs/heads/main
test "$(git rev-parse FETCH_HEAD)" = "$2"
git merge-base --is-ancestor "$1" "$2"
test "$(git branch --show-current)" = main
test "$(git rev-parse HEAD)" = "$1"
test -z "$(git status --porcelain)"
git merge --ff-only "$2"
"""


def sync():
    local, remote = revision(), revision(peer=True)
    if local == remote:
        return local
    # Negotiate ancestry before transferring any source.
    ancestor = ["git", "merge-base", "--is-ancestor"]
    if subprocess.run(ancestor + [remote, local], stderr=subprocess.DEVNULL).returncode == 0:
        source, dest, old, new = [], PEER, remote, local
    else:
        probe = subprocess.run(PEER + ancestor + [local, remote], stderr=subprocess.PIPE)
        if probe.returncode:
            raise RuntimeError("no verified fast-forward, check both histories and transport")
        source, dest, old, new = PEER, [], local, remote
    print(f"Fast-forward {'board' if dest else 'host'} {old[:9]} -> {new[:9]}", flush=True)
    with tempfile.TemporaryFile() as bundle:
        subprocess.run(
            source + ["git", "bundle", "create", "-", "main", "^" + old],
            stdout=bundle, check=True,
        )
        bundle.seek(0)
        subprocess.run(
            dest + ["bash", "-c", RECEIVE, "sync", old, new],
            stdin=bundle, check=True,
        )
    require_pair(new)
    return new


def execute(directory, name, command):
    log = directory / (name + ".log")
    started = time.monotonic()
    print(f"{name} started  {log}", flush=True)
    with log.open("xb") as stream:
        result = subprocess.run(command, stdout=stream, stderr=subprocess.STDOUT)
    if result.returncode:
        print(log.read_text(errors="replace")[-1800:], file=sys.stderr)
        raise RuntimeError(f"{name} failed, see {log}")
    elapsed = round(time.monotonic() - started, 2)
    print(f"{name} passed in {elapsed}s", flush=True)
    return elapsed


def pipeline(action, rev):
    paired = action in ("test", "run")
    if paired:
        require_pair(rev)
    base = Path(os.environ.get("ASTER_RESULTS", Path.home() / "aster-results"))
    base.mkdir(parents=True, exist_ok=True)
    directory = Path(tempfile.mkdtemp(prefix=f"{rev[:9]}-{action}-", dir=base.resolve()))
    (directory / "revision").write_text(rev + "\n")
    results = {"revision": rev, "action": action}
    with ThreadPoolExecutor(max_workers=2) as pool:
        if paired:
            test = pool.submit(execute, directory, "board", PEER + [
                "bash", f"{NATIVE}/sparse/test", rev])
        results["host"] = execute(directory, "host", [CONFIG / "host", action, directory])
        if paired:
            results["board"] = test.result()
            if f"NATIVE_TEST_OK {rev}" not in (directory / "board.log").read_text().splitlines():
                raise RuntimeError("missing native test receipt")
    if revision() != rev:
        raise RuntimeError("host checkout changed during build")
    if action in ACTIONS:
        image = directory / "kernel.Image"
        if not image.is_file() or image.stat().st_size <= 64:
            raise RuntimeError("missing kernel Image")
        digest = hashlib.sha256(image.read_bytes()).hexdigest()
        if action == "run":
            require_pair(rev)
            results["qemu"] = execute(directory, "qemu", [CONFIG / "qemu", directory])
            if digest != hashlib.sha256(image.read_bytes()).hexdigest():
                raise RuntimeError("image changed during QEMU")
        results["sha256"] = digest
    if paired:
        require_pair(rev)
    warnings = directory / "warnings.log"
    if warnings.is_file() and warnings.stat().st_size:
        results["warnings"] = warnings.name
        print(f"WARNING {warnings}", file=sys.stderr)
    (directory / "passed.json").write_text(json.dumps(results, indent=2) + "\n")
    print(f"PASS {directory}", flush=True)
    return "warnings" in results


def selfhost(previous):
    rev = revision()
    if not BOARD:
        require_pair(rev)
        command = PEER + ["./tools/riscv/rt", "native-dev", "selfhost"]
        if previous:
            command.extend(["--previous", previous])
        subprocess.run(command, check=True)
        return
    workspace = Path(os.environ["ASTER_BOARD_WORKSPACE"])
    name = f"build-{rev[:9]}-{secrets.token_hex(4)}"
    kernel = ROOT / NATIVE / "kernel"
    args = ["bash", kernel / "iterate", ROOT, workspace / "kit", workspace / name]
    if previous:
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", previous):
            raise ValueError("expected a previous output directory name")
        args.append(workspace / previous)
    with (workspace / "build.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        subprocess.run(args, check=True)
        subprocess.run(["bash", kernel / "cache", workspace / name], check=True)


def parse_request(line):
    match = re.fullmatch(r"(build|run) ([0-9a-f]{40}) ([0-9a-f]{32})", line)
    if not match:
        raise ValueError("invalid build request")
    return match.groups()


def publish(path, text):
    temp = path.with_name(path.name + ".tmp")
    temp.write_text(text + "\n")
    temp.replace(path)


def request(action, rev):
    """The board never needs a host login or a key for the development host."""
    token = secrets.token_hex(16)
    pending, reply = QUEUE / "pending", QUEUE / token
    publish(pending, f"{action} {rev} {token}")
    try:
        deadline = time.monotonic() + 25
        accepted = False
        while time.monotonic() < deadline:
            if reply.exists():
                state = reply.read_text().strip()
                if state in ("passed", "warnings"):
                    if state == "warnings":
                        print("WARNING inspect warnings.log on the host", file=sys.stderr)
                    print(f"Host {action} passed for {rev}")
                    return
                if state != "running":
                    raise RuntimeError("host refused or failed the job, see host logs")
                if not accepted:
                    print("Host accepted job", flush=True)
                    deadline = time.monotonic() + 2700
                    accepted = True
            time.sleep(1)
        if accepted:
            raise RuntimeError("host result timed out, inspect host logs")
        raise RuntimeError("no reply, run aster serve on the host and retry")
    finally:
        pending.unlink(missing_ok=True)
        reply.unlink(missing_ok=True)


@contextmanager
def exclusive(name="lock"):
    QUEUE.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (QUEUE / name).open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def serve(once):
    """Poll via the existing board transport. Never import new commits here."""
    print("Listening for matching board revisions. Ctrl-C stops polling.", flush=True)
    last = None
    while True:
        line = output("bash", "-c", 'f=$HOME/.cache/aster-dev/pending; '
                      'if test -f "$f"; then head -c 128 "$f"; fi', peer=True)
        if not line or line == last:
            time.sleep(3)
            continue
        last = line
        action, rev, token = parse_request(line)

        def reply(state):
            subprocess.run(PEER + ["bash", "-ec", """
                cd "$HOME/.cache/aster-dev"
                test "$(cat pending)" = "$1"
                echo "$2" >"$3.tmp"
                mv "$3.tmp" "$3"
            """, "reply", line, state, token], check=True)

        try:
            with exclusive():
                require_pair(rev)
                reply("running")
                warnings = pipeline(action, rev)
                require_pair(rev)
        except Exception:
            reply("failed")
            raise
        reply("warnings" if warnings else "passed")
        if once:
            return


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    commands.add_parser("status", help="show clean main revisions")
    commands.add_parser("test", help="run native tests, plus container tests on the host")
    commands.add_parser("build", help="build a release Image on the host")
    commands.add_parser("run", help="build, test on board and boot isolated QEMU")
    native = commands.add_parser("selfhost", help="build natively without rebooting")
    native.add_argument("--previous", metavar="OUTPUT", help="restore cache after a reboot")
    if not BOARD:
        commands.add_parser("sync", help="fast-forward the older clean main")
        worker = commands.add_parser("serve", help="accept board requests in the foreground")
        worker.add_argument("--once", action="store_true")
    args = parser.parse_args()
    os.chdir(ROOT)
    os.umask(0o077)
    if args.action == "status":
        print("local", revision())
        if not BOARD:
            print("board", revision(peer=True))
        return
    with exclusive("serve.lock" if args.action == "serve" else "lock"):
        if args.action == "sync":
            print("Synced", sync())
        elif args.action == "serve":
            serve(args.once)
        elif args.action == "selfhost":
            selfhost(args.previous)
        elif not BOARD:
            pipeline(args.action, revision())
        elif args.action == "test":
            subprocess.run(["bash", f"{NATIVE}/sparse/test", revision()], check=True)
        else:
            request(args.action, revision())


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"native-dev failed: {error}")
