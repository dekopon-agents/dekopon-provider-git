#!/usr/bin/env python3
"""Run the published fetch example against git http-backend on loopback."""
import base64
import json
import os
import pathlib
import secrets
import shutil
import subprocess
import tempfile

from verify_broker import (BROKER, COMPONENT, ROOT, BrokerProcess, Origin, check_ref_requests,
                           fetch_fixture, git_out, invoked, pool_tree, unpool)

EXAMPLE = ROOT / "examples" / "fetch"


def prepare(home, authority, credential):
    """Substitute only the caller UID, ephemeral authority and private file location."""
    config = json.loads((EXAMPLE / "broker.json").read_text().replace("127.0.0.1:8080", authority))
    assert config["providerSettings"]["git"]["baseUrl"] == f"http://{authority}"
    config["identities"][0]["uid"] = os.getuid()
    (home / "broker.json").write_text(json.dumps(config))
    shutil.copyfile(EXAMPLE / "policies.cedar", home / "policies.cedar")
    shutil.copyfile(COMPONENT, home / "git-provider.wasm")

    document = json.loads((EXAMPLE / "secrets.json").read_text().replace("127.0.0.1:8080", authority))
    login, = document["secrets"]
    assert login["source"] == {"kind": "secureFile", "path": "/run/git-example/credential"}
    assert login["destinations"] == [authority]
    binding, = login["bindings"]
    # Also catch a wider binding that the provider would never exercise, e.g. git-receive-pack.
    assert binding["capabilities"] == ["git.fetch"]
    assert binding["allowedHosts"] == [authority]
    assert set(binding["allowedMethods"]) == {"GET", "POST"}
    assert binding["allowedPaths"] == [
        {"match": "exact", "path": "/acme/app.git/info/refs"},
        {"match": "exact", "path": "/acme/app.git/git-upload-pack"},
    ]
    assert binding["maxInjections"] == 3
    login["source"]["path"] = str(home / "credential")
    (home / "credential").write_bytes(credential)
    (home / "secrets.json").write_text(json.dumps(document))


def verify(home, origin, expected_head):
    credential = secrets.token_hex(24).encode()
    encoded = base64.b64encode(b"x-access-token:" + credential)

    def check_clean(data):
        assert credential not in data and encoded not in data and b"x-access-token" not in data, (
            "credential found in output or workspace")

    prepare(home, origin.authority, credential)
    config = home / "broker.json"
    check = subprocess.run([BROKER, "check", "--materialized", str(config), "--output", "json"],
                           capture_output=True, timeout=60)
    check_clean(check.stdout)
    check_clean(check.stderr)
    assert check.returncode == 0, (check.stdout, check.stderr)
    access, = json.loads(check.stdout)["credentialAccess"]["credentials"]
    assert any(p["effect"] == "forbid" and "testsSelection" in p["flags"] for p in access["policies"])
    print("Materialized configuration OK")

    def run(*args):
        stdout, response, _ = broker.run(args)
        check_clean(stdout)
        check_clean(json.dumps(response).encode())
        return response

    broker = BrokerProcess(home, config)
    try:
        clone = invoked(run("clone", "--bare", "acme/app", "app.git"))
        assert clone["capability"] == "git.fetch" and clone["result"]["outcome"] == "Succeeded", clone
        check_ref_requests(origin, "Basic " + encoded.decode())
        print("acme/app cloned with 3 authenticated requests")
        origin.requests.clear()

        other = invoked(run("clone", "--bare", "acme/other", "other.git"))["result"]
        assert other["outcome"] == "Denied", other
        assert "/acme/other.git/info/refs is outside" in other["detail"]["message"], other
        assert not origin.requests, "the other repository received a request"
        print("acme/other denied before HTTP")

        push = run("-C", "app.git", "push", "origin", "main")["response"]["outcome"]
        assert push["type"] == "refused" and "'push' is not supported" in push["error"]["message"], push
        assert not origin.requests, "push reached the origin"
        print("push refused before HTTP")
    finally:
        broker.stop()

    check_clean(broker.log.read_bytes())
    tree = pool_tree(home)
    assert not (tree / "other.git").exists()
    for path in tree.rglob("*"):
        if path.is_file():
            check_clean(path.read_bytes())
    repo = unpool(tree, "app.git", home / "native.git")
    assert git_out(repo, "rev-parse", "HEAD").decode().strip() == expected_head
    url = f"http://{origin.authority}/acme/app.git\n"
    assert git_out(repo, "config", "--get-all", "remote.origin.url") == url.encode()
    print("Clean origin, workspace and command output")


if __name__ == "__main__":
    os.umask(0o077)
    subprocess.run([BROKER, "--version"], check=True, timeout=25)
    with tempfile.TemporaryDirectory(prefix="git-example-") as directory:
        home = pathlib.Path(directory).resolve()
        root, served, base, _, _ = fetch_fixture(home / "fixture")
        shutil.copytree(served, root / "acme/other.git")
        origin = Origin(root)
        try:
            verify(home, origin, base)
        finally:
            origin.stop()
