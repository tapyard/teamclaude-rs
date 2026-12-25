#!/usr/bin/env bash
# Build a public slice of a commit for the GitHub repository.
#
#   scripts/publish-slice.sh <commit> <tag> [--push]
#
# The slice is <commit>'s tree without the internal files listed below, as one commit whose parent is github/main, or with no
# parent while the public repository is still empty. It is checked (version, links, secret scan) and kept as refs/slices/<tag>
# for inspection. Only --push creates the tag <tag> and pushes it and main to the `github` remote; no other remote is touched
# and nothing is ever forced.
#
# A commit on github/main that is not a release (a pull request merged there, say) is refused: the slice would silently undo it.
# Bring the change into this repository first, then set SLICE_OVER_FOREIGN=1.
#
# GITLEAKS names another gitleaks program. If the commit has .gitleaks-private.toml (the owner's own names, which the public
# configuration cannot list without publishing them), the slice is scanned with it too.
set -euo pipefail

remote=github

# What stays in the private repository. Git pathspecs.
internal=(
    AGENTS.md
    CLAUDE.md
    .claude
    .gitleaks-private.toml
    .gitleaksignore
    docs/brief.md
    'docs/parity*'
    docs/porting.md
    docs/rename.md
    docs/pending
    scripts/parity.mjs
    tmp
)
# Their names, to point out what still mentions them.
internal_names='AGENTS\.md|CLAUDE\.md|docs/brief\.md|brief\.md|porting\.md|docs/rename\.md|parity\.(md|json|mjs)|parity-(exceptions|runs)|docs/pending'

usage() {
    cat >&2 <<'EOF'
usage: scripts/publish-slice.sh <commit> <tag> [--push]

Builds a commit from <commit>'s tree without the internal files, parented on github/main (no
parent for the first release), checks it, and prints what it would push. --push tags it <tag>
and pushes github main and the tag.
EOF
}

die() {
    echo "error: $*" >&2
    exit 1
}

