#!/usr/bin/env python3
"""Offline witnesses for git.read, git.hash and git.fetch through dekopon-brokerd of the release Cargo.toml pins.

Stages a bare repository into the conversation's workspace pool and compares every answer with
native git, byte for byte. With no arguments the repository is the committed PR #976 fixture;
GIT_PROVIDER_STAGE_REPO names another (the proof of concept stages a full dekopon clone in
16 MiB packs), and GIT_PROVIDER_SWEEP=1 adds the study's 500-commit diff sweep. Prints cold and
warm latency, the broker's peak resident memory and the staging cost.

git.fetch is checked against a repository served by `git http-backend` on loopback, with a test
credential bound as httpBasic. Its review section generates a review-sized repository, checks it
out at the broker's default per-invocation budgets (refused) and with them raised (byte-identical
to `git archive`), and prints the timings. GIT_PROVIDER_FETCH_GITHUB=1 adds the one fetch of dekopon #1062's
base and head from github.com, without a credential, compared with native git.
"""
import array
import base64
import http.server
import json
import os
import pathlib
import re
import shutil
import socket
import socketserver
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
GITHUB = os.environ.get("GIT_PROVIDER_FETCH_GITHUB") == "1"
CREDENTIAL = b"ghs_verifyBrokerTestCredential4f1c9d"
PR1062 = ("178336b6499f201cb1ea128678b550763e5f9659", "f03b1e83919ff878b8a393c0b277d6d958fe0fb9",
          "bae32c774cd11ef9af7d5ba1b80703e56e01207d")
