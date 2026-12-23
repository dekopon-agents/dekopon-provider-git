# Changelog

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