if [[ $# -lt 2 || $# -gt 3 ]]; then
    usage
    exit 2
fi
commit_arg=$1
tag=$2
push=0
if [[ $# -eq 3 ]]; then
    if [[ $3 != --push ]]; then
        usage
        exit 2
    fi
    push=1
fi

[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || die "the tag is v<version>, such as v0.1.0, not '$tag'"

cd "$(git rev-parse --show-toplevel)"
gitleaks=${GITLEAKS:-gitleaks}
command -v "$gitleaks" >/dev/null || die "gitleaks is not found; put it on PATH or set GITLEAKS"
command -v python3 >/dev/null || die "python3 is not found"

commit=$(git rev-parse --verify --quiet "${commit_arg}^{commit}") || die "'$commit_arg' is not a commit in this repository"
[[ -z $(git status --porcelain) ]] || die "the working tree is dirty; commit or stash the changes first"

# The version of the package at that commit names the tag, and the changelog has its section.
manifest=$(git show "$commit:Cargo.toml") || die "no Cargo.toml in $commit_arg"
package_field() {
    awk -v key="$1" '/^\[/ { in_package = ($0 == "[package]"); next }
        in_package && $1 == key && $2 == "=" { gsub(/"/, "", $3); print $3; exit }' <<<"$manifest"
}
name=$(package_field name)
version=$(package_field version)
[[ $name == teamrouter-rs ]] || die "the package of $commit_arg is '$name', not teamrouter-rs"
[[ $tag == "v$version" ]] || die "$commit_arg has version $version, so the tag is v$version, not $tag"
changelog=$(git show "$commit:CHANGELOG.md") || die "no CHANGELOG.md in $commit_arg"
grep -qxF "## $version" <<<"$changelog" || die "CHANGELOG.md of $commit_arg has no section '## $version'"

git remote get-url "$remote" >/dev/null 2>&1 || die "the $remote remote is not configured"
! git rev-parse --verify --quiet "refs/tags/$tag" >/dev/null || die "tag '$tag' already exists"

# The public repository is asked what it has, without ever stopping at a password prompt.
ask_remote() {
    GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="${GIT_SSH_COMMAND:-ssh} -o BatchMode=yes" git ls-remote "$remote" "$@"
}
parent=$(git rev-parse --verify --quiet "refs/remotes/$remote/main^{commit}" || true)
if refs=$(ask_remote refs/heads/main "refs/tags/$tag" 2>/dev/null); then
    ! grep -q "refs/tags/$tag\$" <<<"$refs" || die "tag '$tag' already exists on $remote"
    remote_main=$(awk '$2 == "refs/heads/main" { print $1 }' <<<"$refs")
    [[ $remote_main == "$parent" ]] ||
        die "$remote/main is ${remote_main:-absent} there and ${parent:-absent} here; run 'git fetch --prune $remote'"
elif (( push )); then
    die "cannot reach the $remote remote"
else
    echo "warning: cannot reach the $remote remote; going by what was fetched last" >&2
fi

if [[ -n $parent && ${SLICE_OVER_FOREIGN:-} != 1 ]]; then
    subject=$(git log -1 --format=%s "$parent")
    [[ $subject == "Release v"* ]] ||
        die "$remote/main ends in '$subject', which is not a release; the slice would undo it (see the top of this script)"
fi

tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/teamrouter-slice.XXXXXX")
trap 'rm -rf "$tmp_dir"' EXIT
tree_dir=$tmp_dir/tree
mkdir "$tree_dir"

export GIT_INDEX_FILE="$tmp_dir/index"
git read-tree "$commit^{tree}"
git rm -r --cached --quiet --ignore-unmatch -- "${internal[@]}"
stray=$(git ls-files --cached --ignored --exclude-standard)
[[ -z $stray ]] || die "tracked although .gitignore names it: $stray"
slice_tree=$(git write-tree)
left=$(git ls-files -- "${internal[@]}")
[[ -z $left ]] || die "internal files are still in the slice: $left"
git checkout-index --all --prefix="$tree_dir/"
unset GIT_INDEX_FILE

# Every relative link of every page leads to a file of the slice, and every anchor to a heading.
python3 -I - "$tree_dir" <<'PY' || die "the slice has links which lead nowhere"
import os, re, sys

root = sys.argv[1]
pages = {}


def prose(path):
    """The lines of a page outside fenced code."""
    fenced = False
    with open(path, encoding="utf-8") as page:
        for line in page:
            if line.lstrip().startswith("```"):
                fenced = not fenced
            elif not fenced:
                yield line.rstrip("\n")


def anchors(path):
    if path not in pages:
        seen, found = {}, set()
        for line in prose(path):
            heading = re.match(r"#{1,6}\s+(.*?)\s*#*$", line)
            if heading:
                text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", heading.group(1))
                slug = re.sub(r"[^\w\- ]", "", text.lower()).replace(" ", "-")
                count = seen.get(slug, 0)
                seen[slug] = count + 1
                found.add(slug if count == 0 else f"{slug}-{count}")
        pages[path] = found
    return pages[path]


bad, links = [], 0
for directory, _, files in os.walk(root):
    for name in sorted(files):
        if not name.endswith(".md"):
            continue
        page = os.path.join(directory, name)
        for line in prose(page):
            line = re.sub(r"`[^`]*`", "``", line)
            targets = re.findall(r"\]\(\s*<?([^)>\s]+)>?(?:\s+\"[^\"]*\")?\s*\)", line)
            targets += re.findall(r"^\s*\[[^\]]+\]:\s+(\S+)", line)
            targets += re.findall(r"<(?:img|a)\s[^>]*?(?:src|href)=\"([^\"]+)\"", line)
            for target in targets:
                if re.match(r"[a-z][a-z0-9+.-]*:", target, re.I):
                    continue
                links += 1
                file, _, anchor = target.partition("#")
                found = os.path.normpath(os.path.join(directory, file)) if file else page
                where = f"{os.path.relpath(page, root)}: {target}"
                if os.path.relpath(found, root).startswith("..") or not os.path.exists(found):
                    bad.append(where)
                elif anchor and found.endswith(".md") and anchor not in anchors(found):
                    bad.append(f"{where} (no such heading)")

for line in bad:
    print(f"dead link: {line}", file=sys.stderr)
print(f"links: {links} relative links checked, {len(bad)} dead")
sys.exit(1 if bad else 0)
PY

# The same configuration the public repository's own checks use, from inside the tree, so that its paths are relative.
[[ -f $tree_dir/.gitleaks.toml ]] || die "the slice has no .gitleaks.toml"
(cd "$tree_dir" && "$gitleaks" dir --no-banner --redact --verbose .) || die "gitleaks found something in the slice"
if git cat-file -e "$commit:.gitleaks-private.toml" 2>/dev/null; then
    git show "$commit:.gitleaks-private.toml" >"$tmp_dir/private.toml"
    (cd "$tree_dir" && "$gitleaks" dir --no-banner --redact --verbose --config "$tmp_dir/private.toml" .) ||
        die "gitleaks found one of the private names in the slice"
fi

# Not links, so not fatal: comments and messages which name a file the public does not have.
if mentions=$(cd "$tree_dir" && grep -rInE "$internal_names" . --exclude=publish-slice.sh); then
    echo "warning: these lines name internal files:" >&2
    sed 's|^\./|  |' <<<"$mentions" | cut -c1-160 >&2
fi

message="Release $tag"
if [[ -n $parent ]]; then
    slice=$(git commit-tree "$slice_tree" -p "$parent" -m "$message")
else
    slice=$(git commit-tree "$slice_tree" -m "$message")
fi
git update-ref "refs/slices/$tag" "$slice"

echo
echo "Slice $tag"
echo "  commit:    $slice (kept as refs/slices/$tag)"
echo "  parent:    ${parent:-none: the first release}"
echo "  source:    $commit_arg ($commit)"
echo "  tree:      $slice_tree"
echo "  files:     $(git ls-tree -r --name-only "$slice" | wc -l | tr -d ' ')"
echo "  author:    $(git show -s --format='%an <%ae>' "$slice")"
echo "  committer: $(git show -s --format='%cn <%ce>' "$slice")"
echo

if (( ! push )); then
    echo "Would push, with --push:"
    echo "  git push --atomic $remote $slice:refs/heads/main refs/tags/$tag"
    exit 0
fi

git tag -a -m "$message" "$tag" "$slice"
if ! git push --atomic "$remote" "$slice:refs/heads/main" "refs/tags/$tag"; then
    git tag -d "$tag" >/dev/null
    die "the push failed; the tag $tag was removed again"
fi
echo "Pushed $tag to $remote."
