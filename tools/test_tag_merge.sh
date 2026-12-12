#!/usr/bin/env bash
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/tag_merge.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
git init -q --bare -b main "$tmp/origin"
git init -q -b main "$tmp/work"
cd "$tmp/work"
git config user.name Test
git config user.email test@example.com
git remote add origin "$tmp/origin"
git commit -qm initial --allow-empty
git tag -a v0.9.9 -m previous
git tag -a v0.10.1 -m current
git tag v1.0.0-rc.1
git switch -qc topic
git commit -qm 'feat(client): add preview' --allow-empty
feature=$(git rev-parse HEAD)
git switch -q main
git merge --no-ff -qm 'Merge pull request #1' topic
merge=$(git rev-parse HEAD)
git commit -qm 'fix: squashed PR' --allow-empty
fix=$(git rev-parse HEAD)
git push -q origin main --tags

assert_tag() {
    test "$(git --git-dir="$tmp/origin" rev-parse "$1^{commit}")" = "$2"
    test "$(git --git-dir="$tmp/origin" cat-file -t "$1")" = tag
}

# Even when main advances before the runner starts, tag the event SHA.
bash "$script" "$merge"
assert_tag v0.11.0 "$merge"
bash "$script" "$fix"
assert_tag v0.11.1 "$fix"
bash "$script" "$merge"
bash "$script" "$fix"
git commit -qm 'not on origin' --allow-empty
for invalid in main "$(git rev-parse HEAD)" "$feature"; do
    if bash "$script" "$invalid"; then
        echo "Unexpectedly accepted $invalid" >&2
        exit 1
    fi
done
test "$(git --git-dir="$tmp/origin" tag | wc -l)" -eq 5
