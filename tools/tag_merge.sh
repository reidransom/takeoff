#!/usr/bin/env bash
# Run in a full checkout of main with the release credential configured.
set -euo pipefail

merge=${1:?Expected the merged PR commit}
if ! [[ $merge =~ ^[0-9a-f]{40}$ ]] || ! git rev-list --first-parent origin/main | grep -Fx "$merge" >/dev/null; then
    echo "Expected a commit on the first-parent history of origin/main" >&2
    exit 1
fi

stable='^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
tags=$(git tag --points-at "$merge")
if grep -Eq "$stable" <<< "$tags"; then
    echo "Already released $merge"
    exit 0
fi

# A later merge may already be on main. Only inspect this PR's commits.
subjects=$(git log --format=%s "$merge^1..$merge")
versions=$(git tag --sort=-version:refname --list 'v*')
latest=$(grep -Em1 "$stable" <<< "$versions") || {
    echo "No stable release tag found" >&2
    exit 1
}
if ! git merge-base --is-ancestor "$latest" "$merge"; then
    echo "$latest is outside this merge's history. Check release order." >&2
    exit 1
fi
IFS=. read -r major minor patch <<< "${latest#v}"
if grep -Eq '^feat(\([^)]+\))?!?:' <<< "$subjects"; then
    next="v$major.$((minor + 1)).0"
else
    next="v$major.$minor.$((patch + 1))"
fi

git -c user.name='Takeoff Releases' -c user.email='takeoff-releases@noreply.invalid' \
    tag -a "$next" "$merge" -m "Takeoff $next"
git push origin "refs/tags/$next"
