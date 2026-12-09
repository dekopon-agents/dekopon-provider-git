# Dekopon git provider

Read-only `git` for Dekopon agents. The provider has two Low-risk, read-only typed capabilities:

- **`git.read`** runs `git rev-parse`, `git log`, `git show REV:PATH` and `git diff` on a bare repository in the conversation's workspace. It reads the pool only through `dekopon:storage/workspace` (`open`, `stat`, `list`, `read-at`) and never writes. The broker must grant it the workspace, read-only.
- **`git.hash`** runs `git hash-object --stdin`: it prints the blob id of piped stdin. It imports nothing beyond stdio and needs no storage grant.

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
- **`log [OPTIONS] [REV | ^REV | A..B]...`** walks commits as git's default date-ordered walk does.
  - Formats: `--oneline`, `--pretty=`/`--format=` with `oneline`, `short`, `medium` (the default), `full`, `fuller`, or a `format:`/`tformat:` string.
  - Placeholders: `%H %h %T %t %P %p %an %ae %ad %at %ai %aI %as`, the same for the committer (`%c…`), `%s %b %B %n %% %xNN`.
  - Options: `-n N`, `-N`, `--max-count`, `--skip`, `--first-parent`, `--merges`, `--no-merges`, `--reverse`, `--abbrev-commit`.
- **`show REV:PATH...`** prints blobs, and tree listings for trees. Several objects are printed in order.
- **`diff [FLAGS] BASE HEAD [-- PATH...]`**, also written `BASE..HEAD` or `^BASE HEAD`, compares the two revisions' trees. FLAGS are:
  - `--name-only`, `--name-status`, `--numstat`;
  - `-U<n>`/`--unified=<n>`, with a number (both print the patch), and `--full-index`;
  - the no-ops `--no-ext-diff`, `--no-textconv`, `--no-color`, `--no-renames`.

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
- every other diff option, among them `-p`, `-u`, `--patch`, `--color`, a `--no-pager` after the command word (also refused by `log` and `show`, as native git refuses it there), `-U` or `--unified` without a number, `-M`/`--find-renames`, `-z`, `--exit-code` and `--word-diff`;
- `diff` of two blobs (`diff REV:PATH REV:PATH`); use `diff BASE HEAD -- PATH`;
- `REV^@`, `REV^!` and `REV^-N` in `log`, `show` and `diff`, and `REV^!` and `REV^-N` in `rev-parse`. Name the revisions instead, as `BASE..HEAD`;
- `A...B` in `rev-parse`, `diff` and `log`;
- three or more revisions to `diff`;
- a pathspec on `log` or `show`;
- `show` of a commit or tag (`show REV`). Use `show REV:PATH`, or `diff BASE HEAD -- PATH` for a commit's changes;
- `rev-parse` options other than `--verify` and `--short`;
- `log` options other than those above, `--date`, and the placeholders `%ar`, `%d`, `%C(…)`, `%G?` and the like.

Other differences:

- Rename detection never runs. Native `git diff` detects renames by default, so the output is native git's under `--no-renames`.
- `.gitattributes`, `.mailmap` and configuration are never read. Binary detection is git's default: a NUL in the first 8000 bytes.
- Reflog (`@{…}`), `:/text`, `^{/text}`, index (`:path`) and `describe` names do not resolve.
- The repository must be bare, without alternates. Loose objects, several packs, packed refs and `shallow` are read.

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
- `--numstat` together with a patch reads each changed blob larger than the 1 MiB object cache twice.
- The provider's limits are the broker's defaults. If an operator lowers `maxReadBytesPerInvocation` or `maxHostCallsPerInvocation`, the host refuses first and the call fails as a host error, without the provider's message.
- Reading needs no bound on pack size: one 46.6 MB pack reads within the budget, as four 16 MiB packs do. Writing packs into the pool is bounded by the broker's `maxFileBytes` (16 MiB by default), so stage them with `git clone --bare URL app.git && git -C app.git repack -adq --max-pack-size=16m`.
- On dekopon's own history, the reads for each commit diff were:
  - 500 commit diffs ran with a median of 0.9 MB read in 101 calls;
  - the largest diff read 6.4 MB.

## Building and testing

```sh
../provider-workflows/build.sh                       # writes git-provider.wasm
DEKOPON_PROVIDER_COMPONENT=$PWD/git-provider.wasm cargo test --locked
DEKOPON_BROKERD=dekopon-brokerd python3 tests/verify_broker.py
```

The tests compare the provider with native `git`, which must be on `PATH`. They use the committed fixture of dekopon PR #976 (`tests/fixtures/build-pr976.sh` rebuilds it) and small repositories built at test time.

`tests/verify_broker.py` runs the component through `dekopon-brokerd` with the fixture staged in a workspace pool. Two environment variables extend it:

- `GIT_PROVIDER_STAGE_REPO=path/to/clone.git` stages another repository.
- `GIT_PROVIDER_SWEEP=1` adds a sweep of 500 commit diffs.

`GIT_PROVIDER_SWEEP_REPO=path cargo test --test fixture -- --ignored` runs the same sweep natively and reports reads per call.
