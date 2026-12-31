#!/usr/bin/env bash
# Pushes the cask and formula that tools/homebrew-tap.sh wrote to the tap
# repository ejb1123/homebrew-teleport (the release workflow, after the
# GitHub Release exists):
#
#   TAP_DEPLOY_KEY=<private key> tools/homebrew-tap-publish.sh VERSION OUTDIR
#
# TAP_DEPLOY_KEY is a deploy key of the tap with write access (repository
# secret HOMEBREW_TAP_DEPLOY_KEY, docs/distribution.md). Without it, and for
# a pre-release, nothing is pushed. TAP_DRY_RUN=1 stops before the push.
set -euo pipefail
[ $# -eq 2 ] || { sed -n '2,10p' "$0" >&2; exit 2; }
version=${1#v} out=$(cd "$2" && pwd)
tap=${TAP_REPOSITORY:-git@github.com:ejb1123/homebrew-teleport.git}

case "$version" in
*-*)
  echo "pre-release $version: the tap keeps the latest release"
  exit 0
  ;;
esac
if [ -z "${TAP_DEPLOY_KEY-}" ]; then
  echo "::warning::HOMEBREW_TAP_DEPLOY_KEY is not set: update the tap by hand from the homebrew-tap-update artifact"
  exit 0
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
(umask 077 && printf '%s\n' "$TAP_DEPLOY_KEY" >"$work/key")
# GitHub's published Ed25519 host key (https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/githubs-ssh-key-fingerprints).
echo "github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl" >"$work/known_hosts"
export GIT_SSH_COMMAND="ssh -i $work/key -o IdentitiesOnly=yes -o IdentityAgent=none -o UserKnownHostsFile=$work/known_hosts -o StrictHostKeyChecking=yes"

git clone --quiet --depth 1 "$tap" "$work/tap"
for kind in Casks Formula; do
  [ -d "$out/$kind" ] || continue
  mkdir -p "$work/tap/$kind"
  cp "$out/$kind"/*.rb "$work/tap/$kind/"
done
cd "$work/tap"
git add Casks Formula
if git diff --cached --quiet; then
  echo "the tap already has $version"
  exit 0
fi
git diff --cached --stat
git -c user.name="github-actions[bot]" \
  -c user.email="41898282+github-actions[bot]@users.noreply.github.com" \
  commit --quiet -m "teleport-desktop $version"
if [ -n "${TAP_DRY_RUN-}" ]; then
  echo "dry run: not pushed"
  exit 0
fi
git push --quiet origin HEAD
echo "tap updated to $version"
