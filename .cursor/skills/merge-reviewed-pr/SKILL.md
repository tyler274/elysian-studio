---
name: merge-reviewed-pr
description: Checks code review, unresolved threads and CI against the current GitHub PR head before merging. Use for merge readiness, landing a PR, or waiting for review and checks. Only merge with explicit authorization.
---

# Merge the revision that was reviewed

For a readiness question, report the gates without changing GitHub. For a merge request, verify the authenticated account, allowed owner, repository, PR URL, head repository and destination branch. Respect fork-only restrictions. Never infer the target from the current checkout alone.

## 1. Pin the candidate

Use `repo=owner/repo` and `pr` set to the PR number. Inspect the actual diff, branch rules, protection, required reviewers, expected workflows and allowed merge methods.

```bash
gh pr view "$pr" -R "$repo" --json url,state,isDraft,baseRefName,baseRefOid,headRefName,headRefOid,headRepositoryOwner,mergeable,mergeStateStatus,reviewDecision,latestReviews,statusCheckRollup
gh pr diff "$pr" -R "$repo"
```

Record the head SHA as `sha` and the base SHA. Stop for a draft, wrong target, conflicts, a closed PR or unverified permissions. If already merged, report the actual result. Retry transient `UNKNOWN` states before deciding.

## 2. Require review of this diff

Read review summaries, conversation comments and **all** inline threads. `gh pr view --comments` alone misses thread resolution. For example, split `repo` into `owner` and `name` and run:

```bash
gh api graphql --paginate -F owner="$owner" -F name="$name" -F number="$pr" -f query='
query($owner:String!, $name:String!, $number:Int!, $endCursor:String) {
  repository(owner:$owner, name:$name) { pullRequest(number:$number) {
    reviewThreads(first:100, after:$endCursor) {
      nodes { isResolved isOutdated comments(first:1) { nodes { url } } }
      pageInfo { hasNextPage endCursor }
    }
  } }
}' --jq '.data.repository.pullRequest.reviewThreads.nodes[] | select(.isResolved == false)'
```

- Require applicable approvals, including code owners. Check the reviewed commit and intervening changes. A stale approval, silence or green CI is not a review. If no formal approval is required and none was given, obtain an independent review of the exact diff (e.g. a read-only reviewer agent). Report that as independent review, not GitHub approval. Never substitute it for required human review.
- Stop on changes requested, outstanding required review, unresolved threads (even outdated ones) or actionable findings. Address findings within scope, retest, push and get fresh review. Don't dismiss reviews or resolve someone else's concern just to unblock merging.

## 3. Require current CI

Inspect `gh pr checks "$pr" -R "$repo" --watch` and compare the final rollup with required checks **and** expected jobs for these paths. Check the run's head or current test-merge commit; a green push run doesn't replace a missing PR run. Missing, skipped, cancelled, stale, pending or unreadable results are not passes. Explain genuinely inapplicable jobs. If no CI validates the change, report the gap rather than substituting local tests.

Inspect failed job logs before retrying. Re-run only a diagnosed transient failure when allowed. A new push restarts review and CI checks; a base change requires rechecking integration and branch rules.

## 4. Merge and confirm

Immediately re-read the PR, reviews, threads and checks. If the candidate changed, restart. Require a clean mergeable state or eligibility for the required merge queue. Use repository policy for the method; for example, where merge commits are allowed:

```bash
gh pr merge "$pr" -R "$repo" --merge --match-head-commit "$sha"
gh pr view "$pr" -R "$repo" --json url,state,mergedAt,mergeCommit,baseRefName,headRefOid
```

For a required queue omit the method and follow queue checks. Never bypass protections, force a merge or push directly to the base. Report **merged** only with confirmed state, destination and commit; queued or auto-merge enabled is still pending. Otherwise give the PR link, blocking check or review, and the next action.
