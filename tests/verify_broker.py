#!/usr/bin/env python3
"""Offline witnesses for git.read and git.hash through dekopon-brokerd built at the SDK pin.

Stages a bare repository into the conversation's workspace pool and compares every answer with
native git, byte for byte. With no arguments the repository is the committed PR #976 fixture;
GIT_PROVIDER_STAGE_REPO names another (the proof of concept stages a full dekopon clone in
16 MiB packs), and GIT_PROVIDER_SWEEP=1 adds the study's 500-commit diff sweep. Prints cold and
warm latency, the broker's peak resident memory and the staging cost.
"""
import array
import json
import os
import pathlib
import shutil
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
FIXTURES = ROOT / "tests" / "fixtures"
BROKER = os.environ.get("DEKOPON_BROKERD", "dekopon-brokerd")
COMPONENT = pathlib.Path(os.environ.get("DEKOPON_PROVIDER_COMPONENT", ROOT / "git-provider.wasm"))
STAGE = os.environ.get("GIT_PROVIDER_STAGE_REPO")
SWEEP = os.environ.get("GIT_PROVIDER_SWEEP") == "1"
VERSION = "dekopon-brokerd 0.112.0"
SUBJECT = "drn:slack:user:t0123abc:u9xyz"
TRACE_PARENT = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
PASSES = frozenset(b"abcdefghijklmnopqrstuvwxyz0123456789._-")
MIB = 1024 * 1024
BASE = "62e4b0bc0d29f132db46e0b7d321be300f64c99f"
HEAD = "a38545633ed74ca37edddab8dac8ff13eca7d93a"
MAIN = "20cc387ad8b1ea5d1a50a86954db4084a95150b8"
STUDY = ["--no-ext-diff", "--no-textconv", "--no-color", "--full-index", "--no-renames"]
LIMITS = {
    "maxRootBytes": 2048 * MIB,
    "maxNamespaces": 4096,
    "maxNamespaceBytes": 64 * MIB,
    "maxFilesPerNamespace": 64,
    "maxFileBytes": 16 * MIB,
    "maxOpenHandles": 256,
    "maxHandlesPerInvocation": 32,
    "maxHostCallsPerInvocation": 4096,
    "maxReadBytesPerCall": 256 * 1024,
    "maxReadBytesPerInvocation": 16 * MIB,
    "maxWriteBytesPerCall": 16 * MIB,
    "maxWriteBytesPerInvocation": 16 * MIB,
    "maxEntropyBytesPerCall": 256,
    "maxEntropyBytesPerInvocation": 4096,
    "lockTimeoutMs": 5000,
    "finalizationBudgetMs": 5000,
    "maxActiveInvocations": 64,
    "startupMaxEntries": 100000,
}
READ_GRANT = {"constraints": {"storage": {
    "interface": "workspace", "access": "read-only", "scope": "shared-conversation",
}}}
GIT_ENV = {
    **{key: value for key, value in os.environ.items() if not key.startswith("GIT_")},
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_CONFIG_GLOBAL": os.devnull,
    "LC_ALL": "C",
}


def encode(part):
    return "".join(chr(byte) if byte in PASSES else f"%{byte:02X}" for byte in part.encode())


def private(path, mode=0o600):
    os.chmod(path, mode)


def native(repo, args, stdin=None):
    result = subprocess.run(["git", "-C", str(repo), *args], input=stdin or b"",
                            capture_output=True, env=GIT_ENV, timeout=300)
    return result.stdout, result.returncode


class Peak(threading.Thread):
    """The broker's peak resident memory: Linux's VmHWM, else `ps` sampled every 20 ms."""

    def __init__(self, pid):
        super().__init__(daemon=True)
        self.pid = pid
        self.peak_kib = 0
        self.done = threading.Event()
        self.start()

    def sample(self):
        status = pathlib.Path(f"/proc/{self.pid}/status")
        if status.exists():
            for line in status.read_text().splitlines():
                if line.startswith("VmHWM:"):
                    return int(line.split()[1])
        out = subprocess.run(["ps", "-o", "rss=", "-p", str(self.pid)], capture_output=True, text=True)
        return int(out.stdout.strip() or 0)

    def run(self):
        while not self.done.wait(0.02):
            try:
                self.peak_kib = max(self.peak_kib, self.sample())
            except (OSError, ValueError):
                return


