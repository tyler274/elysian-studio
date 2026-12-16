---
name: concise-pr
description: Drafts short, evidence-backed pull request titles and bodies. Use when writing, shortening, opening or updating a PR from a branch or diff, not for review or merge alone.
---

# Write for the reviewer

1. Confirm the destination repository, base and head. Check the PR template and recent titles. Read the **whole** proposed diff (`git diff <base>...HEAD`) and commit range, not just the last commit. Check `git status --short` separately: uncommitted work isn't in the PR. Separate unrelated work before publishing.
2. Lead with the observable change. Use the repo's `type(scope): verb + outcome` style; aim for a single line under 72 characters. Avoid “updates”, ticket-only titles and lists of files.
3. Respect required template fields. Otherwise aim for under 120 words: one sentence on the problem and impact, one on the solution or important trade-off, then **Validation** with concrete commands/results. Include a limitation, migration or rollback note only when material. Say what wasn't run and why. Don't turn pending CI into a pass.
4. Link the relevant Linear ticket without closing language unless closure was requested. Omit private logs, credentials, generated summaries and commit-by-commit narration. Check each claim against the diff or actual results.

## Example (illustrative)

**fix(ui): reject stale plate previews after process edits**

Changing wall loops could leave the previous slice available in Preview. Invalidate the plate cache on process edits and reject stale entries when restoring a slice.

**Validation:** `cargo test -p elysian-ui per_plate_dirty_cache_rejects_stale_plate_after_edit` failed before the fix and passed afterward. Manual GPU preview not checked.

## Publish only when requested

For a draft of the text, return the title and body without remote writes. To publish, verify the account, push URL and allowed repository owner first; respect fork-only policies. Check for an existing PR for this head and base. Push only the intended branch, then use `gh pr create --repo <owner/repo> --base <base> --head <branch>` with explicit title and body, or edit the intended PR without erasing reviewer context. Read back the URL, base and head SHA. Opening a PR is not permission to merge; use `merge-reviewed-pr` for an authorized merge.
