---
name: write-linear-ticket
description: Turns a bug report, feature request or investigation into a scoped Linear issue with testable acceptance criteria. Use to draft, file, split or refine Linear tickets, not just to implement an existing one.
---

# Write a ticket someone else can finish

## Establish the work

- Distinguish **draft** (return text) from **file/update** (write to Linear). Identify the team and project from the request or linked work, not the last workspace used. Ask only if the destination or a decision that changes success is unclear.
- For a new issue, search `list_issues` by symptom and component, including completed work. Inspect plausible matches with `get_issue` and `list_comments`. If the outcome already exists, return its link and the missing detail rather than filing a duplicate. Don't repurpose a different issue.
- Ground the problem in a small repro, trace, test or user report. Separate observed behavior from hypotheses. Strip tokens, serial numbers and private fixture data. Don't invent a root cause, severity, deadline, owner or performance threshold.

## Draft one independently verifiable outcome

**Title:** Verb + affected behavior + condition. Name the user-visible problem, not the presumed patch.

**Problem:** Who is affected, minimal steps/input, actual vs expected result and evidence. For a feature, state the new capability and why it matters.

**Acceptance:** Use a short checklist of observable outcomes. Cover the main path, a boundary or failure, and behavior that must remain unchanged. For performance include a reproducible workload, metric and agreed target. For an investigation specify the decision and evidence to deliver.

**Validation and scope:** Name the owning crate, test or manual check and any dependency or explicit non-goal. Split independently shippable outcomes; don't split a fix from its tests. Put speculative implementation details in a separate note.

### Example draft

**Reject stale plate previews after editing wall loops**

Slice a plate, change wall loops, then return to Preview. The report says the old slice can be restored. Preview must not present it as current.

- [ ] Before the edit, the unchanged plate can reuse its cached slice.
- [ ] After the edit, restoring the stale slice fails.
- [ ] After re-slicing, the new result can be restored.

Validate at the `elysian-ui` cache/Preview boundary with a small plate. No change to default slice settings.

## File or update

Check the team's template, labels and states before setting them. Use `save_issue` without an ID to create, or with the exact ID and only changed fields to update. Prefer a description patch and additive labels; preserve others' edits. On an uncertain write, read back before retrying. Return the confirmed issue link, scope and any open decision. Filing is not authorization to start implementation.
