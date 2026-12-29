#!/usr/bin/env bash
# Only reuse checks from the merged release PR. Any lookup failure falls back to CI.
set -euo pipefail

repo="repos/$GITHUB_REPOSITORY"
prs=$(gh api --method GET "$repo/pulls" -f state=closed -f base=master \
  -f head="$GITHUB_REPOSITORY_OWNER:release/$VERSION")
head=$(jq -er --arg sha "$GITHUB_SHA" --arg repo "$GITHUB_REPOSITORY" '
  .[] | select(.merged_at and .merge_commit_sha == $sha and .head.repo.full_name == $repo)
  | .head.sha' <<< "$prs")

runs=$(gh api --method GET "$repo/actions/workflows/test.yml/runs" \
  -f event=pull_request -f status=success -f head_sha="$head")
run=$(jq -er '.workflow_runs[0].id' <<< "$runs")
jobs=$(gh api "$repo/actions/runs/$run/jobs")

# A successful run can have skipped jobs. Require both checkouts of the same
# synthetic merge commit, since the run's head_sha only identifies the PR tip.
merge=$(jq -er '
  [.jobs[] | select(.name == "lint_check" or .name == "tests")] |
  select((map(.name) | sort) == ["lint_check", "tests"] and all(.[]; .conclusion == "success")) |
  [.[] | .steps[] | select(.conclusion == "success") |
    .name | capture("^Check out (?<sha>[0-9a-f]{40})$").sha] |
  select(length == 2 and .[0] == .[1]) | .[0]' <<< "$jobs")

tested_tree=$(gh api "$repo/git/commits/$merge" --jq .tree.sha)
current_tree=$(git rev-parse 'HEAD^{tree}')
[[ "$tested_tree" == "$current_tree" ]] || exit 1
echo "Reusing lint and tests from run $run for tree $current_tree."
