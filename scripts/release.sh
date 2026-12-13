#!/usr/bin/env bash
# Release coquille: bump the workspace's version, commit, tag, push.
#
#   scripts/release.sh major|minor|patch
#
# The version is Cargo.toml's [workspace.package] one (the crates inherit it), and Cargo.lock's
# entry for it. The tag (vX.Y.Z) is what starts .github/workflows/release.yml (cargo-dist), which
# builds and publishes the release. Run from main, clean and up to date with origin.

set -euo pipefail

usage() {
    echo "usage: $0 major|minor|patch" >&2
    exit 2
}
die() {
    echo "release: $*" >&2
    exit 1
}

[ $# -eq 1 ] || usage
part=$1
case $part in major | minor | patch) ;; *) usage ;; esac

cd "$(dirname "$0")/.."

# ── Where we are: main, clean, the same as origin/main ──
branch=$(git symbolic-ref --short -q HEAD || true)
[ "$branch" = main ] || die "not on main (on ${branch:-a detached HEAD})"
[ -z "$(git status --porcelain)" ] || die "the working tree has changes: commit or stash them first"
git fetch -q origin main --tags
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || die "main is not the same as origin/main: pull or push first"

# ── The new version ──
current=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)
[[ $current =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]] || die "can't read the version in Cargo.toml (got '$current')"
major=${BASH_REMATCH[1]} minor=${BASH_REMATCH[2]} patch=${BASH_REMATCH[3]}
case $part in
    major) next="$((major + 1)).0.0" ;;
    minor) next="$major.$((minor + 1)).0" ;;
    patch) next="$major.$minor.$((patch + 1))" ;;
esac
tag="v$next"
git rev-parse -q --verify "refs/tags/$tag" >/dev/null && die "the tag $tag exists already"

echo "coquille: $current -> $next"
echo "This commits the bump on main, tags it $tag, and pushes both to origin (which publishes the release)."
read -r -p "Go ahead? [y/N] " answer
case $answer in y | Y | yes) ;; *) die "cancelled" ;; esac

# ── Bump, commit, tag, push ──
sed -i.bak '/^\[workspace\.package\]/,/^\[/s/^version = ".*"/version = "'"$next"'"/' Cargo.toml
rm Cargo.toml.bak
grep -q "^version = \"$next\"" Cargo.toml || die "Cargo.toml: the version wasn't changed"
# (Cargo.lock: the workspace's own packages, nothing else.)
cargo update --workspace --offline -q

git add Cargo.toml Cargo.lock
git commit -q -m "Release $tag"
git tag -a "$tag" -m "coquille $next"
# (Both or neither.)
git push --atomic origin main "$tag"

echo "Released $tag: https://github.com/buche-term/coquille/actions"
