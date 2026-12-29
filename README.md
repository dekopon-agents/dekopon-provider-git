# Dekopon git provider

`git` for Dekopon agents. It needs a broker that serves `dekopon:storage` 0.2.0, as `dekopon-brokerd` 0.128.0 does. The provider has two Low-risk, read-only typed capabilities and one Medium-risk write capability:

- **`git.read`** runs `git rev-parse`, `git log`, `git show`, `git diff` and `git status` on a repository or checkout in the conversation's workspace. It reads the pool only through `dekopon:storage/workspace` (`open`, `stat`, `list`, `read-at`) and never writes. The broker must grant it the workspace, read-only.
- **`git.hash`** runs `git hash-object --stdin`: it prints the blob id of piped stdin. It imports nothing beyond stdio and needs no storage grant.
- **`git.fetch`** runs `git clone`, `git fetch`, `git checkout` and `git worktree add`. It is the only capability that imports HTTP, and the only one that writes the workspace. See [Fetching](#fetching).

The agent types git as usual: `git -C repos/app.git diff main topic -- src/`. `-C PATH` (repeatable, each relative to the last) and `--git-dir PATH` name the repository's directory in the workspace. Without either, the repository is the workspace root. A leading `/` names the workspace root too, so `-C /repos/app.git` is `-C repos/app.git`, and `-C a -C /b` is `-C b`. `..` is refused: each `-C` and `--git-dir` value is checked before they are joined, and one that has it is a usage error (exit 2).

```json
{"repository":"repos/app.git","command":"diff","args":["main","topic","--","src/"]}
```

`command` is `rev-parse`, `log`, `show`, `diff` or `status`, and `args` are the command's arguments as git takes them, at most 256. `git.hash` takes `{}`.

## What runs

Except where noted below, stdout and exit status match native git under its default configuration. Reads ignore attributes and consult configuration only to check for an origin when suggesting a fetch.

- **`rev-parse REV...`** accepts:
  - revisions: refs, `HEAD`, `@`, full ids, unique abbreviations of at least 4 digits;
  - suffixes: `~N`, `^N`, `^{commit|tree|blob|tag|object}`, `^{}`;
  - `REV:PATH`, `A..B`, `^REV`, `REV^@`;
  - `--verify`, `--short[=N]`.
- **`log [OPTIONS] [REV | ^REV | A..B]... [-- PATH...]`** walks commits as git's default date-ordered walk does.
  - Formats: `--oneline`, `--pretty=`/`--format=` with `oneline`, `short`, `medium` (the default), `full`, `fuller`, or a `format:`/`tformat:` string.
  - `--date=short`, `iso` or `iso-strict` sets the style of every date it prints, `%ad` and `%cd` included.
  - Placeholders: `%H %h %T %t %P %p %an %ae %ad %at %ai %aI %as`, the same for the committer (`%c…`), `%s %b %B %n %% %xNN`.
  - Options: `-n N`, `-N`, `--max-count`, `--skip`, `--first-parent`, `--merges`, `--no-merges`, `--reverse`, `--abbrev-commit`.
  - `--decorate` prints the names of the branches and tags at each commit, and `grafted` where a shallow clone ends. `--all` starts from every ref and `HEAD`.
  - With `-- PATH...` it lists the commits that changed those paths, with git's default history simplification. A PATH is as for `diff`. The list stops where a file was moved to its name: `git show` of that commit names the old one.
  - On a shallow clone the oldest commit is listed for every path it holds, as native git does. When the walk reaches a commit where the clone was cut, one line on stderr says so and gives the command that brings older history: `git log: this clone stops here (1 commit). For older history: git -C repos/app.git fetch --deepen 200 origin SHA`. The count is of the commits walked, printed or not. Stdout and the exit status don't change.
- **`show [OPTIONS] [COMMIT | REV:PATH]...`** prints a commit's header, message and patch against its first parent, or against the empty tree for a root commit. `REV:PATH` prints a blob, or a tree's listing. Several objects are printed in order; without one, it shows `HEAD`. A merge prints no patch. OPTIONS are:
  - `--stat`, the size of the change per file; for a merge, against its first parent;
  - `-p` (`-u`, `--patch`), the patch, as without options; with `--stat` it prints both;
  - `-s` (`--no-patch`), only the header and message. It drops a `--stat` or `-p` before it, and one after it applies again;
  - `--oneline`, `--pretty=`/`--format=`, `--abbrev-commit` and `--date=`, as for `log`;
  - `--no-renames`.
- **`diff [FLAGS] BASE HEAD [-- PATH...]`**, also written `BASE..HEAD` or `^BASE HEAD`, compares the two revisions' trees. FLAGS are:
  - `--stat`, native git's summary as it prints it to a pipe, 80 columns wide;
  - `--name-only`, `--name-status`, `--numstat`;
  - `-p` (`-u`, `--patch`), the patch, which with `--stat` or `--numstat` prints below it;
  - `--check`, the whitespace errors and leftover conflict markers in the added lines, and nothing else. It exits 2 when there are any, with one line on stderr that native git doesn't print;
  - `-U<n>`/`--unified=<n>`, with a number (both print the patch), and `--full-index`;
  - `--no-renames`;
  - the no-ops `--no-ext-diff`, `--no-textconv`, `--no-color`.

  `diff` and `show` find renames as native git does by default: at 50% alike or more, and past 1,000 × 1,000 files left to compare only identical files and files whose name is unique on both sides. A path-limited `diff` sees only the paths it names, so a file moved from outside them reads as added. `--no-renames` prints a deletion and an addition.

  `-U0` trims the two files' common tail before diffing, as native git does at zero context, so hunk positions and `--numstat` counts match it there too.

  A PATH is a file or directory relative to the repository root. A directory selects everything under it, with or without its trailing `/`. A partial name (`crates/app` for `crates/app-server/`) selects nothing, and a pathspec that selects nothing prints nothing and exits 0. A part wholly in brackets is a name, never a pattern: `'app/[id]/page.tsx'` is that one file, as with `git --literal-pathspecs`, and `[[...slug]]` is a name too. A name only partly in brackets, such as `pages/[id].tsx`, is refused as a glob by these read commands. An empty PATH exits 128, as in native git. A path without `--` before it exits 128, as native git does in a bare repository ("ambiguous argument … Use '--' to separate paths from revisions").
- **`status [--short] [[--] PATH...]`** says what changed in a checkout made by `clone` or `worktree add`: the index against `HEAD`, the files against the index, and the files that aren't tracked. It writes nothing.
  - `--short` (`-s`, `--porcelain`) prints a line per file, such as ` M README.md`, ` D gone.txt` or `?? new/`, and nothing when nothing changed. Without it, native git's long form prints.
  - A directory that has no tracked file prints as the directory. An empty one doesn't print.
  - The workspace keeps no file times that the index could be compared with, so every tracked file whose size is right is read. `git status -- PATH` looks at a part; a PATH is as for `diff`.
  - The long form keeps native git's hints. `git add`, `commit` and `restore` don't run here; `git checkout -- FILE` undoes an edit.
- **`hash-object --stdin`** hashes piped stdin. A pipe that is there and empty gives the empty blob's id. With no pipe it is a usage error (exit 2). The shell hands no pipe to a command inside braces, a function or an `if`, so put `git` right after the pipe.

Exit statuses:

| Status | When |
|---|---|
| 0 | Success. |
| 75 | The server returned 429 or sent `Retry-After` with a refusal. The provider reports the wait if given and never retries. |
| 128 | Native git's fatal errors, with its messages; also the limits below. |
| 129 | A form this provider refuses, named in the message. |
| 2 | Usage errors from the command line, among them every git command this page doesn't name. Also `diff --check` that found something. |

## Documented differences from native git

Native git accepts each of these. This provider refuses it with exit 129 and a message naming the form:

- `--stat=WIDTH` and the other stat forms, among them `--shortstat` and `--compact-summary` (`--stat` is 80 columns wide, and `diff --numstat` gives exact per-file counts), and `log --stat`;
- glob pathspecs on read commands (`*`, `?`, `[`, `\`), except a folder or file name wholly in brackets, and pathspec magic (a leading `:`);
- every other diff option, among them `--color`, a `--no-pager` after the command word (also refused by `log` and `show`, as native git refuses it there), `-U` or `--unified` without a number, `-M`/`--find-renames` (renames are already found), `-z`, `--exit-code` and `--word-diff`;
- `diff` of two blobs (`diff REV:PATH REV:PATH`); use `diff BASE HEAD -- PATH`;
- `REV^@`, `REV^!` and `REV^-N` in `log`, `show` and `diff`, and `REV^!` and `REV^-N` in `rev-parse`. Name the revisions instead, as `BASE..HEAD`;
- `A...B` in `rev-parse` and `log`. `diff A...B` diffs the merge base against `B`, as native git does. With no merge base it exits 128. If the search reached a shallow boundary, it gives the fetch that deepens both histories. With several merge bases it is refused;
- three or more revisions to `diff`;
- a pathspec on `show`. Use `diff COMMIT~1 COMMIT -- PATH`;
- `show` of an annotated tag (use `show 'TAG^{commit}'`) or a range, and its other options, among them `--name-only` and `--numstat`. Use `diff --name-status COMMIT~1 COMMIT`;
- `rev-parse` options other than `--verify` and `--short`;
- `status` options other than the three above, among them `-b`, `-z`, `-u`, `--ignored` and `--porcelain=v2`;
- `--check` in `show`. Use `diff --check COMMIT~1 COMMIT`;
- `log` options other than those above, `--decorate=` with a value, `--date` styles other than the three, and the placeholders `%ar`, `%d`, `%C(…)`, `%G?` and the like.

Other differences:

- `show` of a merge prints the header and message, and with `--stat` the stat. When asked for a patch it suggests `git diff SHA^1 SHA` on stderr. Native git adds a combined diff where the merge differs from every parent.
- `show` of a shallow clone's oldest commit prints the header, the message and, without `-s`, a line like `This clone is shallow and does not hold this commit's parent, so there is no patch to show. Run git -C repos/app.git fetch --deepen 1 origin SHA, then show it again.` Native git prints the commit's whole tree as added.
- `log` that reaches the end of a shallow clone says so on stderr. Native git prints nothing there.
- A revision that leads past the end of a shallow clone, as `HEAD~1` does in a clone of one commit, is refused with the fetch that brings it: `fatal: This clone is shallow and does not hold the parent of commit SHA. Run git -C repos/app.git fetch --deepen 1 origin SHA, then try again.` Every command that takes a REV says so, `checkout` and `worktree add` too, with native git's exit 128. The number is the fewest commits that can be missing. Native git says `unknown revision`. For a range with a missing end, the advice follows Git's error for the whole range.
- `log --all` in a linked worktree does not start from another worktree's detached `HEAD`, as native git does.
- `log -- PATH` never follows a rename (`--follow`), and copies are never looked for.
- Past the rename limit native git also warns on stderr; this provider doesn't.
- `status` doesn't read `.gitignore`: ignored files show as untracked.
- `status` looks for no renames: a moved file shows as one deleted and one untracked.
- `status` doesn't look inside a submodule, and doesn't say how far a branch is ahead of its upstream. With `HEAD` detached it says `Not currently on any branch.`, as native git does without a reflog; the provider writes none.
- `status` takes no `--git-dir`: point `-C` at the checkout. An unmerged or split index is refused, as for `checkout`.
- `.gitattributes`, `.mailmap` and configuration are never read. Binary detection is git's default: a NUL in the first 8000 bytes.
- `diff` without two revisions fails as native git does outside a working tree (exit 128), inside one too. `status` names the files that changed.
- Reflog (`@{…}`), `:/text`, `^{/text}`, index (`:path`) and `describe` names do not resolve.
- The repository is bare, a non-bare clone's `.git`, or a working tree whose `.git` file points at its repository (`worktree add`), without alternates. Loose objects, several packs, packed refs and `shallow` are read.

## Limits

Each call reads the pool through range reads directed by the pack indexes. Every byte and call is counted. Native git has no such limits. A call that would cross one fails with exit 128, naming the limit, and writes nothing. The next call runs normally.

| Limit | Value |
|---|---|
| Bytes read from the workspace (the broker's default `maxReadBytesPerInvocation`) | 16 MiB; `status` 262,144,000 |
| Workspace calls (`maxHostCallsPerInvocation`) | 4,096; `status` 400,000 |
| Output | 8 MiB |
| One object | 8 MiB |
| Stdin to `git.hash` | 16 MiB |

How the budget is spent:

- Every call reads each `.idx` file whole, about 28 bytes per object. That is 660 KB for dekopon's 23,000 objects. A repository past roughly 500,000 objects spends the whole budget on its indexes.
- Pack entries are read by exact extent. Read-ahead grows only while reads run in sequence, as in a commit walk.
- Finding renames reads every added and deleted file, even for `--name-only`. A refusal there names `--no-renames`, which skips it.
- `--decorate` and `--all` read every ref and what it points at. Past a limit, leave `--decorate` out, or name the branches instead of `--all`.
- `status` reads every tracked file whose size is right, in three calls each, and lists each directory. Its limits are those of `git.fetch`, so it can read what a checkout wrote. A refusal there names `git status -- PATH`. At the broker's defaults the broker refuses first, past about 1,300 files or 16 MiB; name a part, or raise its limits as for [such checkouts](#limits-1).
- `log -- PATH` reads the trees on the way to PATH for each commit it walks. Past a limit, use `-n N` or a range.
- `--stat` or `--numstat` together with a patch reads each changed blob larger than the 1 MiB object cache twice.
- The provider's limits, but for `status`, are the broker's defaults. If an operator lowers `maxReadBytesPerInvocation` or `maxHostCallsPerInvocation`, the host refuses first and the call fails as a host error, without the provider's message.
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

- **`clone [--depth N] [--branch NAME | --revision REV] [--bare] REPO DIR`**. REPO is `OWNER/REPO` or its URL on the configured origin, with or without the `.git` suffix. DIR is a new directory under the `-C` directory. By default a non-bare clone checks out the remote's `HEAD` into DIR, with the repository in `DIR/.git`.
  - `--branch NAME` (or `-b NAME`) starts from that branch or tag instead. `HEAD` is on the branch, or detached at the tag's commit. A branch wins over a tag of the same name, and a NAME the remote doesn't have is refused with exit 128 and nothing written.
  - `--revision REV` fetches just the named ref or full 40-digit hexadecimal commit ID. It detaches `HEAD` at the commit and creates no branches, tracking refs or tags. For a pull request, use `git clone --depth 1 --revision=refs/pull/N/head OWNER/REPO DIR`. To compare with `main` later, run `git -C DIR fetch origin main` and `git -C DIR diff origin/main HEAD`.
- **`fetch [--depth N | --deepen N] [origin] REV...`**. REV is `HEAD`, a full SHA or a ref such as `pull/1062/head`, `main` or `refs/tags/v1`. `git fetch origin HEAD` updates the default branch under `origin/` and points `origin/HEAD` at it. The repository's `remote.origin.url` must be on the origin.
- **`checkout REV`** in a working tree checks out the whole revision and moves `HEAD`.
- **`checkout [REV] -- PATH...`** restores each named file from REV or, without REV, from the index as last staged. Quote the exact name, as in `git checkout -- 'pages/[id].tsx'`. An edited, emptied or deleted file is written again, and your edits to it are lost. Paths are relative to the repository root. `./FILE` names one file, a folder with or without a trailing `/` restores every tracked file under it, and `.` restores the whole tree. `HEAD` and files outside the selection are left alone. `Updated N files` counts only files written.
- **`worktree add [--no-checkout] PATH REV`** adds a working tree at PATH, relative to the `-C` directory and inside the workspace, with a detached `HEAD`. For part of a large tree, use `--no-checkout`, then `checkout REV -- PATH...` in it.

The repository and the trees these leave are native git's; their progress text is the provider's own and states the depth fetched, the objects and pack bytes received and the requests made.

### Contracts

- **`providerSettings.git.baseUrl`** is the one origin `git.fetch` reaches, by default `https://github.com`. It follows provider-gh's `baseUrl` rules: `http` or `https`, no userinfo, query or fragment, one trailing slash trimmed. No argument names a host: a REPO URL on another origin, or a repository whose `remote.origin.url` was changed to one, is refused before any request.
- **Requests.** A fetch or clone by full commit ID makes two requests (the discovery `GET /OWNER/REPO.git/info/refs?service=git-upload-pack`, then `POST /OWNER/REPO.git/git-upload-pack` with `command=fetch`). A fetch or clone by ref makes three (the discovery, `ls-refs`, then `fetch`). No other path is requested, and `git-receive-pack` never is. A credential binding for `git.fetch` therefore needs `allowedPaths` of exactly those two paths per repository, `allowedMethods: [GET, POST]`, `allowQuery: true` and `maxInjections: 3`.
- **The credential** is the broker's, injected as `httpBasic` with username `x-access-token`. The guest never sees it. Nothing writes it to the workspace: `config` holds the plain origin URL, without userinfo.
- **Shallow by default.** `clone` and `fetch` fetch at depth 1 unless given `--depth N` or `--deepen N`. `log BASE..HEAD` prints what is present. If `diff A...B` finds no merge base and reaches a cut commit, it suggests `git fetch --deepen 200 origin SHA_A SHA_B`. Repeat if needed. To compare the tips directly, use `git diff A B`.
- **Missing revisions.** Reads stay local. For a branch or tag the clone lacks, the error lists up to five branches and suggests a fetch if there is an origin. After `git -C app fetch origin feature`, use `git -C app diff main...origin/feature`. A missing full commit ID gets a fetch by ID, including in `SHA:PATH` and `SHA^1`. A parent may then need a deeper fetch. Without an origin, shallow history is still reported and no fetch is suggested.
- **Refs are kept.** A fetch by SHA keeps it as `refs/fetched/SHA`; `refs/heads/X` lands as `refs/remotes/origin/X`, `refs/tags/X` as itself, any other `refs/Y` as `refs/remotes/origin/Y`. Every ref is sent as a have on the next fetch, so the server sends only what is new. Refspecs with `:` or `+` are refused (129), and tags are not followed.
- **What the server sends is checked.** Ref names must be valid git ref names, `shallow` lines must be object ids, and the pack is verified end to end before anything is written; it is stored under its own checksum. A tree entry named `.`, `..`, `.git` or holding `/` or NUL is refused before the checkout writes anything.
- **Working trees** have no mode bits and no symlinks: an executable is a plain file, and a symlink is a file holding its target, as git writes it under `core.symlinks=false`. The config says so (`core.filemode=false`, `core.symlinks=false`), so native git reads them as clean. The index carries sizes but no timestamps, so native `git status` refreshes it once.
- **Local changes.** A checkout without paths that would overwrite a modified tracked file is refused with native git's message, exit 1, and writes nothing. So is any checkout that would overwrite an untracked file. A full checkout is also refused when it would replace or remove a staged change, an index entry that differs from `HEAD`. Where the new revision leaves that path as `HEAD` has it, native git keeps the staged change; this provider refuses. A checkout with paths replaces what it names, edited or staged, as native git's does. Where a directory or an untracked file stands in the place of a named file, it is refused; native git deletes them. An unmerged index is refused for every checkout with native git's `error: you need to resolve your current index first`, exit 1, and so is a split index (`core.splitIndex`), which this provider doesn't read, exit 128; both write nothing. Submodules are not checked out: a submodule's path is an empty directory, and a checkout that would remove it or put a file there is refused the same way when anything else is there.

### Quota: refuse, never evict

Every write goes through the workspace's staged files, which reserve quota as they grow. A write that crosses a limit fails with exit 128 and names it: the workspace's `quota-limit` (`file-bytes`, `pool-bytes`, `pool-files`, `total-bytes` or `free-disk`), used, cap, requested and the path. Nothing is evicted.

- A fetch receives the whole pack before it writes anything. If its pack, index, `shallow` file or refs do not fit, the staged file is discarded, refs and `shallow` stay as they were, and no other file is touched.
- A checkout adds up the bytes and entries its tree needs and compares them with the workspace's `usage` before it queues anything. Each file it writes, the index and `HEAD` keep their bytes and an entry until the call ends, beside what they replace, and what it removes frees nothing until then. If they don't fit, it refuses up front, naming the limit and the shortfall. A file it would not remove, where its tree needs a directory, refuses it up front too.
- When a broker's per-invocation budget runs out, the call fails with the broker's own `storage-quota` rejection.

### All or nothing

`clone`, `checkout` and `worktree add` queue their changes with the broker, which applies all of them when the call succeeds, or none. A call that fails, or that the broker kills (out of fuel or budget, or the broker itself stopped), leaves the workspace as it was. There is nothing to remove before trying again, and its quota comes back when the call ends, or when the broker next starts.

- **`clone` and `worktree add`** build in directories only the call sees: DIR, with any missing parents, and a new worktree's entry under `worktrees/`. Each appears whole. DIR must be missing or an empty directory when the call starts, and again when it lands.
- **`checkout REV`** replaces or removes a file only while it is the very file the checkout read, and writes a new file only where nothing is. The index and `HEAD` are held to the same condition. It writes only the paths whose blob changed; `checkout [REV] -- PATH...` also writes a named file that is missing or whose bytes differ. A directory it empties goes too, unless another writer has put something in it.

Like native git's work tree, the workspace has no lock against other writers. If one changes a path the call depends on, nobody's work is lost, but the queue has these limits:

- **One conflict fails the whole call, after the provider has finished.** The provider's text may already say `Checked out …`; the call's outcome is what counts. The broker answers `storage-io` with the path in the workspace and the reason: `changed`, `already-exists` or `not-empty`, for example `not-empty` and `/repo`. The provider cannot try again by itself. Look at what is at the path, then run the command again.
- **Two `worktree add` calls at once with one base name** both pick the same name under `worktrees/`, and the second to finish is refused. In a repository with no `worktrees` directory yet, the second of two first adds is refused even when the names differ, with `not-empty` on `worktrees`. In the same way, a clone that makes DIR's missing parent is refused if another writer makes that parent first and puts something in it. Run the command again.
- **A reader can see an existing work tree partly updated** while the broker applies a checkout. A new DIR appears in one step; a new worktree's DIR and its entry appear one after the other.
- **A broker that crashes while it applies a checkout can leave the work tree half updated.** Changes apply in path order, so `HEAD` and the index may already name the new revision; `git status` then shows the files that are still the old ones.
- **Each file a checkout replaces or removes stays open in the broker until the call ends.** A checkout that changes very many files can fail with an i/o error where the broker's open-file limit is low.

`worktree add` refuses a PATH that is, is under, or holds the new worktree's own entry under `worktrees/`.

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

- **At the broker's defaults** a clone or fetch of a pack under 4 MiB works, but a large project's tree does not check out. A `worktree add` of a review-sized tree (885 files, 21 MB) takes about 590 workspace calls, 23.7 MB of reads and 21.6 MB of writes, past the 16 MiB read and write budgets. A `clone` of it takes about 580 calls and 32.1 MB of writes, its 10.5 MB pack included. The broker refuses the call with its own `storage-quota` rejection, which names only the class of failure, not the limit or the provider's message, and nothing is left at DIR.
- **To check out such trees**, raise the three per-invocation budgets, for example to the provider's 262,144,000 bytes and 400,000 calls, and `hostLimits.maxHttpResponseBytes` with the capability's `http.maxResponseBytes` above the largest pack. This raises them for every capability. `git.read` keeps its own 16 MiB and 4,096 calls for every command but `status` (see [Limits](#limits)), so a read is bounded the same either way.
- **A checkout with paths** takes three workspace calls for each named file it leaves as it is, and reads the file: 2,449 calls for a directory of 800 files with two edited. At the broker's defaults, naming more than about 1,300 files, or 16 MiB of them, is refused with nothing written; name fewer.
- **The pool's limits** are the ones the provider names when it refuses: limit, used, cap and requested, as in [Quota](#quota-refuse-never-evict).
- A broker below the provider's own limits refuses first. A provider limit refuses with exit 128 and names itself; a broker budget refuses as above.
- **Path names must be UTF-8**, because the workspace's file names are. A `clone`, `checkout` or `worktree add` whose tree holds a name that is not, even outside the paths a path-limited checkout names, is refused with exit 128, naming the path in git's quoting, before it writes anything. Native git would check it out.

### Differences from native git

- `fetch` takes the remote name `origin` or nothing; every other word is a REV. There are no other remotes and no refspecs.
- `clone` takes `--depth`, `--branch`, `--revision` and `--bare` only; `fetch` takes `--depth` and `--deepen`; `checkout` takes no options, and needs the `--` before a PATH when no REV is given; `worktree` runs only `add`, with `--no-checkout`. Anything else exits 129.
- `checkout [REV] -- PATH...` treats `*`, `?`, `[` and `\` in a file or folder name literally, as with `git --literal-pathspecs checkout`. Native git by default can also restore `pages/i.tsx` and `pages/d.tsx` for `'pages/[id].tsx'`. This provider restores only `pages/[id].tsx`. If a pattern such as `'src/*.rs'` names nothing in the selected tree or index, the entire command is refused before any file is written.
- `checkout` of a branch name switches to it only when a local branch exists, and checks out that branch's commit even when a tag has the same name, as native git does; otherwise `HEAD` is detached at the revision. No branches are created.
- Packs are written as received, plus the delta bases a thin pack names, as `git index-pack --fix-thin` does; no objects are unpacked loose.

## Building and testing

```sh
../provider-workflows/build.sh                       # writes git-provider.wasm
DEKOPON_PROVIDER_COMPONENT=$PWD/git-provider.wasm cargo test --locked
DEKOPON_BROKERD=dekopon-brokerd python3 tests/verify_broker.py
```

`tests/verify_broker.py` needs `dekopon-brokerd` of the release `Cargo.toml` pins (0.128.0) and `git http-backend`. CI does not run it. It checks every capability through the broker against native git, with `git.fetch` cloning and fetching from `git http-backend` on loopback with a test credential bound as `httpBasic`. Its review section checks out a generated review-sized repository at the broker's default budgets, then with them raised, and prints the timings. It then ends clones early (out of fuel, at a budget, and with the broker killed) and checks that nothing is left and the next clone succeeds.

The tests compare the provider with native `git`, which must be on `PATH`. They use the committed fixture of dekopon PR #976 (`tests/fixtures/build-pr976.sh` rebuilds it) and small repositories built at test time. `tests/fetch.rs` serves its repositories with `git http-backend` on loopback, and runs `git.fetch` on the broker's own workspace pools (`dekopon-storage-host`).

`tests/verify_broker.py` runs the component through `dekopon-brokerd` with the fixture staged in a workspace pool. Two environment variables extend it:

- `GIT_PROVIDER_STAGE_REPO=path/to/clone.git` stages another repository.
- `GIT_PROVIDER_SWEEP=1` adds a sweep of 500 commit diffs.

`GIT_PROVIDER_SWEEP_REPO=path cargo test --test fixture -- --ignored` runs the same sweep natively and reports reads per call.