class Broker:
    def __init__(self, home, grants):
        self.home = home
        self.socket = home / "broker.sock"
        self.log = home / "broker.log"
        self.sequence = 0
        config = {
            "apiVersion": "dekopon.dev/brokerd/v1alpha1",
            "socketPath": str(self.socket),
            "policiesPath": "policies.cedar",
            "providers": ["git-provider.wasm"],
            "strict": True,
            "identities": [{
                "uid": os.getuid(),
                "principal": "gateway",
                "actor": {"type": "service", "principal": "gateway"},
                "attestor": {"namespaces": ["drn:slack:*:t0123abc:*"]},
            }],
            "principals": {"tester": {"subjects": [SUBJECT]}},
            "capabilities": {"git": {"constraints": {"timeoutMs": 30000}, "capabilities": grants}},
            "storage": {"rootPath": "storage", **LIMITS},
        }
        (home / "broker.yaml").write_text(json.dumps(config))
        private(home / "broker.yaml")
        log = open(self.log, "ab")
        self.process = subprocess.Popen(
            [BROKER, "--config", str(home / "broker.yaml")],
            stdout=log, stderr=subprocess.STDOUT, env={**os.environ, "RUST_LOG": "info"},
        )
        log.close()
        self.peak = Peak(self.process.pid)
        started = time.monotonic()
        deadline = started + 60
        while not self.socket.exists():
            if self.process.poll() is not None or time.monotonic() > deadline:
                self.stop()
                raise AssertionError(f"brokerd did not start: {self.log.read_text()[-2000:]}")
            time.sleep(0.01)
        self.startup = time.monotonic() - started

    def stop(self):
        self.peak.done.set()
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=20)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=5)
        if self.socket.exists():
            self.socket.unlink()

    def run(self, argv, stdin=None):
        self.sequence += 1
        invocation = f"git-verify-{os.getpid()}-{self.sequence}"
        attestation = {
            "subjects": [SUBJECT],
            "agent": "reviewer",
            "invocation": invocation,
            "scope": {
                "transport": "scientist-slack",
                "kind": "slack",
                "trigger": "message",
                "conversation": {
                    "kind": "channel", "container": "t0123abc", "id": "c0123abc", "thread": "1712345678.000100",
                },
                "level": "channel",
            },
        }
        frame = json.dumps({
            "apiVersion": "dekopon.dev/broker/v1alpha2",
            "request": {
                "operation": "run",
                "attestation": attestation,
                "traceParent": TRACE_PARENT,
                "invocation": invocation,
                "word": "git",
                "argv": [{"text": word} for word in argv],
                "assets": [],
                "sendsRemaining": 0,
                "streams": {"stdin": stdin is not None},
            },
        }).encode()
        out_read, out_write = socket.socketpair()
        passed = [out_write]
        if stdin is not None:
            in_read, in_write = socket.socketpair()
            in_write.sendall(stdin)
            in_write.close()
            passed.insert(0, in_read)
        captured = bytearray()

        def drain():
            while chunk := out_read.recv(65536):
                captured.extend(chunk)

        reader = threading.Thread(target=drain)
        reader.start()
        started = time.monotonic()
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
            connection.connect(str(self.socket))
            descriptors = array.array("i", [end.fileno() for end in passed])
            connection.sendmsg(
                [struct.pack(">I", len(frame)) + frame],
                [(socket.SOL_SOCKET, socket.SCM_RIGHTS, descriptors)],
            )
            for end in passed:
                end.close()
            response = read_frame(connection)
        elapsed = time.monotonic() - started
        reader.join(timeout=60)
        out_read.close()
        return bytes(captured), response, elapsed


def read_frame(connection):
    def exactly(count):
        data = bytearray()
        while len(data) < count:
            chunk = connection.recv(count - len(data))
            if not chunk:
                raise AssertionError("broker closed the connection mid-frame")
            data.extend(chunk)
        return bytes(data)

    (length,) = struct.unpack(">I", exactly(4))
    return json.loads(exactly(length))


