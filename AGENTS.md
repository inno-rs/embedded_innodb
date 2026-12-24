# Notes for coding agents

How to build, test and write code here is described in the
[contributing pages](book/reference/contributing/overview.md). This file covers
how work is tracked.

## GitHub issues

Issues are the record of ongoing work. Agents may create and update them.

- **Before you start,** look for an open issue on the task, and read its parent and
  the issues that block it. Say in a comment that you are working on it.
- **Work in stages.** After each stage, update the issue: tick what is done, and say
  what comes next. Write "done" only for what is tested, and say where the work is
  (branch or PR).
- **If a task gets bigger,** split it. Keep the issue as the parent, add a sub-issue for
  each step, and mark which step is blocked by which. The steps form a graph without
  cycles, so that independent ones can be worked on at the same time.
- **When it is finished,** close the issue with `Closes #N` in the PR.
- **If something can't be finished** because of a constraint, don't leave the issue open
  for the rest. Create a new issue that says what is left and what stopped it, link the
  two, and close the old one. Don't use this to put off work that can be done.

Sub-issues and dependencies can be set with the GitHub CLI. Both take the database id
of the other issue, not its number:

```sh
R=repos/inno-rs/embedded_innodb
id() { gh api $R/issues/$1 --jq .id; }

gh api -X POST $R/issues/PARENT/sub_issues -F sub_issue_id=$(id CHILD)
gh api -X POST $R/issues/STEP/dependencies/blocked_by -F issue_id=$(id BLOCKER)

gh api $R/issues/PARENT/sub_issues --jq '.[] | "\(.number) \(.state) \(.title)"'
gh api $R/issues/STEP/dependencies/blocked_by --jq '.[].number'
```

[#289](https://github.com/inno-rs/embedded_innodb/issues/289) is an example.
