#!/usr/bin/env bash
# Rebuilds the PR #976 fixture from a dekopon clone holding a38545633e (refs/pr/976).
# The fixture is the 60 newest commits reachable from the head (the oldest made shallow),
# the trees on the 12 changed paths and their 24 blobs in two packs, one blob and an
# annotated tag loose, and the refs.
set -euo pipefail
src=$1
out=$(cd "$(dirname "$0")" && pwd)
base=62e4b0bc0d29f132db46e0b7d321be300f64c99f
head=a38545633ed74ca37edddab8dac8ff13eca7d93a
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
g() { git -C "$src" "$@"; }

g rev-list -n 60 --date-order "$head" >"$work/commits"
: >"$work/shallow"
while read -r c; do
  for p in $(g rev-parse "$c^@"); do
    grep -qx "$p" "$work/commits" || { echo "$c" >>"$work/shallow"; break; }
  done
done <"$work/commits"

: >"$work/trees"
g diff --name-only "$base" "$head" >"$work/paths"
loose_path=$(sed -n 1p "$work/paths")
for rev in "$base" "$head"; do
  g rev-parse "$rev^{tree}" >>"$work/trees"
  while read -r f; do
    d=$f
    while [ "$d" != "${d%/*}" ]; do
      d=${d%/*}
      g rev-parse "$rev:$d" >>"$work/trees"
    done
    [ "$f" = "$loose_path" ] && [ "$rev" = "$head" ] && continue
    g rev-parse "$rev:$f" >>"$work/trees"
  done <"$work/paths"
done
sort -u "$work/trees" -o "$work/trees"

rm -f "$out"/pr976-pack-* "$out"/pr976-loose-*
git init -q --bare "$work/r.git"
for set in commits trees; do
  sha=$(g pack-objects -q "$work/p" <"$work/$set")
  cp "$work/p-$sha.pack" "$out/pr976-pack-$sha.pack"
  cp "$work/p-$sha.idx" "$out/pr976-pack-$sha.idx"
  cp "$work/p-$sha.pack" "$work/p-$sha.idx" "$work/r.git/objects/pack/"
done
blob=$(g cat-file blob "$head:$loose_path" | git -C "$work/r.git" hash-object -w --stdin)
tag=$(printf 'object %s\ntype commit\ntag v0.0.976-base\ntagger Fixture <fixture@example.com> 1795132000 -0500\n\nThe base of PR #976.\n' "$base" |
  git -C "$work/r.git" mktag)
for id in "$blob" "$tag"; do
  cp "$work/r.git/objects/${id:0:2}/${id:2}" "$out/pr976-loose-$id"
done
cp "$work/shallow" "$out/pr976.shallow"
{
  echo "# pack-refs with: peeled fully-peeled sorted "
  echo "$head refs/pr/976"
  echo "$base refs/tags/base"
  echo "$tag refs/tags/v0.0.976-base"
  echo "^$base"
} >"$out/pr976.packed-refs"
