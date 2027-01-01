# Git for Dekopon

Gives a [Dekopon](https://github.com/dekopon-agents/dekopon) agent the `git` command, in the workspace
its conversation keeps. It can clone and fetch from GitHub or a git server you choose, check out any
revision, and read history, diffs and status. It can't commit or push, and it never sees your token:
Dekopon's broker adds it to each request on the way out.

Use `git ls-files` for this checkout's index or `git ls-tree -r --name-only HEAD` for committed paths,
even in a bare clone.

`git --help` lists the commands. This isn't git itself, and what it leaves out it refuses by name.

## Try it

After downloading the example and plugin from GitHub, the test runs offline. It clones from a server
on your machine, then shows the broker refusing a second repository and the plugin refusing a push.
You need Python 3, Git with `git http-backend`, and a current `dekopon-brokerd` on your path.

```sh
git clone --depth 1 https://github.com/dekopon-agents/dekopon-provider-git
cd dekopon-provider-git
release=https://github.com/dekopon-agents/dekopon-provider-git/releases/latest/download
curl -fsSL -O "$release/git-provider.wasm" -O "$release/git-provider.wasm.sha256"
chmod go-w git-provider.wasm
shasum -a 256 -c git-provider.wasm.sha256 &&
python3 tests/verify_fetch_example.py
```

The test ends with `Clean origin, workspace and command output` and removes its temporary workspace.

Use `gh` to check that GitHub built the file from this repository.

```sh
gh attestation verify git-provider.wasm --repo dekopon-agents/dekopon-provider-git \
  --signer-repo dekopon-agents/provider-workflows
```

To upgrade a local install, replace `git-provider.wasm` and restart the broker. For a registry install,
pin `ghcr.io/dekopon-agents/provider-git` [by its digest](https://dekopon-agents.github.io/providers/ship/#install)
in your provider set. To upgrade, change the digest and rerun the install command with your existing
paths before restarting.

```sh
dekopon-brokerd provider sync --provider-set providers.yaml \
  --lock-file providers.lock.yaml --store store
```

## Use it with GitHub

In GitHub, make a login that can only read: a fine-grained personal access token, or a GitHub App
installation, with **Contents: read-only** on the repositories the agent needs. Then put the grants from
[`examples/fetch`](examples/fetch/) in your broker's files, with these changes:

- In `broker.json`, take out `providerSettings.git` and `allowPlaintextLoopback`, and set `allowedHosts` to
  `github.com`. The people and the agent are examples too.
- In `secrets.json`, set `destinations` and `allowedHosts` to `github.com`, `source.path` to the broker-only
  token file outside the workspace, and replace `acme/app` in both paths with your repository. Those two paths
  are all a clone or a fetch asks for. Each repository needs its own pair.
- To let the agent look at what it cloned, grant `git.read` too. Copy `timeoutMs` and `storage` from
  `git.fetch`, change `access` to `read-only` and omit `http`. Copy the `reviewer-fetch` permit in
  `policies.cedar` under a new `@id` and change the action to `git.read`. It needs no login.

For a GitHub App, the broker can make the tokens itself:
[Dekopon's example](https://github.com/dekopon-agents/dekopon/tree/main/examples/github-app) has the same
grant with one. For another server, set `providerSettings.git.baseUrl`, put its host where `github.com` goes
above, and its repository's paths in the secret map. It has to speak version 2 of git's protocol over HTTP,
and allow shallow fetches of SHA-1 repositories.

**A clone that's too big fails.** It arrives as one response and is unpacked in memory, so raise
`maxResponseBytes` in the grant, and `maxHttpResponseBytes` and `maxMemoryBytes` under `hostLimits`.
The workspace has to hold the download and the checked-out files together, and nothing in it is cleared
to make room. A checkout of very many files can also run into the broker's limit on open files.

## What it leaves open

- **Everybody who may use the agent in the conversation can read a clone**, whoever's login fetched it.
- **What a repository says can steer the agent**: its files, and its commit messages.
- **Nothing locks the workspace.** `git checkout [REV] -- PATH` can erase edits saved before checkout
  opens each tracked file, even while the command is running. If another writer changes a file after
  checkout opens it for replacement, the broker refuses the whole checkout, even after git prints
  `Updated`. Two clones or worktrees can collide after printing `Checked out`. Check the call's result
  and the conflicting path before trying again.
- **A checkout changes files one after another**, so somebody reading meanwhile can see a mix. A broker that
  dies in the middle can leave it so, with `HEAD` already on the new revision. `git status` shows which
  files still have the old contents.
- **Work you haven't pushed can be deleted.** By default, when a write would take all conversations'
  folders past 25 GiB together, the broker empties those unused longest, for good. Set
  `reclaimBudgetBytes: 0` under `storage.fs` to stop that.
- **A checkout isn't quite the repository.** Scripts aren't executable, a symbolic link is a file that holds
  its target, and a submodule is an empty directory.
- **Every object in a download is hashed, but the download's own checksum is taken on trust.**

## Working on it

CI runs neither `tests/verify_fetch_example.py` nor `tests/verify_broker.py`, which try the plugin in a real
broker. The second takes only the broker version it names at its top. Set `DEKOPON_BROKERD` to that
binary's path. The component comes from `build.sh` in
[provider-workflows](https://github.com/dekopon-agents/provider-workflows).

## Licence

[MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), as you choose.

To report a security hole, see [SECURITY.md](SECURITY.md).
