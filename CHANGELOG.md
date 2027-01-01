# Changelog

## 0.21.0 - 2027-01-01

- List tracked paths with git ls-files and git ls-tree (#37)

## 0.20.0 - 2026-12-30

- Run the offline broker’s git show checks on a complete two-commit history (#36)

## 0.19.0 - 2026-12-30

- Clarify when a Git checkout can erase shared edits (#35)

## 0.18.0 - 2026-12-29

- List changed files in git log and filter git show by path (#34)

## 0.17.0 - 2026-12-29

- Offer detached HEAD when fetching after a revision clone (#33)

## 0.16.0 - 2026-12-29

- Report checkout details in rev-parse and support %D and %d in log (#32)

## 0.15.0 - 2026-12-29

- Show how to restrict Git fetch credentials to one repository (#31)

## 0.14.0 - 2026-12-29

- Support git clone --filter=blob:limit=N and preserve filtered checkouts (#30)

## 0.13.0 - 2026-12-29

- Support git clone --revision for a ref or full commit ID (#29)

## 0.12.0 - 2026-12-29

- fix: let large clones finish checking out their files (#28)

## 0.11.0 - 2026-12-29

- Explain how to fetch missing Git revisions in paths, suffixes and ranges (#27)

## 0.10.0 - 2026-12-28

- Keep Git tree traversal and command helpers working under strict panic checks (#26)

## 0.9.0 - 2026-12-27

- fix: keep -C in shallow clone fetch advice (#25)

## 0.8.0 - 2026-12-27

- feat: restore files and folders by exact name in git checkout (#24)

## 0.7.0 - 2026-12-26

### Added

- `git diff`, `log`, `status` and `checkout` take a path with a part wholly in brackets, such as `'app/[id]/page.tsx'` or `'[[...slug]]'`, as a name. Before, it was refused as a glob. Other globs still are.

## 0.6.0 - 2026-12-26

### Changed

- A revision that leads past the end of a shallow clone, such as `HEAD~1` in a clone of one commit, is refused with the `git fetch --deepen` command that brings it. Before, it was an "unknown revision". The exit status is still 128.

## 0.5.0 - 2026-12-25

### Added

- `git status` and `git status --short` (`-s`, `--porcelain`) say which files of a checkout were edited, deleted, staged or never tracked, as native git does, under the `git.read` grant. `.gitignore` isn't read.
- `git diff --check BASE HEAD` prints whitespace errors and conflict markers in the added lines, and exits 2 when there are any.
- A leading `/` in `-C` and `--git-dir` names the workspace root, for every command. Before, it was refused.

## 0.4.0 - 2026-12-25

- perf: a clone or fetch inflates and hashes each whole object once (#19)
- Release from main, without a pull request (#20)

### Added

- `git log`, with or without `-- PATH`, says on stderr when it reaches the end of a shallow clone, with the `git fetch --deepen` command that brings older history. Stdout and the exit status are unchanged.

## 0.3.0 - 2026-12-25

### Added

- `git show COMMIT` prints a commit's header, message and patch. On a shallow clone's oldest commit it names the `git fetch --deepen` that brings the patch.
- `git log [RANGE] -- PATH...` lists the commits that changed the paths.
- `git diff --stat` and `git show --stat` print native git's summary, 80 columns wide. `--stat=WIDTH` and the other stat forms are still refused.
- `git show` takes `-s`, `--oneline`, `--format=` and `--date=`, and `git show` and `git diff` take `-p`.
- `git log` takes `--decorate`, `--all`, and `--date=short`, `iso` or `iso-strict`.
- `git checkout -- PATH...` brings files back as they were last staged. `.` and `./FILE` work as a PATH.
- `git clone --branch NAME`, or `-b NAME`, clones that branch or tag in the same three requests. A NAME the remote doesn't have is refused with native git's message, exit 128, and nothing is written.

### Changed

- `git hash-object --stdin` with nothing piped in is a usage error, exit 2. Before, it printed the empty blob's id. An empty pipe still does.
- `-C`, `--git-dir` and `--no-pager` come before the command word, as in native git. Before, one right after it was taken too.
- `git diff` finds renames, as native git does by default. `--no-renames` prints a deletion and an addition, as before.
- `clone`, `worktree add` and `checkout` apply whole when the call succeeds, or not at all. A new clone or worktree is built out of sight and appears whole; `DIR.incomplete` is gone.
- A checkout is refused, with the path named, when another writer changes a file, the index or `HEAD` that it read, and `clone` and `worktree add` when something appears at DIR. Before, a checkout replaced such a file.
- Of two `worktree add` calls at once with the same base name, the second to finish is refused. Before, it took the next name.
- `worktree add` refuses a path that overlaps the new worktree's own entry under `worktrees/`, with a message that says so.
- A large checkout makes far fewer workspace calls: about 590 for an 885-file tree, from about 3,400.

### Fixed

- `git checkout REV -- PATH...` writes a named file that was edited or deleted. Before, it compared only the index, printed `Updated 0 files` and left the edit, or refused it as a local change.
- `git log -- PATH` keeps its `--` when nothing comes before it.
- A clone or `worktree add` that fails or is killed part-way leaves nothing in the workspace, and its quota comes back.

## 0.2.0 - 2026-12-23

### Changed

- The provider needs a broker that serves `dekopon:storage` 0.2.0, as `dekopon-brokerd` 0.128.0 does. An older broker refuses to load it. Commands, output and grants are unchanged.

## 0.1.1 - 2026-12-22

### Changed

- A failed `checkout` keeps the old index and `HEAD`. New files and the index appear only when the call succeeds, and a failed `clone` removes only what it placed.
- A full checkout that would replace or remove a staged change, or that meets an unmerged or split index, is refused before it writes anything.

### Fixed

- `checkout NAME` checks out the local branch when a tag has the same name.
- A path-limited checkout drops the index entries its paths displace.
- A checkout whose tree holds a path that is not UTF-8 is refused before it writes anything.
