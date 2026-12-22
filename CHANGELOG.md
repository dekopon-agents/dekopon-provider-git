# Changelog

## 0.1.1 - 2026-12-22

### Changed

- A failed `checkout` keeps the old index and `HEAD`. New files and the index appear only when the call succeeds, and a failed `clone` removes only what it placed.
- A full checkout that would replace or remove a staged change, or that meets an unmerged or split index, is refused before it writes anything.

### Fixed

- `checkout NAME` checks out the local branch when a tag has the same name.
- A path-limited checkout drops the index entries its paths displace.
- A checkout whose tree holds a path that is not UTF-8 is refused before it writes anything.