def invoked(response):
    outcome = response["response"]["outcome"]
    assert outcome["type"] == "invoked", response
    return outcome


def status_of(result):
    if result["outcome"] == "Succeeded":
        return 0
    return result.get("exitStatus")


def home_dir():
    temporary = tempfile.TemporaryDirectory(prefix="git-broker-")
    home = pathlib.Path(temporary.name).resolve()
    private(home, 0o700)
    shutil.copyfile(COMPONENT, home / "git-provider.wasm")
    private(home / "git-provider.wasm")
    (home / "policies.cedar").write_text('@id("git") permit(principal, action, resource);\n')
    private(home / "policies.cedar")
    return temporary, home


def pool_tree(home):
    trees = list((home / "storage" / "workspace" / "pools").glob("**/tree"))
    assert len(trees) == 1, trees
    return trees[0]


def stage(source, tree, at):
    """Copies a bare repository into the pool under `at`, names encoded as the workspace stores
    them. Returns the bytes copied and the seconds it took."""
    started = time.monotonic()
    copied = 0
    for path in sorted(source.rglob("*")):
        if not path.is_file():
            continue
        relative = path.relative_to(source)
        target = tree.joinpath(*map(encode, at.split("/")), *map(encode, relative.parts))
        target.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        shutil.copyfile(path, target)
        copied += path.stat().st_size
    return copied, time.monotonic() - started


def fixture_repo(scratch):
    """The committed PR #976 fixture laid out as a bare repository, as tests/fixture.rs does."""
    repo = scratch / "pr976.git"
    for directory in ["objects/pack", "objects/info", "refs/heads", "refs/tags"]:
        (repo / directory).mkdir(parents=True, exist_ok=True)
    (repo / "HEAD").write_text("ref: refs/heads/main\n")
    (repo / "config").write_text("[core]\n\trepositoryformatversion = 0\n\tbare = true\n")
    (repo / "refs/heads/main").write_text(f"{HEAD}\n")
    for path in FIXTURES.iterdir():
        name = path.name
        if name.startswith("pr976-pack-"):
            shutil.copyfile(path, repo / "objects/pack" / ("pack-" + name[len("pr976-pack-"):]))
        elif name.startswith("pr976-loose-"):
            oid = name[len("pr976-loose-"):]
            (repo / "objects" / oid[:2]).mkdir(exist_ok=True)
            shutil.copyfile(path, repo / "objects" / oid[:2] / oid[2:])
        elif name == "pr976.packed-refs":
            shutil.copyfile(path, repo / "packed-refs")
        elif name == "pr976.shallow":
            shutil.copyfile(path, repo / "shallow")
    return repo


def heavy_repo(scratch):
    """Three incompressible 6 MiB files changed between two commits: their diff reads 36 MiB."""
    repo = scratch / "heavy.git"
    subprocess.run(["git", "init", "-q", "--bare", "-b", "main", str(repo)], check=True, env=GIT_ENV)
    env = {**GIT_ENV, "GIT_AUTHOR_NAME": "A", "GIT_AUTHOR_EMAIL": "a@example.com",
           "GIT_COMMITTER_NAME": "A", "GIT_COMMITTER_EMAIL": "a@example.com",
           "GIT_AUTHOR_DATE": "1700000000 +0000", "GIT_COMMITTER_DATE": "1700000000 +0000"}

    def git(*args, data=b""):
        return subprocess.run(["git", "-C", str(repo), *args], input=data, capture_output=True,
                              check=True, env=env).stdout.decode().strip()

    commits = []
    for round_ in range(2):
        lines = []
        for name in ["one.bin", "two.bin", "three.bin"]:
            blob = git("hash-object", "-w", "--stdin", data=os.urandom(6 * MIB))
            lines.append(f"100644 blob {blob}\t{name}")
        small = git("hash-object", "-w", "--stdin", data=b"small\n" * (round_ + 1))
        lines.append(f"100644 blob {small}\tsmall.txt")
        tree = git("mktree", data=("\n".join(lines) + "\n").encode())
        parents = ["-p", commits[-1]] if commits else []
        commits.append(git("commit-tree", tree, *parents, data=b"round\n"))
    (repo / "refs/heads/main").write_text(commits[-1] + "\n")
    git("repack", "-adq")
    return repo


