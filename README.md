# Dekopon git provider

`git` for Dekopon agents. It needs a broker that serves `dekopon:storage` 0.2.0, as `dekopon-brokerd` 0.128.0 does. The provider has two Low-risk, read-only typed capabilities and one Medium-risk write capability:

- **`git.read`** runs `git rev-parse`, `git log`, `git show` and `git diff` on a bare repository in the conversation's workspace. It reads the pool only through `dekopon:storage/workspace` (`open`, `stat`, `list`, `read-at`) and never writes. The broker must grant it the workspace, read-only.
- **`git.hash`** runs `git hash-object --stdin`: it prints the blob id of piped stdin. It imports nothing beyond stdio and needs no storage grant.
- **`git.fetch`** runs `git clone`, `git fetch`, `git checkout` and `git worktree add`. It is the only capability that imports HTTP, and the only one that writes the workspace. See [Fetching](#fetching).

The agent types git as usual: `git -C repos/app.git diff main topic -- src/`. `-C PATH` (repeatable, each relative to the last) and `--git-dir PATH` name the repository's directory in the workspace. Without either, the repository is the workspace root. A repository path is relative, with no leading `/` and no `..`. Each `-C` and `--git-dir` value is checked before they are joined; one that breaks the rule is a usage error (exit 2).

```json
{"repository":"repos/app.git","command":"diff","args":["main","topic","--","src/"]}
```

`command` is `rev-parse`, `log`, `show` or `diff`, and `args` are the command's arguments as git takes them, at most 256. `git.hash` takes `{}`.

## What runs

Output matches native git byte for byte, and so does the exit status. Git configuration and attributes are never read, so the output is native git's under default configuration.

- **`rev-parse REV...`** accepts:
  - revisions: refs, `HEAD`, `@`, full ids, unique abbreviations of at least 4 digits;
  - suffixes: `~N`, `^N`, `^{commit|tree|blob|tag|object}`, `^{}`;
  - `REV:PATH`, `A..B`, `^REV`, `REV^@`;
  - `--verify`, `--short[=N]`.
- **`log [OPTIONS] [REV | ^REV | A..B]... [-- PATH...]`** walks commits as git's default date-ordered walk does.
  - Formats: `--oneline`, `--pretty=`/`--format=` with `oneline`, `short`, `medium` (the default), `full`, `fuller`, or a `format:`/`tformat:` string.
  - Placeholders: `%H %h %T %t %P %p %an %ae %ad %at %ai %aI %as`, the same for the committer (`%c…`), `%s %b %B %n %% %xNN`.
  - Options: `-n N`, `-N`, `--max-count`, `--skip`, `--first-parent`, `--merges`, `--no-merges`, `--reverse`, `--abbrev-commit`.
  - With `-- PATH...` it lists the commits that changed those paths, with git's default history simplification. A PATH is as for `diff`. The list stops where a file was moved to its name: `git show` of that commit names the old one.
  - On a shallow clone the oldest commit is listed for every path it holds, as native git does; fetch more history first, as `git fetch --deepen 50 origin SHA`.
- **`show [--no-renames] [COMMIT | REV:PATH]...`** prints a commit's header, message and patch against its first parent, or against the empty tree for a root commit. `REV:PATH` prints a blob, or a tree's listing. Several objects are printed in order; without one, it shows `HEAD`. A merge prints no patch.
- **`diff [FLAGS] BASE HEAD [-- PATH...]`**, also written `BASE..HEAD` or `^BASE HEAD`, compares the two revisions' trees. FLAGS are:
  - `--name-only`, `--name-status`, `--numstat`;
  - `-U<n>`/`--unified=<n>`, with a number (both print the patch), and `--full-index`;
  - `--no-renames`;
  - the no-ops `--no-ext-diff`, `--no-textconv`, `--no-color`.

  `diff` and `show` find renames as native git does by default: at 50% alike or more, and past 1,000 × 1,000 files left to compare only identical files and files whose name is unique on both sides. A path-limited `diff` sees only the paths it names, so a file moved from outside them reads as added. `--no-renames` prints a deletion and an addition.

  `-U0` trims the two files' common tail before diffing, as native git does at zero context, so hunk positions and `--numstat` counts match it there too.

  A PATH is a file or directory relative to the repository root. A directory selects everything under it, with or without its trailing `/`. A partial name (`crates/app` for `crates/app-server/`) selects nothing, and a pathspec that selects nothing prints nothing and exits 0. An empty PATH exits 128, as in native git. A path without `--` before it exits 128, as native git does in a bare repository ("ambiguous argument … Use '--' to separate paths from revisions").
- **`hash-object --stdin`** hashes piped stdin, or the empty blob when nothing is piped.

Exit statuses:

| Status | When |
|---|---|
| 0 | Success. |
| 128 | Native git's fatal errors, with its messages; also the limits below. |
| 129 | A form this provider refuses, named in the message. |
| 2 | Usage errors from the command line, among them every git command other than these five. |

## Documented differences from native git

Native git accepts each of these. This provider refuses it with exit 129 and a message naming the form:

- `diff --stat` and the other stat forms (`--numstat` gives per-file counts);
- glob pathspecs (`*`, `?`, `[`, `\`) and pathspec magic (a leading `:`);
- every other diff option, among them `-p`, `-u`, `--patch`, `--color`, a `--no-pager` after the command word (also refused by `log` and `show`, as native git refuses it there), `-U` or `--unified` without a number, `-M`/`--find-renames` (renames are already found), `-z`, `--exit-code` and `--word-diff`;
- `diff` of two blobs (`diff REV:PATH REV:PATH`); use `diff BASE HEAD -- PATH`;
- `REV^@`, `REV^!` and `REV^-N` in `log`, `show` and `diff`, and `REV^!` and `REV^-N` in `rev-parse`. Name the revisions instead, as `BASE..HEAD`;
- `A...B` in `rev-parse` and `log`. `diff A...B` diffs the merge base against `B`, as native git does; with no merge base, as over a shallow fetch, it fails with native's `no merge base` (exit 128), and with several it is refused;
- three or more revisions to `diff`;
- a pathspec on `show`. Use `diff COMMIT~1 COMMIT -- PATH`;
- `show` of an annotated tag (use `show 'TAG^{commit}'`) or a range, and its other options, among them `--stat`, `--name-only` and `-p`. Use `diff --name-status COMMIT~1 COMMIT`;
- `rev-parse` options other than `--verify` and `--short`;
- `log` options other than those above, `--date`, and the placeholders `%ar`, `%d`, `%C(…)`, `%G?` and the like.

Other differences:

- `show` of a merge prints the header and message only. Native git adds a combined diff where the merge differs from every parent.
- `show` of a shallow clone's oldest commit prints the header, the message and a line that says to run `git fetch --deepen 1 origin COMMIT`. Native git prints the commit's whole tree as added.
- `log -- PATH` never follows a rename (`--follow`), and copies are never looked for.
- Past the rename limit native git also warns on stderr; this provider doesn't.
- `.gitattributes`, `.mailmap` and configuration are never read. Binary detection is git's default: a NUL in the first 8000 bytes.
- Reflog (`@{…}`), `:/text`, `^{/text}`, index (`:path`) and `describe` names do not resolve.
- The repository is bare, a non-bare clone's `.git`, or a working tree whose `.git` file points at its repository (`worktree add`), without alternates. Loose objects, several packs, packed refs and `shallow` are read.

## Limits

Each call reads the pool through range reads directed by the pack indexes. Every byte and call is counted. Native git has no such limits. A call that would cross one fails with exit 128, naming the limit, and writes nothing. The next call runs normally.

| Limit | Value |
|---|---|
| Bytes read from the workspace (the broker's default `maxReadBytesPerInvocation`) | 16 MiB |
| Workspace calls (`maxHostCallsPerInvocation`) | 4,096 |
| Output | 8 MiB |
| One object | 8 MiB |
| Stdin to `git.hash` | 16 MiB |

How the budget is spent:

- Every call reads each `.idx` file whole, about 28 bytes per object. That is 660 KB for dekopon's 23,000 objects. A repository past roughly 500,000 objects spends the whole budget on its indexes.
- Pack entries are read by exact extent. Read-ahead grows only while reads run in sequence, as in a commit walk.
- Finding renames reads every added and deleted file, even for `--name-only`. A refusal there names `--no-renames`, which skips it.
- `log -- PATH` reads the trees on the way to PATH for each commit it walks. Past a limit, use `-n N` or a range.
- `--numstat` together with a patch reads each changed blob larger than the 1 MiB object cache twice.
- The provider's limits are the broker's defaults. If an operator lowers `maxReadBytesPerInvocation` or `maxHostCallsPerInvocation`, the host refuses first and the call fails as a host error, without the provider's message.
- Reading needs no bound on pack size: one 46.6 MB pack reads within the budget, as four 16 MiB packs do. Writing packs into the pool is bounded by the broker's `maxFileBytes` (16 MiB by default), so stage them with `git clone --bare URL app.git && git -C app.git repack -adq --max-pack-size=16m`.
- On dekopon's own history, the reads for each commit diff were:
  - 500 commit diffs ran with a median of 0.9 MB read in 101 calls;
  - the largest diff read 6.4 MB.

## Fetching

`git.fetch` brings a repository in from one origin, the owner's, over git's smart-HTTP protocol version 2, and checks revisions out into working trees in the workspace.

```json
{"repository":"repos/dekopon.git","command":"fetch","args":["origin","pull/1062/head"]}
```

`command` is `clone`, `fetch`, `checkout` or `worktree`; `repository` and `args` are as for `git.read`.

- **`clone [--depth N] [--bare] REPO DIR`**. REPO is `OWNER/REPO` or the origin's URL of it (`https://github.com/OWNER/REPO[.git]`). DIR is a new directory under the `-C` directory. A non-bare clone checks out the remote's `HEAD` into DIR, with the repository in `DIR/.git`.
- **`fetch [--depth N | --deepen N] [origin] REV...`**. REV is a full SHA or a ref such as `pull/1062/head`, `main` or `refs/tags/v1`. The repository's `remote.origin.url` must be on the origin.
- **`checkout REV [-- PATH...]`** in a working tree. With paths, only those files are checked out and `HEAD` is left alone, as native git does.
- **`worktree add [--no-checkout] PATH REV`** adds a working tree at PATH, relative to the `-C` directory and inside the workspace, with a detached `HEAD`. For part of a large tree, use `--no-checkout`, then `checkout REV -- PATH...` in it.

The repository and the trees these leave are native git's; their progress text is the provider's own and states the depth fetched, the objects and pack bytes received and the requests made.

### Contracts

- **`providerSettings.git.baseUrl`** is the one origin `git.fetch` reaches, by default `https://github.com`. It follows provider-gh's `baseUrl` rules: `http` or `https`, no userinfo, query or fragment, one trailing slash trimmed. No argument names a host: a REPO URL on another origin, or a repository whose `remote.origin.url` was changed to one, is refused before any request.
- **Requests.** A fetch by SHA makes two requests (the discovery `GET /OWNER/REPO.git/info/refs?service=git-upload-pack`, then `POST /OWNER/REPO.git/git-upload-pack` with `command=fetch`). A fetch by ref, and a clone, make three (the discovery, `ls-refs`, then `fetch`). No other path is requested, and `git-receive-pack` never is. A credential binding for `git.fetch` therefore needs `allowedPaths` of exactly those two paths per repository, `allowedMethods: [GET, POST]`, `allowQuery: true` and `maxInjections: 3`.
- **The credential** is the broker's, injected as `httpBasic` with username `x-access-token`. The guest never sees it. Nothing writes it to the workspace: `config` holds the plain origin URL, without userinfo.
- **Shallow by default.** `clone` and `fetch` fetch at depth 1 unless given `--depth N` or `--deepen N`. Reads over a shallow repository answer as native git does over the same repository: `log BASE..HEAD` prints what is present, and `diff A...B` fails with `no merge base`. The review diff is `diff BASE HEAD`.
- **Refs are kept.** A fetch by SHA keeps it as `refs/fetched/SHA`; `refs/heads/X` lands as `refs/remotes/origin/X`, `refs/tags/X` as itself, any other `refs/Y` as `refs/remotes/origin/Y`. Every ref is sent as a have on the next fetch, so the server sends only what is new. Refspecs with `:` or `+` are refused (129), and tags are not followed.
- **What the server sends is checked.** Ref names must be valid git ref names, `shallow` lines must be object ids, and the pack is verified end to end before anything is written; it is stored under its own checksum. A tree entry named `.`, `..`, `.git` or holding `/` or NUL is refused before the checkout writes anything.
- **Working trees** have no mode bits and no symlinks: an executable is a plain file, and a symlink is a file holding its target, as git writes it under `core.symlinks=false`. The config says so (`core.filemode=false`, `core.symlinks=false`), so native git reads them as clean. The index carries sizes but no timestamps, so native `git status` refreshes it once.
- **Local changes.** A checkout that would overwrite a modified tracked file, or an untracked one, is refused with native git's message, exit 1, and writes nothing. A full checkout is also refused when it would replace or remove a staged change, an index entry that differs from `HEAD`. Where the new revision leaves that path as `HEAD` has it, native git keeps the staged change; this provider refuses. A path-limited checkout replaces what it names, as native git's does. An unmerged index is refused for every checkout with native git's `error: you need to resolve your current index first`, exit 1, and so is a split index (`core.splitIndex`), which this provider doesn't read, exit 128; both write nothing. Submodules are not checked out: a submodule's path is an empty directory, and a checkout that would remove it or put a file there is refused the same way when anything else is there.

### Quota: refuse, never evict

Every write goes through the workspace's staged files, which reserve quota as they grow. A write that crosses a limit fails with exit 128 and names it: the workspace's `quota-limit` (`file-bytes`, `pool-bytes`, `pool-files`, `total-bytes` or `free-disk`), used, cap, requested and the path. Nothing is evicted.

- A fetch receives the whole pack before it writes anything. If its pack, index, `shallow` file or refs do not fit, the staged file is discarded, refs and `shallow` stay as they were, and no other file is touched.
- A checkout adds up the bytes and entries its tree needs and compares them with the workspace's `usage` before its first write. Each file it writes keeps its bytes and an entry until the call ends, beside the file it replaces, and the check counts that and the `HEAD` it moves afterwards. If they don't fit, it refuses up front, naming the limit and the shortfall. A file it would not remove, where its tree needs a directory, refuses it up front too.
- **A checkout's files appear when the call succeeds, and none do when it fails.** `clone`, `checkout` and `worktree add` commit each worktree file and then the index to the call; the broker publishes them when the call exits 0, the index last, and drops them otherwise. The old index stays until the new one is published. Removals happen at once. The git metadata a call reads back (pack, `.idx`, refs, `HEAD`, `config`, `shallow`, a worktree's `.git` file) is published as it is written.
- `clone` and `worktree add` build the git directory and the tree's directories in a new directory beside DIR, `DIR.incomplete`, rename it to DIR, and then commit the files and the index there. Whatever another writer puts at DIR before the rename is never overwritten or removed: the rename is refused and the call fails as native git does when DIR is not empty. A call that fails before the rename removes `DIR.incomplete` and a new worktree's entry under `worktrees/` whole. A call that fails after it removes only what it placed: the git directory and the tree's directories it renamed into DIR, and the files in the worktree's entry under `worktrees/`, deepest first, then DIR and that entry if nothing else is in them (DIR stays if it was an empty directory). A file is the call's only while its size, modification time and bytes are what the call placed; the call reads the bytes back to check. An entry it did not place stays, with every directory on the way to it, and the error says DIR was left with entries the call did not place. A file another writer puts in place of DIR or of that entry stays too, and the error says so. If a removal fails, the error says what was left. Until the call ends, DIR holds its git directory and no files.
- When a broker's per-invocation budget runs out, the call fails with the broker's own `storage-quota` rejection, and none of its committed files is published. If the write budget ran out, the provider still removes what it made, and DIR is as it was: absent, or the empty directory it was. If the calls or read budget ran out, it cannot (it reads each file it placed back before removing it), and what is left depends on where it ran out. Up to the rename, `DIR.incomplete` holds the git directory and the tree's directories, with no files and no index, and DIR is as it was; remove `DIR.incomplete` or leave it, and the next attempt builds in `DIR.incomplete-1`. After the rename, DIR holds the git directory with no files and no index, so git does not take it for a checkout; remove it before trying again.
- A re-checkout in an existing tree writes only the paths whose blob changed and removes the paths that left the tree. If it fails (another writer took the room), the tree holds the old files it kept, none of the new ones, and the old index and `HEAD`, so git shows the removed paths as deleted, and the provider's error says so. If the broker cannot publish at the end, it reports its storage error and the tree's files and index are left the same way, but a full checkout's `HEAD` was published when it was written and names the new revision.
- **Other writers.** One call at a time owns what it writes. Like native git, the provider takes no lock. After the rename and before the call ends, another writer can put a file at a path the checkout commits; when the call succeeds, the checkout replaces it. The same holds for `checkout REV` in an existing worktree: a file changed after the checkout checks it is replaced when the call succeeds, or removed if the new tree drops it. A failed call removes its own staging directory whole, and its cleanup removes entries it placed by path, so a file another writer swaps in at one of those paths during cleanup is removed with it. That cleanup also removes a file another writer put at a path the call placed when its bytes and its modification time, to the millisecond, match the call's own, and an empty directory put in place of one the call placed. These are known limits. A dekopon broker with the replaced-file warning logs `storage_fs_commit_replaced_newer`, with the path and the invocation, when a commit replaces a newer file.

### Limits

Two sets of limits apply. The broker's are set once for every capability of every provider: an operator cannot raise them for `git.fetch` alone. The provider's are its own and fixed.

| The broker's, for every capability | Default | Bounds |
|---|---|---|
| `storage.maxReadBytesPerInvocation` | 16 MiB | bytes one call reads from the workspace |
| `storage.maxWriteBytesPerInvocation` | 16 MiB | bytes one call writes |
| `storage.maxHostCallsPerInvocation` | 4,096 | workspace calls in one call |
| `hostLimits.maxHttpResponseBytes` | 4 MiB | one response, so one pack |
| `hostLimits.maxMemoryBytes` | 64 MiB | guest memory, which holds the pack while it is indexed |
| `storage.fs.perPool` `maxBytes`, `maxFiles`, `maxFileBytes` | 250 MiB, 100,000, 100 MiB | the pool |

| The provider's own, for `git.fetch` | Value |
|---|---|
| Bytes read, and bytes written, in one call | 262,144,000 |
| Workspace calls in one call | 400,000 |
| One object | 100 MiB |

- **At the broker's defaults** a clone or fetch of a pack under 4 MiB works, but a large project's tree does not check out. A review-sized tree (885 files, 21 MB) takes about 3,400 workspace calls and 21.5 MB of writes, past the 16 MiB write budget. The broker refuses the call with its own `storage-quota` rejection, which names only the class of failure, not the limit or the provider's message. Cleaning up needs more reads than the default budget has left, so DIR holds the git directory with no files and no index; remove it before trying again, as above.
- **To check out such trees**, raise the three per-invocation budgets, for example to the provider's 262,144,000 bytes and 400,000 calls, and `hostLimits.maxHttpResponseBytes` with the capability's `http.maxResponseBytes` above the largest pack. This raises them for every capability. `git.read` keeps its own 16 MiB and 4,096 calls (see [Limits](#limits)), so a read is bounded the same either way.
- **The pool's limits** are the ones the provider names when it refuses: limit, used, cap and requested, as in [Quota](#quota-refuse-never-evict).
- A broker below the provider's own limits refuses first. A provider limit refuses with exit 128 and names itself; a broker budget refuses as above.
- **Path names must be UTF-8**, because the workspace's file names are. A `clone`, `checkout` or `worktree add` whose tree holds a name that is not, even outside the paths a path-limited checkout names, is refused with exit 128, naming the path in git's quoting, before it writes anything. Native git would check it out.

### Differences from native git

- `fetch` takes the remote name `origin` or nothing; every other word is a REV. There are no other remotes and no refspecs.
- `clone` takes `--depth` and `--bare` only; `fetch` takes `--depth` and `--deepen`; `checkout` takes no options; `worktree` runs only `add`, with `--no-checkout`. Anything else exits 129.
- `checkout` of a branch name switches to it only when a local branch exists, and checks out that branch's commit even when a tag has the same name, as native git does; otherwise `HEAD` is detached at the revision. No branches are created.
- Packs are written as received, plus the delta bases a thin pack names, as `git index-pack --fix-thin` does; no objects are unpacked loose.

## Building and testing

```sh
../provider-workflows/build.sh                       # writes git-provider.wasm
DEKOPON_PROVIDER_COMPONENT=$PWD/git-provider.wasm cargo test --locked
DEKOPON_BROKERD=dekopon-brokerd python3 tests/verify_broker.py
```

`tests/verify_broker.py` needs `dekopon-brokerd` of the release `Cargo.toml` pins (0.128.0) and `git http-backend`. CI does not run it. It checks every capability through the broker against native git, with `git.fetch` cloning and fetching from `git http-backend` on loopback with a test credential bound as `httpBasic`. Its review section checks out a generated review-sized repository at the broker's default budgets, then with them raised, and prints the timings.

The tests compare the provider with native `git`, which must be on `PATH`. They use the committed fixture of dekopon PR #976 (`tests/fixtures/build-pr976.sh` rebuilds it) and small repositories built at test time. `tests/fetch.rs` serves its repositories with `git http-backend` on loopback.

`tests/verify_broker.py` runs the component through `dekopon-brokerd` with the fixture staged in a workspace pool. Two environment variables extend it:

- `GIT_PROVIDER_STAGE_REPO=path/to/clone.git` stages another repository.
- `GIT_PROVIDER_SWEEP=1` adds a sweep of 500 commit diffs.

`GIT_PROVIDER_SWEEP_REPO=path cargo test --test fixture -- --ignored` runs the same sweep natively and reports reads per call.