VERSION = "dekopon-brokerd 0.128.0"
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
# The storage host's defaults, set for every capability of every provider.
DEFAULT_BUDGETS = {
    "maxReadBytesPerInvocation": 16 * MIB,
    "maxWriteBytesPerInvocation": 16 * MIB,
    "maxHostCallsPerInvocation": 4096,
}
FETCH_LIMITS = {
    **LIMITS,
    "maxHostCallsPerInvocation": 400_000,
    "maxReadBytesPerInvocation": 262_144_000,
    "maxWriteBytesPerInvocation": 262_144_000,
}
READ_GRANT = {"constraints": {"storage": {
    "interface": "workspace", "access": "read-only", "scope": "shared-conversation",
}}}
GIT_ENV = {
    **{key: value for key, value in os.environ.items() if not key.startswith("GIT_") and key != "COLUMNS"},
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


class BrokerProcess:
    def __init__(self, home, config_path):
        self.home = home
        self.socket = home / "broker.sock"
        self.log = home / "broker.log"
        self.sequence = 0
        log = open(self.log, "ab")
        self.process = subprocess.Popen(
            [BROKER, "--config", str(config_path)],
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


class Broker(BrokerProcess):
    def __init__(self, home, grants, limits=None, extra=None, http=None):
        config = {
            "apiVersion": "dekopon.dev/brokerd/v1alpha1",
            "socketPath": str(home / "broker.sock"),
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
            "capabilities": {"git": {"constraints": {"timeoutMs": 30000, **({"http": http} if http else {})},
                                     "capabilities": grants}},
            "storage": {"rootPath": "storage", **(limits or LIMITS)},
            **(extra or {}),
        }
        (home / "broker.yaml").write_text(json.dumps(config))
        private(home / "broker.yaml")
        super().__init__(home, home / "broker.yaml")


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


def decode(part):
    return bytes.fromhex("") if not part else __import__("urllib.parse").parse.unquote_to_bytes(part).decode()


def unpool(tree, at, target):
    """Copies the pool's `at` back out, names decoded, so native git can read what the broker wrote."""
    root = tree.joinpath(*map(encode, at.split("/")))
    for path in sorted(root.rglob("*")):
        relative = pathlib.Path(*map(decode, path.relative_to(root).parts))
        if path.is_dir():
            (target / relative).mkdir(parents=True, exist_ok=True)
        else:
            (target / relative).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, target / relative)
    return target


def git_out(repo, *args):
    return subprocess.run(["git", "-C", str(repo), *args], capture_output=True, check=True, env=GIT_ENV).stdout


def objects(repo):
    return set(git_out(repo, "cat-file", "--batch-all-objects", "--batch-check=%(objectname)").split())


def refs(repo):
    return sorted(line for line in git_out(repo, "for-each-ref", "--format=%(objectname) %(refname)").splitlines()
                  if b"refs/fetched/" in line or b"refs/remotes/origin/pull/" in line)


def archive(repo, rev, target):
    target.mkdir(parents=True)
    data = git_out(repo, "archive", "--format=tar", rev)
    subprocess.run(["tar", "-x", "-C", str(target)], input=data, check=True)
    return files(target)


def files(root, skip=(".git",)):
    found = {}
    for path in root.rglob("*"):
        relative = path.relative_to(root)
        if relative.parts[0] in skip or path.is_dir():
            continue
        found[str(relative)] = os.readlink(path).encode() if path.is_symlink() else path.read_bytes()
    return found


class Origin:
    """`git http-backend` on loopback, recording each request's method, path and Authorization."""

    def __init__(self, root):
        requests = self.requests = []

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def handle_any(self):
                path, _, query = self.path.partition("?")
                body = self.rfile.read(int(self.headers.get("Content-Length", 0) or 0))
                requests.append((self.command, path, query, self.headers.get("Authorization")))
                env = {"GIT_PROJECT_ROOT": str(root), "GIT_HTTP_EXPORT_ALL": "1", "PATH_INFO": path,
                       "QUERY_STRING": query, "REQUEST_METHOD": self.command, "REMOTE_ADDR": "127.0.0.1",
                       "CONTENT_TYPE": self.headers.get("Content-Type", ""), "CONTENT_LENGTH": str(len(body)),
                       "GIT_PROTOCOL": self.headers.get("Git-Protocol", ""), **GIT_ENV}
                out = subprocess.run(["git", "http-backend"], input=body, capture_output=True, env=env).stdout
                head, _, payload = out.partition(b"\r\n\r\n")
                status, headers = 200, []
                for line in head.split(b"\r\n"):
                    key, _, value = line.decode().partition(":")
                    if key.lower() == "status":
                        status = int(value.split()[0])
                    elif key:
                        headers.append((key, value.strip()))
                self.send_response(status)
                for key, value in headers:
                    self.send_header(key, value)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            do_GET = do_POST = handle_any

            def log_message(self, *args):
                pass

        class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
            daemon_threads = True

        self.server = Server(("127.0.0.1", 0), Handler)
        self.authority = f"127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def stop(self):
        self.server.shutdown()


def fetch_fixture(scratch):
    """A served bare repository: base on main, head on pull/1/head, the next head on pull/1/r3."""
    work = scratch / "work"
    env = {**GIT_ENV, "GIT_AUTHOR_NAME": "A", "GIT_AUTHOR_EMAIL": "a@example.com",
           "GIT_COMMITTER_NAME": "A", "GIT_COMMITTER_EMAIL": "a@example.com"}

    def git(*args):
        return subprocess.run(["git", "-C", str(work), *args], capture_output=True, check=True,
                              env={**env, "GIT_AUTHOR_DATE": f"{1700000000 + len(commits)} +0000",
                                   "GIT_COMMITTER_DATE": f"{1700000000 + len(commits)} +0000"}).stdout.decode().strip()

    commits = []
    subprocess.run(["git", "init", "-q", "-b", "main", str(work)], check=True, env=env)

    def commit(changes, message):
        for name, data in changes.items():
            path = work / name
            if data is None:
                git("rm", "-q", name)
                continue
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
            git("add", name)
        git("commit", "-q", "-m", message)
        commits.append(git("rev-parse", "HEAD"))
        return commits[-1]

    for n in range(4):
        commit({f"history/{n}.txt": f"history {n}\n".encode() * 50}, f"history {n}")
    rng = __import__("random").Random(7)
    base = commit({
        "README.md": b"# app\n" + b"line\n" * 200,
        "src/main.rs": b"fn main() {}\n" * 40,
        "src/lib/deep/mod.rs": b"pub mod deep;\n" * 30,
        "scripts/run.sh": b"#!/bin/sh\necho run\n",
        "gone.txt": b"leaves\n",
        "data/big.txt": "".join(f"{rng.random()}\n" for _ in range(60000)).encode(),
        "data/bin": bytes(rng.randrange(256) for _ in range(4096)),
    }, "base")
    git("update-index", "--chmod=+x", "scripts/run.sh")
    git("commit", "-q", "--amend", "--no-edit")
    commits[-1] = base = git("rev-parse", "HEAD")
    head = commit({"src/main.rs": b"fn main() { run(); }\n" * 40, "gone.txt": None,
                   "src/new.rs": b"pub fn run() {}\n", "data/big.txt": (work / "data/big.txt").read_bytes() + b"tail\n"},
                  "head")
    git("checkout", "-q", "--detach", base)
    git("checkout", "-q", head)
    after = commit({"src/new.rs": b"pub fn run() { println!(); }\n", "README.md": b"# app\nr3\n"}, "r3")
    git("checkout", "-q", "main")
    git("reset", "-q", "--hard", base)
    # Branches carry the pull request's commits into the served clone, which keeps them as refs/pull/1/*.
    git("branch", "pr-head", head)
    git("branch", "pr-r3", after)
    root = scratch / "srv"
    served = root / "acme" / "app.git"
    served.parent.mkdir(parents=True)
    subprocess.run(["git", "clone", "-q", "--bare", "--no-local", str(work), str(served)], check=True, env=env)
    for ref, rev, branch in [("refs/pull/1/head", head, "pr-head"), ("refs/pull/1/r3", after, "pr-r3")]:
        git_out(served, "update-ref", ref, rev)
        git_out(served, "update-ref", "-d", f"refs/heads/{branch}")
    git_out(served, "config", "uploadpack.allowReachableSHA1InWant", "true")
    return root, served, base, head, after


def native_fetch(scratch, url, wants, name):
    """Native git's clone --bare --depth 1 then fetch --depth=1 of `wants`, as the provider does."""
    repo = scratch / name
    subprocess.run(["git", "clone", "-q", "--bare", "--depth", "1", "--no-tags", url, str(repo)],
                   check=True, env=GIT_ENV, capture_output=True)
    if wants:
        subprocess.run(["git", "-C", str(repo), "fetch", "-q", "--depth=1", "origin",
                        *[f"+{rev}:refs/fetched/{rev}" for rev in wants]], check=True, env=GIT_ENV, capture_output=True)
    return repo


FETCH_GRANT = {"constraints": {"storage": {
    "interface": "workspace", "access": "read-write", "scope": "shared-conversation",
}}}


def fetched(broker, argv):
    stdout, response, elapsed = broker.run(argv)
    outcome = invoked(response)
    assert outcome["capability"] == "git.fetch", response
    return stdout, outcome["result"], elapsed


def secret_map(home, authority, repositories, injections):
    (home / "credential").write_bytes(CREDENTIAL)
    private(home / "credential")
    paths = [{"match": "exact", "path": f"/{repo}.git/{tail}"}
             for repo in repositories for tail in ["info/refs", "git-upload-pack"]]
    document = {
        "apiVersion": "dekopon.dev/secret-map/v1alpha1",
        "mapRevision": "git-verify",
        "secrets": [{
            "drn": "drn:secret:github/app-test",
            "source": {"kind": "secureFile", "path": str(home / "credential")},
            "destinations": [authority],
            "bindings": [{
                "id": "git-fetch", "capabilities": ["git.fetch"], "sink": "httpBasic",
                "basicUsername": "x-access-token", "allowedHosts": [authority],
                "allowedMethods": ["GET", "POST"], "allowedPaths": paths, "allowQuery": True,
                "maxInjections": injections,
            }],
        }],
    }
    (home / "secrets.yaml").write_text(json.dumps(document))
    private(home / "secrets.yaml")


def fetch_broker(home, authority, repositories=("acme/app",), injections=3, limits=None, credential=True, fuel=None):
    """A broker granting all three capabilities, git.fetch with HTTP to `authority` and, with
    `credential`, the test credential bound as httpBasic for `repositories`."""
    loopback = authority.startswith("127.0.0.1")
    http = {"allowedHosts": [authority], "allowedMethods": ["GET", "POST"], "maxRequests": 8,
            "maxRequestBytes": MIB, "maxResponseBytes": 64 * MIB, **({"allowPlaintextLoopback": True} if loopback else {})}
    # A pack arrives as one response; the host's 4 MiB default ceiling on every capability's
    # responses is raised for it, as an operator raises it for every provider.
    extra = {"providerSettings": {"git": {"baseUrl": f"{'http' if loopback else 'https'}://{authority}"}},
             "hostLimits": {"maxHttpResponseBytes": 64 * MIB, **({"fuel": fuel} if fuel else {})}}
    if credential:
        secret_map(home, authority, repositories, injections)
        extra["secretMapPath"] = "secrets.yaml"
        extra["agents"] = {"reviewer": {"credentials": {"git": ["drn:secret:github/app-test"]}}}
    return Broker(home, {"git.read": READ_GRANT, "git.hash": {}, "git.fetch": FETCH_GRANT},
                  limits=limits or FETCH_LIMITS, extra=extra, http=http)


def pool_bytes(tree):
    return sum(path.stat().st_size for path in tree.rglob("*") if path.is_file())


def pool_entries(tree):
    return sum(1 for _ in tree.rglob("*"))


def fetch_ok(broker, argv):
    stdout, result, elapsed = fetched(broker, argv)
    assert status_of(result) == 0, (argv, stdout, result)
    return stdout.decode(), elapsed


def refused(broker, argv):
    stdout, result, _ = fetched(broker, argv)
    assert status_of(result) != 0, (argv, stdout, result)
    # The provider's refusals carry its message; the host's carry only the class of failure.
    return status_of(result), result.get("detail", {}).get("message") or result.get("error", "")


def same_repository(tree, at, theirs, scratch, label):
    """The pool's repository against native git's: object set, shallow, fetched refs and every .idx."""
    ours = unpool(tree, at, scratch / f"{label}.git")
    assert objects(ours) == objects(theirs), label
    assert (ours / "shallow").read_bytes() == (theirs / "shallow").read_bytes(), label
    assert refs(ours) == refs(theirs), label
    packs = sorted((ours / "objects" / "pack").glob("*.pack"))
    for pack in packs:
        idx = scratch / f"{label}-{pack.stem}.idx"
        subprocess.run(["git", "index-pack", "-o", str(idx), str(pack)], check=True, capture_output=True, env=GIT_ENV)
        assert idx.read_bytes() == pack.with_suffix(".idx").read_bytes(), (label, pack.name)
    return ours, len(packs)


def check_ref_requests(origin, basic):
    requests = [(method, path, query) for method, path, query, _ in origin.requests]
    assert requests == [
        ("GET", "/acme/app.git/info/refs", "service=git-upload-pack"),
        ("POST", "/acme/app.git/git-upload-pack", ""),
        ("POST", "/acme/app.git/git-upload-pack", ""),
    ], "expected upload-pack discovery and two upload-pack POSTs"
    assert all(auth == basic for *_, auth in origin.requests), "credential not injected as httpBasic"


def verify_fetch(scratch):
    """git.fetch through the broker, against `git http-backend` on loopback."""
    root, served, base, head, after = fetch_fixture(scratch / "fetch")
    shutil.copytree(served, root / "acme" / "other.git")
    origin = Origin(root)
    url = f"http://{origin.authority}/acme/app.git"
    basic = "Basic " + base64.b64encode(b"x-access-token:" + CREDENTIAL).decode()
    temporary, home = home_dir()
    try:
        broker = fetch_broker(home, origin.authority)
        try:
            out, elapsed = fetch_ok(broker, ["clone", "--bare", "acme/app", "app.git"])
            check_ref_requests(origin, basic)
            print(f"clone --bare: {elapsed * 1000:.0f} ms, 3 requests, each with the bound httpBasic credential")
            origin.requests.clear()
            out, elapsed = fetch_ok(broker, ["-C", "app.git", "fetch", "origin", base, head])
            assert len(origin.requests) == 2, origin.requests
            print(f"fetch by SHA of base and head: {elapsed * 1000:.0f} ms, 2 requests\n  {out.strip()}")
            tree = pool_tree(home)
            theirs = native_fetch(scratch, url, [base, head], "native.git")
            same_repository(tree, "app.git", theirs, scratch, "first")
            print("object set, shallow, fetched refs and .idx equal native git's")
            check(broker, theirs, "app.git", ["log", "--oneline", f"{base}..{head}"])
            check(broker, theirs, "app.git", ["diff", f"{base}...{head}"])
            check(broker, theirs, "app.git", ["diff", "--name-status", base, head])
            check(broker, theirs, "app.git", ["show", f"{head}:src/new.rs"])
            print("log BASE..HEAD, diff A...B (no merge base, 128), diff and show equal native git's")
            for name, rev in [("base", base), ("head", head)]:
                out, elapsed = fetch_ok(broker, ["-C", "app.git", "worktree", "add", f"../{name}", rev])
                got = files(unpool(tree, name, scratch / f"pool-{name}"))
                assert got == archive(theirs, rev, scratch / f"archive-{name}"), name
                print(f"worktree add ../{name}: {elapsed * 1000:.0f} ms, {len(got)} files byte-identical to git archive")
            origin.requests.clear()
            out, elapsed = fetch_ok(broker, ["-C", "app.git", "fetch", "origin", "pull/1/r3"])
            assert len(origin.requests) == 3, origin.requests
            subprocess.run(["git", "-C", str(theirs), "fetch", "-q", "--depth=1", "origin",
                            "+refs/pull/1/r3:refs/remotes/origin/pull/1/r3"], check=True, env=GIT_ENV, capture_output=True)
            same_repository(tree, "app.git", theirs, scratch, "incremental")
            print(f"incremental fetch by ref, refs as haves: {elapsed * 1000:.0f} ms, 3 requests\n  {out.strip()}")
            out, elapsed = fetch_ok(broker, ["-C", "head", "checkout", after])
            assert files(unpool(tree, "head", scratch / "pool-head-r3")) == archive(theirs, after, scratch / "archive-r3")
            assert "Updated 2 files" in out and "removed 0" in out, out
            print(f"re-checkout of head at r3: {elapsed * 1000:.0f} ms\n  {out.strip()}")
            everything = b"".join(path.read_bytes() for path in tree.rglob("*") if path.is_file())
            assert CREDENTIAL not in everything and basic.split()[1].encode() not in everything
            assert b"x-access-token" not in everything
            print("no byte of the test credential is anywhere in the pool")
        finally:
            broker.stop()

        for injections, expect in [(2, "host-call-limit")]:
            broker = fetch_broker(home, origin.authority, injections=injections)
            try:
                origin.requests.clear()
                status, message = refused(broker, ["-C", "app.git", "fetch", "origin", "pull/1/head"])
                assert expect in message and len(origin.requests) == 2, (message, origin.requests)
                print(f"maxInjections {injections}: a ref fetch's third request is refused ({status}): {message}")
            finally:
                broker.stop()

        broker = fetch_broker(home, origin.authority)
        try:
            origin.requests.clear()
            status, message = refused(broker, ["clone", "--bare", "acme/other", "other.git"])
            assert "outside this secret's authorized HTTP scope" in message, message
            assert not origin.requests, origin.requests
            print(f"a repository outside the binding's paths is refused before any request: {message}")
        finally:
            broker.stop()

        broker = Broker(home, {"git.read": READ_GRANT, "git.hash": {}},
                        extra={"providerSettings": {"git": {"baseUrl": f"http://{origin.authority}"}}})
        try:
            origin.requests.clear()
            stdout, response, _ = broker.run(["-C", "app.git", "fetch", "origin", head])
            outcome = response["response"]["outcome"]
            assert outcome.get("type") != "invoked" and not origin.requests, response
            print(f"git.fetch without its own grant is refused: {outcome.get('type')}")
        finally:
            broker.stop()

        tree = pool_tree(home)
        used = pool_bytes(tree)
        tight = {**FETCH_LIMITS, "fs": {"perPool": {"maxBytes": used + 64, "maxFiles": 100_000,
                                                     "maxFileBytes": used + 64}}}
        before = {path: path.read_bytes() for path in tree.rglob("*") if path.is_file()}
        broker = fetch_broker(home, origin.authority, limits=tight)
        try:
            status, message = refused(broker, ["-C", "app.git", "fetch", "origin", "--depth", "3", head])
            assert status == 128 and "pool-bytes" in message and "nothing was evicted" in message, message
            print(f"fetch at the pool cap is refused ({status}): {message}")
            after_refusal = {path: path.read_bytes() for path in tree.rglob("*") if path.is_file()}
            assert after_refusal == before, "the refused fetch changed the pool"
            check(broker, theirs, "app.git", ["log", "--oneline", f"{base}..{head}"])
            check(broker, theirs, "app.git", ["show", f"{base}:README.md"])
            print("the pool is unchanged, and git log and git show keep serving")
        finally:
            broker.stop()
        entries = pool_entries(tree)
        # Room for the worktree's own files and not for its tree.
        few = {**FETCH_LIMITS, "fs": {"perPool": {"maxFiles": entries + 8}}}
        broker = fetch_broker(home, origin.authority, limits=few)
        try:
            status, message = refused(broker, ["-C", "app.git", "worktree", "add", "../again", head])
            assert status == 128 and "pool-files" in message and "nothing was written" in message, message
            assert not (tree / "again").exists()
            print(f"checkout over the pool's file cap is refused up front ({status}): {message}")
        finally:
            broker.stop()
    finally:
        origin.stop()
        temporary.cleanup()


def verify_clone_branch(scratch):
    """`clone --branch` through the broker, against native git's `--depth 1 --single-branch`."""
    root, served, base, head, after = fetch_fixture(scratch / "named")
    # Each name has a commit of its own: native git also brings any other tag on the commit it fetches.
    git_out(served, "branch", "release/1.x", f"{base}~1")
    git_out(served, "branch", "both", f"{base}~2")
    git_out(served, "tag", "both", f"{base}~3")
    git_out(served, "tag", "light", head)
    git_out(served, "-c", "user.name=A", "-c", "user.email=a@example.com", "tag", "-a", "-m", "v1", "v1", after)
    origin = Origin(root)
    url = f"http://{origin.authority}/acme/app.git"
    temporary, home = home_dir()
    try:
        broker = fetch_broker(home, origin.authority)
        try:
            for name in ["main", "release/1.x", "both", "light", "v1"]:
                for bare in [[], ["--bare"]]:
                    at = "-".join([name.replace("/", "-"), *bare])
                    argv = ["clone", "--depth", "1", "--single-branch", *bare, "--branch", name]
                    origin.requests.clear()
                    fetch_ok(broker, [*argv, "acme/app", at])
                    assert [(method, path) for method, path, _, _ in origin.requests] == [
                        ("GET", "/acme/app.git/info/refs"), ("POST", "/acme/app.git/git-upload-pack"),
                        ("POST", "/acme/app.git/git-upload-pack")], origin.requests
                    theirs = scratch / "named-native" / at
                    subprocess.run(["git", *argv, "-q", url, str(theirs)], check=True, env=GIT_ENV, capture_output=True)
                    ours = unpool(pool_tree(home), at, scratch / "named-pool" / at)
                    gitdir = "." if bare else ".git"
                    for file in ["HEAD", "shallow"]:
                        assert (ours / gitdir / file).read_bytes() == (theirs / gitdir / file).read_bytes(), (at, file)
                    assert git_out(ours, "for-each-ref") == git_out(theirs, "for-each-ref"), at
                    if not bare:
                        assert files(ours) == files(theirs), at
            print("clone --branch of a branch, a lightweight and an annotated tag, and a branch that shares its name "
                  "with a tag: files, HEAD and refs equal native git's, in 3 requests each")
            before = pool_state(home)
            status, message = refused(broker, ["clone", "--branch", "nope", "acme/app", "missing"])
            assert (status, message) == (128, "fatal: Remote branch nope not found in upstream origin\n"), message
            nothing_left(home, before, "a clone of a branch the server lacks")
        finally:
            broker.stop()
    finally:
        origin.stop()
        temporary.cleanup()


def review_fixture(scratch):
    """A served repository the size of a large project's pull request: about 885 files and 21 MB
    of text at base and head, 12 files changed and 2 added and 1 removed by the head, and 5 more
    changed by the next head. Generated, so the run needs no mirror of any real repository."""
    work = scratch / "review-work"
    rng = __import__("random").Random(1062)
    words = ["".join(rng.choice("abcdefghijklmnopqrstuvwxyz_") for _ in range(rng.randrange(2, 11)))
             for _ in range(3000)]

    def text(size):
        lines, total = [], 0
        while total < size:
            line = "    " * rng.randrange(4) + " ".join(rng.choice(words) for _ in range(rng.randrange(3, 12))) + "\n"
            lines.append(line)
            total += len(line)
        return "".join(lines).encode()

    paths = ["README.md", "Cargo.toml", "Cargo.lock", "LICENSE", "deny.toml"]
    for crate in range(40):
        paths += [f"crates/c{crate:02}/Cargo.toml"]
        paths += [f"crates/c{crate:02}/src/m{module:02}.rs" for module in range(17)]
        paths += [f"crates/c{crate:02}/src/inner/i{module}.rs" for module in range(2)]
        paths += [f"crates/c{crate:02}/tests/t{module}.rs" for module in range(2)]
    tree = {path: text(rng.randrange(2_000, 45_000)) for path in paths}
    env = {**GIT_ENV, "GIT_AUTHOR_NAME": "A", "GIT_AUTHOR_EMAIL": "a@example.com",
           "GIT_COMMITTER_NAME": "A", "GIT_COMMITTER_EMAIL": "a@example.com",
           "GIT_AUTHOR_DATE": "1700000000 +0000", "GIT_COMMITTER_DATE": "1700000000 +0000"}
    subprocess.run(["git", "init", "-q", "-b", "main", str(work)], check=True, env=env)

    def git(*args):
        return subprocess.run(["git", "-C", str(work), *args], capture_output=True, check=True,
                              env=env).stdout.decode().strip()

    def commit(changes, message):
        for path, data in changes.items():
            if data is None:
                git("rm", "-q", path)
                continue
            (work / path).parent.mkdir(parents=True, exist_ok=True)
            (work / path).write_bytes(data)
        git("add", "-A")
        git("commit", "-q", "-m", message)
        return git("rev-parse", "HEAD")

    commit({path: text(1_000) for path in paths[:50]}, "history")
    base = commit(tree, "base")
    changed = rng.sample(paths[5:], 15)
    head = commit({**{path: tree[path] + text(2_000) for path in changed[:12]},
                   "crates/c00/src/added.rs": text(3_000), "crates/c01/src/added.rs": text(3_000),
                   changed[12]: None}, "head")
    after = commit({path: tree[path] + text(4_000) for path in changed[:5]}, "r3")
    git("branch", "pr-head", head)
    git("branch", "pr-r3", after)
    git("reset", "-q", "--hard", base)
    root = scratch / "review-srv"
    served = root / "acme" / "review.git"
    served.parent.mkdir(parents=True)
    subprocess.run(["git", "clone", "-q", "--bare", "--no-local", str(work), str(served)], check=True, env=env)
    for ref, rev, branch in [("refs/pull/2/head", head, "pr-head"), ("refs/pull/2/r3", after, "pr-r3")]:
        git_out(served, "update-ref", ref, rev)
        git_out(served, "update-ref", "-d", f"refs/heads/{branch}")
    git_out(served, "config", "uploadpack.allowReachableSHA1InWant", "true")
    git_out(served, "repack", "-adq")
    return root, served, base, head, after


def no_credential(home, basic):
    everything = b"".join(path.read_bytes() for path in pool_tree(home).rglob("*") if path.is_file())
    assert CREDENTIAL not in everything and basic.split()[1].encode() not in everything
    assert b"x-access-token" not in everything


def pool_state(home):
    """Everything in the pool, by path: a file's bytes, or None for a directory."""
    tree = pool_tree(home)
    return {str(path.relative_to(tree)): path.read_bytes() if path.is_file() else None for path in tree.rglob("*")}


def staged(home):
    """What the broker holds that no call sees yet: staged files and private directories."""
    return [path for stage in (home / "storage" / "workspace" / "pools").glob("**/stage") for path in stage.rglob("*")]


def nothing_left(home, before, label):
    assert pool_state(home) == before, f"{label} changed the pool"
    assert not staged(home), (label, staged(home))
    print(f"  nothing is left of {label}: no pack, index or directory, in the pool or staged")


class PackSeen(threading.Thread):
    """Watches the broker's staging area for a clone's pack, and runs `act` when it is there."""

    def __init__(self, home, act=None):
        super().__init__(daemon=True)
        self.home, self.act, self.seen, self.done = home, act, False, threading.Event()
        self.start()

    def run(self):
        while not self.seen and not self.done.wait(0.002):
            try:
                self.seen = any(path.suffix == ".pack" for path in staged(self.home))
            except OSError:
                continue  # The clone finished under the walk.
        if self.seen and self.act:
            self.act()

    def stop(self):
        self.done.set()
        self.join()
        return self.seen


def fuel_used(broker):
    return int(re.findall(r"fuel\.consumed[\"=: ]+(\d+)", broker.log.read_text())[-1])


def verify_killed(origin):
    """A clone the broker kills after its pack is written leaves nothing: out of fuel, trapped at a
    budget, and with the broker itself killed. The pool then has room for exactly one clone more, so
    the next one into the same DIR succeeds only if the killed one's quota came back."""
    temporary, home = home_dir()
    clone = ["clone", "--depth", "1", "acme/review", "repo"]

    def broker_with(limits=None, fuel=None):
        return fetch_broker(home, origin.authority, repositories=("acme/review",), limits=limits, fuel=fuel)

    try:
        broker = broker_with()
        try:
            fetch_ok(broker, ["clone", "--bare", "--depth", "1", "acme/review", "repo.git"])
            packed = fuel_used(broker)
            fetch_ok(broker, ["-C", "repo.git", "worktree", "add", "../first", "HEAD"])
            before, used = pool_state(home), pool_bytes(pool_tree(home))
            fetch_ok(broker, clone)
            fuel = (packed + fuel_used(broker)) // 2
            room = pool_bytes(pool_tree(home)) + 64 * 1024
            assert room - used > 20 * MIB, (room, used)
        finally:
            broker.stop()
        shutil.rmtree(pool_tree(home) / "repo")
        tight = {**FETCH_LIMITS, "fs": {"perPool": {"maxBytes": room, "maxFileBytes": 16 * MIB}}}
        budget = {**tight, "maxWriteBytesPerInvocation": 16 * MIB}
        for label, limits, given, error in [("a clone out of fuel", tight, fuel, None),
                                            ("a clone trapped at its write budget", budget, None, "storage-quota")]:
            broker = broker_with(limits, given)
            try:
                watch = PackSeen(home)
                stdout, result, _ = fetched(broker, clone)
                assert watch.stop(), f"{label} was killed before its pack was written"
                assert result["outcome"] == "Failed" and error in (None, result["error"]), (stdout, result)
                print(f"{label}: {result['outcome']}, {result['error']}")
                nothing_left(home, before, label)
            finally:
                broker.stop()
            broker = broker_with(tight)
            try:
                fetch_ok(broker, clone)
            finally:
                broker.stop()
            shutil.rmtree(pool_tree(home) / "repo")

        label = "a clone whose broker was killed"
        broker = broker_with(tight)
        watch = PackSeen(home, broker.process.kill)
        try:
            broker.run(clone)
            raise AssertionError("the clone ended before its broker was killed")
        except (OSError, AssertionError) as error:
            assert watch.stop() and broker.process.wait(timeout=20) < 0, error
        finally:
            broker.stop()
        assert pool_state(home) == before and staged(home), f"{label}: the pool changed, or nothing was staged"
        broker = broker_with(tight)
        try:
            print(f"{label}, after the next start:")
            nothing_left(home, before, label)
            fetch_ok(broker, clone)
            check(broker, unpool(pool_tree(home), "repo.git", home / "native.git"), "first", ["log", "--oneline", "-1"])
            print("the next clone into the same directory succeeds each time, in a pool with room for one")
        finally:
            broker.stop()

        shutil.rmtree(pool_tree(home) / "repo")
        theirs = pool_tree(home) / "repo" / "notes.txt"

        def write_theirs():
            theirs.parent.mkdir()
            theirs.write_bytes(b"theirs\n")

        broker = broker_with()
        try:
            watch = PackSeen(home, write_theirs)
            _, message = refused(broker, clone)
            assert watch.stop() and "repo" in message, message
            assert pool_state(home) == {**before, "repo": None, "repo/notes.txt": b"theirs\n"}
            assert not staged(home), staged(home)
            print(f"a file put in its directory while a clone ran is kept, and the clone is refused: {message}")
        finally:
            broker.stop()
    finally:
        temporary.cleanup()


def verify_review(scratch):
    """The agent's review flow on a review-sized repository: refused whole at the broker's default
    per-invocation budgets, and run whole with them raised, compared with native git and timed."""
    root, served, base, head, after = review_fixture(scratch / "review")
    count = len(git_out(served, "ls-tree", "-r", "--name-only", base).splitlines())
    size = sum(int(line.split()[3]) for line in git_out(served, "ls-tree", "-r", "-l", base).decode().splitlines())
    print(f"review fixture: {count} files, {size} bytes at base")
    origin = Origin(root)
    basic = "Basic " + base64.b64encode(b"x-access-token:" + CREDENTIAL).decode()
    budgets = ["maxReadBytesPerInvocation", "maxWriteBytesPerInvocation", "maxHostCallsPerInvocation"]
    try:
        temporary, home = home_dir()
        try:
            assert all(LIMITS[key] == value for key, value in DEFAULT_BUDGETS.items()), LIMITS
            broker = fetch_broker(home, origin.authority, repositories=("acme/review",), limits=LIMITS)
            try:
                print("the broker's default per-invocation budgets: "
                      + ", ".join(f"{key} {LIMITS[key]}" for key in budgets))
                stdout, result, elapsed = fetched(broker, ["clone", "--depth", "1", "acme/review", "repo"])
                assert result["outcome"] == "Failed" and result["error"] == "storage-quota", (stdout, result)
                print(f"clone --depth 1 acme/review repo at the defaults: {elapsed * 1000:.0f} ms, refused by "
                      f"the broker: {result['outcome']}, {result['error']}")
                nothing_left(home, {}, "the clone")
                out, _ = fetch_ok(broker, ["clone", "--bare", "--depth", "1", "acme/review", "repo.git"])
                print(f"clone --bare fits the defaults:\n  {out.strip()}")
                fetch_ok(broker, ["-C", "repo.git", "fetch", "origin", base, head])
                before = pool_state(home)
                stdout, result, elapsed = fetched(broker, ["-C", "repo.git", "worktree", "add", "../base", base])
                assert result["outcome"] == "Failed" and result["error"] == "storage-quota", (stdout, result)
                print(f"worktree add ../base at the defaults: {elapsed * 1000:.0f} ms, refused by the broker: "
                      f"{result['outcome']}, {result['error']}")
                nothing_left(home, before, "the worktree")
                no_credential(home, basic)
            finally:
                broker.stop()
        finally:
            temporary.cleanup()

        temporary, home = home_dir()
        try:
            broker = fetch_broker(home, origin.authority, repositories=("acme/review",))
            try:
                print("raised: " + ", ".join(f"{key} {FETCH_LIMITS[key]}" for key in budgets))
                theirs = native_fetch(scratch, f"http://{origin.authority}/acme/review.git", [base, head],
                                      "review-native.git")
                origin.requests.clear()
                started = time.monotonic()
                out, elapsed = fetch_ok(broker, ["clone", "--depth", "1", "acme/review", "repo"])
                print(f"clone --depth 1 acme/review repo: {elapsed * 1000:.0f} ms, {len(origin.requests)} requests\n"
                      f"  {out.strip()}")
                origin.requests.clear()
                out, elapsed = fetch_ok(broker, ["-C", "repo", "fetch", "origin", base, head])
                print(f"fetch origin BASE HEAD: {elapsed * 1000:.0f} ms, {len(origin.requests)} requests\n"
                      f"  {out.splitlines()[0]}")
                tree = pool_tree(home)
                for name, rev in [("base", base), ("head", head)]:
                    out, elapsed = fetch_ok(broker, ["-C", "repo", "worktree", "add", f"../{name}", rev])
                    got = files(unpool(tree, name, scratch / f"review-pool-{name}"))
                    assert got == archive(theirs, rev, scratch / f"review-archive-{name}"), name
                    print(f"worktree add ../{name}: {elapsed * 1000:.0f} ms, {len(got)} files byte-identical "
                          f"to git archive")
                print(f"cold total: {time.monotonic() - started:.1f} s")
                check(broker, theirs, "repo", ["diff", "--numstat", base, head])
                check(broker, theirs, "repo", ["log", "--oneline", f"{base}..{head}"])
                origin.requests.clear()
                out, elapsed = fetch_ok(broker, ["-C", "repo", "fetch", "origin", "pull/2/r3"])
                print(f"incremental fetch of the next head: {elapsed * 1000:.0f} ms, {len(origin.requests)} "
                      f"requests\n  {out.splitlines()[0]}")
                out2, elapsed2 = fetch_ok(broker, ["-C", "head", "checkout", after])
                subprocess.run(["git", "-C", str(theirs), "fetch", "-q", "--depth=1", "origin",
                                "+refs/pull/2/r3:refs/remotes/origin/pull/2/r3"], check=True, env=GIT_ENV,
                               capture_output=True)
                assert files(unpool(tree, "head", scratch / "review-pool-r3")) == archive(
                    theirs, after, scratch / "review-archive-r3")
                print(f"re-checkout of head at the next head: {elapsed2 * 1000:.0f} ms\n  "
                      f"{out2.strip().splitlines()[-1]}")
                print(f"incremental total: {(elapsed + elapsed2):.2f} s")
                no_credential(home, basic)
                print("no byte of the test credential is anywhere in either pool")
            finally:
                broker.stop()
                print(f"brokerd peak resident memory {broker.peak.peak_kib / 1024:.1f} MiB")
        finally:
            temporary.cleanup()
        verify_killed(origin)
    finally:
        origin.stop()


def verify_github(scratch):
    """The one live comparison: #1062's base and head from github.com, without a credential."""
    base, head, _ = PR1062
    temporary, home = home_dir()
    try:
        broker = fetch_broker(home, "github.com", credential=False)
        try:
            out, elapsed = fetch_ok(broker, ["clone", "--bare", "dekopon-agents/dekopon", "dekopon.git"])
            print(f"github clone --bare: {elapsed * 1000:.0f} ms\n  {out.strip()}")
            out, elapsed = fetch_ok(broker, ["-C", "dekopon.git", "fetch", "origin", base, head])
            print(f"github fetch of #1062 base and head: {elapsed * 1000:.0f} ms\n  {out.strip()}")
            theirs = native_fetch(scratch, "https://github.com/dekopon-agents/dekopon.git", [base, head], "github.git")
            same_repository(pool_tree(home), "dekopon.git", theirs, scratch, "github")
            print("github: object set, shallow, fetched refs and .idx equal native git's")
            for name, rev in [("base", base), ("head", head)]:
                out, elapsed = fetch_ok(broker, ["-C", "dekopon.git", "worktree", "add", f"../{name}", rev])
                got = files(unpool(pool_tree(home), name, scratch / f"github-{name}"))
                assert got == archive(theirs, rev, scratch / f"github-archive-{name}"), name
                print(f"github worktree add ../{name}: {elapsed * 1000:.0f} ms, {len(got)} files byte-identical")
            check(broker, theirs, "dekopon.git", ["log", "--oneline", f"{base}..{head}"])
            check(broker, theirs, "dekopon.git", ["diff", f"{base}...{head}"])
            _, _, after = PR1062
            out, elapsed = fetch_ok(broker, ["-C", "dekopon.git", "fetch", "origin", after])
            print(f"github incremental fetch of {after[:8]}, refs as haves: {elapsed * 1000:.0f} ms\n  {out.strip()}")
            native_out = subprocess.run(["git", "-C", str(theirs), "fetch", "--progress", "--depth=1", "origin",
                                         f"+{after}:refs/fetched/{after}"], capture_output=True, env=GIT_ENV, check=True)
            print(f"  native: {[line for line in native_out.stderr.decode().replace(chr(13), chr(10)).splitlines() if 'Total' in line]}")
            same_repository(pool_tree(home), "dekopon.git", theirs, scratch, "github-incremental")
            out, elapsed = fetch_ok(broker, ["-C", "head", "checkout", after])
            assert files(unpool(pool_tree(home), "head", scratch / "github-head-r3")) == archive(
                theirs, after, scratch / "github-archive-r3")
            print(f"github re-checkout of head: {elapsed * 1000:.0f} ms\n  {out.strip()}")
        finally:
            broker.stop()
            print(f"brokerd peak resident memory {broker.peak.peak_kib / 1024:.1f} MiB")
    finally:
        temporary.cleanup()


def check(broker, repo, at, argv, label=None, stdin=None, *, success_line=None):
    """Runs `git -C at argv` through the broker and asserts native git's stdout and status."""
    expected, expected_status = native(repo, argv)
    stdout, response, elapsed = broker.run(["-C", at, *argv], stdin)
    outcome = invoked(response)
    result = outcome["result"]
    assert outcome["capability"] == "git.read", response
    assert (stdout, status_of(result)) == (expected, expected_status), (
        label or argv, len(stdout), len(expected), status_of(result), expected_status, response)
    if success_line is not None:
        assert expected_status == 0 and success_line in stdout.splitlines(), (argv, stdout, response)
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
                ["log", "--oneline", "--decorate", "--all", "--date=short", "-n", "3"],
                ["diff", "--stat", BASE, HEAD],
            ]:
                check(broker, source, at, argv)
            stdout, response, _ = broker.run(["-C", at, "diff", "--stat=40", BASE, HEAD])
            result = invoked(response)["result"]
            assert (stdout, status_of(result)) == (b"", 129), response
            assert "--numstat" in result["detail"]["message"], response
            print(f"refused: {result['detail']['message']}")
            stdout, response, _ = broker.run(["hash-object", "--stdin"], stdin=b"hello\n")
            assert invoked(response)["capability"] == "git.hash", response
            assert stdout == b"ce013625030ba8dba906f756967f9e9ca394464a\n", (stdout, response)
            print("pr976 fixture: byte-identical to native git through the broker")
            if STAGE:
                check(broker, source, at, ["show", "--stat", HEAD])
                check(broker, source, at, ["show", "-s", HEAD])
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
        broker = Broker(home, {"git.read": READ_GRANT, "git.hash": {}}, limits=FETCH_LIMITS)
        try:
            check(broker, heavy, "repos/heavy.git", ["diff", "main~1", "main"])
            check(broker, heavy, "repos/heavy.git", ["diff", "main~1", "main", "--", "small.txt"])
            check(broker, heavy, "repos/heavy.git", ["show", "--stat", "HEAD"], success_line=b" small.txt |   1 +")
            print("show --stat HEAD: small.txt gained one line, byte-identical to native git")
            check(broker, heavy, "repos/heavy.git", ["show", "-s", "HEAD"])
            stdout, response, _ = broker.run(["hash-object", "--stdin"], stdin=b"")
            assert stdout == b"e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\n", response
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

        verify_fetch(scratch)
        verify_clone_branch(scratch)
        verify_review(scratch)
        if GITHUB:
            verify_github(scratch)
    finally:
        temporary.cleanup()
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    try:
        main()
    except (AssertionError, OSError, subprocess.TimeoutExpired) as error:
        print(f"broker verification failed: {error}", file=sys.stderr)
        raise SystemExit(1)