def check(broker, repo, at, argv, label=None, stdin=None):
    """Runs `git -C at argv` through the broker and asserts native git's stdout and status."""
    expected, expected_status = native(repo, argv)
    stdout, response, elapsed = broker.run(["-C", at, *argv], stdin)
    outcome = invoked(response)
    result = outcome["result"]
    assert outcome["capability"] == "git.read", response
    assert (stdout, status_of(result)) == (expected, expected_status), (
        label or argv, len(stdout), len(expected), status_of(result), expected_status, response)
    return elapsed, result


def main():
    version = subprocess.run([BROKER, "--version"], capture_output=True, text=True, timeout=25)
    assert version.stdout.strip() == VERSION, version.stdout
    temporary, home = home_dir()
    scratch = pathlib.Path(tempfile.mkdtemp(prefix="git-broker-src-"))
    try:
        source = pathlib.Path(STAGE).resolve() if STAGE else fixture_repo(scratch)
        at = "repos/dekopon.git"
        broker = Broker(home, {"git.read": READ_GRANT, "git.hash": {}})
        latencies = []
        try:
            stdout, response, cold_empty = broker.run(["-C", at, "rev-parse", "HEAD"])
            result = invoked(response)["result"]
            assert status_of(result) == 128, response
            copied, seconds = stage(source, pool_tree(home), at)
            print(f"staged {copied} bytes in {seconds:.3f} s")
            cold, _ = check(broker, source, at, ["rev-parse", BASE, HEAD], "cold rev-parse")
            print(f"cold: brokerd up with the component loaded in {broker.startup * 1000:.0f} ms; first invocation "
                  f"{cold_empty * 1000:.0f} ms; first rev-parse on the staged repository {cold * 1000:.0f} ms")
            warm = [check(broker, source, at, ["rev-parse", BASE, HEAD])[0] for _ in range(5)]
            print(f"warm rev-parse median {statistics.median(warm) * 1000:.0f} ms")
            elapsed, result = check(broker, source, at, ["diff", *STUDY, BASE, HEAD], "pr diff")
            print(f"diff {BASE[:8]} {HEAD[:8]}: {elapsed * 1000:.0f} ms")
            latencies.append(elapsed)
            elapsed, _ = check(broker, source, at, ["log", "--format=%H %s", f"{BASE}..{HEAD}"])
            print(f"log base..head: {elapsed * 1000:.0f} ms")
            blobs = 0
            for path in native(source, ["diff", "--name-only", BASE, HEAD])[0].decode().split():
                for rev in [BASE, HEAD]:
                    if native(source, ["cat-file", "-e", f"{rev}:{path}"])[1] == 0:
                        check(broker, source, at, ["show", f"{rev}:{path}"])
                        blobs += 1
            assert blobs == 24, blobs
            print(f"show: {blobs} base and head blobs byte-identical")
            for argv in [
                ["diff", *STUDY, BASE, HEAD, "--", "crates/dekopon-model/"],
                ["diff", *STUDY, BASE, HEAD, "--", "crates/dekopon-gateway"],
                ["diff", "--numstat", BASE, HEAD],
                ["diff", "--name-status", f"{BASE}..{HEAD}"],
                ["diff", "-U0", BASE, HEAD, "--", "crates/dekopon-model/src/http.rs"],
                ["diff", BASE, HEAD, "crates/dekopon-model/src/http.rs"],
                ["diff", *STUDY, "-U0", BASE, HEAD],
                ["diff", "-U0", "--numstat", BASE, HEAD],
                ["rev-parse", "HEAD~1x"],
                ["diff", BASE, HEAD, "--", ""],
                ["log", "--oneline", "-n", "3", HEAD],
            ]:
                check(broker, source, at, argv)
            stdout, response, _ = broker.run(["-C", at, "diff", "--stat", BASE, HEAD])
            result = invoked(response)["result"]
            assert (stdout, status_of(result)) == (b"", 129), response
            assert "--numstat" in result["detail"]["message"], response
            print(f"refused: {result['detail']['message']}")
            stdout, response, _ = broker.run(["hash-object", "--stdin"], stdin=b"hello\n")
            assert invoked(response)["capability"] == "git.hash", response
            assert stdout == b"ce013625030ba8dba906f756967f9e9ca394464a\n", (stdout, response)
            print("pr976 fixture: byte-identical to native git through the broker")
            if STAGE:
                warm_diffs = []
                for _ in range(5):
                    warm_diffs.append(check(broker, source, at, ["diff", *STUDY, BASE, HEAD])[0])
                print(f"warm pr diff median {statistics.median(warm_diffs) * 1000:.0f} ms")
                elapsed, result = check(broker, source, at, ["log", "--format=%H %s", f"v0.9.0..{MAIN}"])
                print(f"log v0.9.0..main: {elapsed * 1000:.0f} ms")
                elapsed, result = check(broker, source, at, ["log"])
                print(f"log (whole history, medium): {elapsed * 1000:.0f} ms")
            if STAGE and SWEEP:
                commits = native(source, ["rev-list", "--first-parent", "--no-merges", "-500", MAIN])[0].decode().split()
                timings, failures = [], []
                for commit in commits:
                    try:
                        elapsed, _ = check(broker, source, at, ["diff", *STUDY, f"{commit}~1", commit])
                        timings.append(elapsed)
                    except AssertionError as error:
                        failures.append(f"{commit}: {str(error)[:300]}")
                timings.sort()
                print(f"sweep: {len(timings)} of {len(commits)} byte-identical; latency p50 "
                      f"{timings[len(timings) // 2] * 1000:.0f} ms p95 {timings[len(timings) * 95 // 100] * 1000:.0f} ms "
                      f"max {timings[-1] * 1000:.0f} ms")
                for failure in failures:
                    print(f"  {failure}")
                assert not failures
        finally:
            broker.stop()
            print(f"brokerd peak resident memory {broker.peak.peak_kib / 1024:.1f} MiB")

        heavy = heavy_repo(scratch)
        stage(heavy, pool_tree(home), "repos/heavy.git")
        broker = Broker(home, {"git.read": READ_GRANT, "git.hash": {}})
        try:
            stdout, response, _ = broker.run(["-C", "repos/heavy.git", "diff", "main~1", "main"])
            result = invoked(response)["result"]
            assert (stdout, status_of(result)) == (b"", 128), response
            assert "16 MiB" in result["detail"]["message"], response
            print(f"read limit: {result['detail']['message']}")
            check(broker, heavy, "repos/heavy.git", ["diff", "main~1", "main", "--", "small.txt"])
            stdout, response, _ = broker.run(["hash-object", "--stdin"], stdin=b"")
            assert stdout == b"e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\n", response
            print("after the refusal the broker serves the next calls")
        finally:
            broker.stop()

        broker = Broker(home, {"git.read": {}, "git.hash": {}})
        try:
            stdout, response, _ = broker.run(["-C", at, "rev-parse", "HEAD"])
            outcome = response["response"]["outcome"]
            assert stdout == b"" and not (outcome.get("type") == "invoked" and status_of(outcome["result"]) == 0), response
            stdout, response, _ = broker.run(["hash-object", "--stdin"], stdin=b"hello\n")
            assert stdout == b"ce013625030ba8dba906f756967f9e9ca394464a\n", response
            print("git.read without a storage grant is refused; git.hash still runs")
        finally:
            broker.stop()

        broker = Broker(home, {"git.read": READ_GRANT})
        try:
            check(broker, source, at, ["rev-parse", HEAD])
            stdout, response, _ = broker.run(["hash-object", "--stdin"], stdin=b"hello\n")
            outcome = response["response"]["outcome"]
            assert stdout == b"" and outcome.get("type") != "invoked", response
            print(f"git.hash without its own grant is refused: {outcome.get('type')}")
        finally:
            broker.stop()
    finally:
        temporary.cleanup()
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    try:
        main()
    except (AssertionError, OSError, subprocess.TimeoutExpired) as error:
        print(f"broker verification failed: {error}", file=sys.stderr)
        raise SystemExit(1)
