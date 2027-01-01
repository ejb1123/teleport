#!/usr/bin/env bash
# Usage: collect.sh DIR
# Replaces DIR with a file:// binary cache of the valid store paths that did
# not come from cache.nixos.org (no signature of its key): what this job
# built, or substituted from the previous DIR. Derivations (.drv) are left
# out; evaluation recreates them.
set -euo pipefail
dir=$1
work=$(mktemp -d)
nix path-info --all --json > "$work/info.json"
jq -r '
  (if type == "array" then map({key: .path, value: .}) else to_entries end)[]
  | select(.key | endswith(".drv") | not)
  | select(any(.value.signatures[]?; startswith("cache.nixos.org-1:")) | not)
  | .key' "$work/info.json" | sort > "$work/own"
# A binary cache only takes a path whose references it has. For those from
# cache.nixos.org, its .narinfo is enough: the NAR stays there, and Nix asks
# cache.nixos.org first (this cache has the lower priority, see
# .github/actions/nix), so these entries are never used to substitute.
jq -r --rawfile own "$work/own" '
  ($own | split("\n") | map({key: ., value: true}) | from_entries) as $mine
  | (if type == "array" then map({key: .path, value: .}) else to_entries end)[]
  | select($mine[.key]) | .value.references[]?' "$work/info.json" |
  sed 's|^\([^/]\)|/nix/store/\1|' | sort -u | comm -23 - "$work/own" > "$work/upstream"
echo "$(jq length "$work/info.json") store paths, $(wc -l < "$work/own") not from cache.nixos.org"
rm -rf "$dir"
mkdir -p "$dir"
printf 'StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 50\n' > "$dir/nix-cache-info"
sed 's|^/nix/store/\([a-z0-9]*\)-.*|\1|' "$work/upstream" |
  xargs -P 32 -I{} curl -fsS -o "$dir/{}.narinfo" "https://cache.nixos.org/{}.narinfo"
xargs nix copy --no-recursive --to "file://$dir?compression=none" < "$work/own"
du -sh "$dir"
