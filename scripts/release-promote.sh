#!/usr/bin/env bash
# Publishes the exact bytes a passing release gate tested, and nothing else.
#   scripts/release-promote.sh <receipt.json>     (from scripts/release-gate.sh; dist/ beside it holds the bytes)
# Refuses unless the receipt passed on all three OSes, every file in dist/ matches the receipt's sha256, the version is
# not on npm, no stray tag $tag exists, and the public commit it tags ($PUBLIC_REF, default main) has the receipt's tree.
# A re-run after a failed npm publish resumes only if the existing release is exactly what step 1 makes. Then:
#   1. creates GitHub release v<version> on the public repo with the six archives and a SHA256SUMS.txt cut from the
#      receipt, downloads the assets back and checks them against the receipt;
#   2. `npm publish`es the gate's .tgz and checks the registry's integrity against those bytes.
# Needs gh signed in with write access to the public repo, and an npm login that may publish computah-driver.
set -euo pipefail
receipt=$(cd "$(dirname "${1:?usage: release-promote.sh <receipt.json>}")" && pwd)/$(basename "$1")
dist=$(dirname "$receipt")/dist
repo=${PUBLIC_REPO:-kaanarici/computah}
ref=${PUBLIC_REF:-main}
die() { echo "release-promote: $*" >&2; exit 1; }

jq -e '.pass == true and .published == false and .version_unpublished == true and
  ([.os[] | .pass] | length == 3 and all)' "$receipt" >/dev/null || die "the receipt did not pass on all three OSes"
version=$(jq -r '.package | sub("^computah-driver@"; "")' "$receipt")
tree=$(jq -r .tree "$receipt")
tag=v$version
tgz=computah-driver-$version.tgz
archives=(computah-darwin-arm64.tar.gz computah-darwin-x64.tar.gz computah-linux-x64.tar.gz computah-linux-arm64.tar.gz
  computah-win32-x64.zip computah-win32-arm64.zip)

check_digests() { # check_digests <dir> <file>...: each file's sha256 equals the receipt's
  local dir=$1 f want got
  for f in "${@:2}"; do
    want=$(jq -r --arg f "$f" '.sha256[$f] // empty' "$receipt")
    got=$(shasum -a 256 "$dir/$f" 2>/dev/null | cut -d' ' -f1)
    [ -n "$want" ] && [ "$want" = "$got" ] || die "$f: sha256 ${got:-missing} is not the receipt's ${want:-(none)}"
  done
}
check_digests "$dist" "${archives[@]}" "$tgz"

published=$(npm view computah-driver versions --json 2>/dev/null) || die "can't ask npm which versions exist"
jq -e --arg v "$version" '[.] | flatten | index($v) | not' <<<"$published" >/dev/null || die "computah-driver@$version is already on npm"
existing=; gh release view "$tag" -R "$repo" >/dev/null 2>&1 && existing=1 # a re-run after a failed npm publish resumes
tag_commit=$(gh api "repos/$repo/git/matching-refs/tags/$tag" | jq -r --arg ref "refs/tags/$tag" '.[] | select(.ref == $ref) | .object.sha') || die "cannot check tag $tag"
[ -n "$existing" ] || [ -z "$tag_commit" ] || die "$repo has tag $tag but no release; delete the tag or release it by hand"
commit=$(gh api "repos/$repo/commits/$ref" --jq .sha)
[ "$(gh api "repos/$repo/git/commits/$commit" --jq .tree.sha)" = "$tree" ] ||
  die "$repo $ref ($commit) does not have the tested tree $tree; push the snapshot first"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for f in "${archives[@]}"; do cp "$dist/$f" "$work/"; done
(cd "$work" && for f in "${archives[@]}"; do printf '%s  %s\n' "$(jq -r --arg f "$f" '.sha256[$f]' "$receipt")" "$f"; done) >"$work/SHA256SUMS.txt"
(cd "$work" && shasum -a 256 -c SHA256SUMS.txt >/dev/null) || die "SHA256SUMS.txt does not match the files"

echo "release-promote: $repo $tag at $commit (tree ${tree:0:12})" >&2
[ -n "$existing" ] || gh release create "$tag" -R "$repo" --target "$commit" --title "$tag" --prerelease --generate-notes \
  "${archives[@]/#/$work/}" "$work/SHA256SUMS.txt"
if [ -n "$existing" ]; then # resume: the release must be exactly the one step 1 makes
  [ "$tag_commit" = "$commit" ] || die "release $tag is tagged at ${tag_commit:-nothing}, not $commit"
  [ "$(gh release view "$tag" -R "$repo" --json isDraft --jq .isDraft)" = false ] || die "release $tag is a draft"
  want_assets=$(printf '%s\n' "${archives[@]}" SHA256SUMS.txt | sort)
  [ "$(gh release view "$tag" -R "$repo" --json assets --jq '.assets[].name' | sort)" = "$want_assets" ] ||
    die "release $tag has assets other than the six archives and SHA256SUMS.txt"
fi
mkdir "$work/back"
gh release download "$tag" -R "$repo" -D "$work/back"
cmp -s "$work/back/SHA256SUMS.txt" "$work/SHA256SUMS.txt" || die "release $tag SHA256SUMS.txt is not the receipt's"
check_digests "$work/back" "${archives[@]}"

echo "release-promote: npm publish $tgz" >&2
npm publish "$dist/$tgz" --access public
want=sha512-$(openssl dgst -sha512 -binary "$dist/$tgz" | base64 | tr -d '\n')
for _ in $(seq 1 30); do
  got=$(npm view "computah-driver@$version" dist.integrity 2>/dev/null || true)
  [ -n "$got" ] && break
  sleep 10
done
[ "$got" = "$want" ] || die "npm has computah-driver@$version with integrity ${got:-none}, not the gate's $want"
echo "release-promote: published $tag and computah-driver@$version from the gate's bytes" >&2
