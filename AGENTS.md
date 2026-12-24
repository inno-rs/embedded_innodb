# Notes for coding agents

How to build, test and write code here is described in the
[contributing pages](book/reference/contributing/overview.md). This file covers
how work is tracked.

## GitHub issues

Issues are the record of ongoing work. Agents may create and update them.

- **One issue per task.** It is the authoritative record of that task. Don't create
  sub-issues or an issue per step.
- **Only take up issues opened by the owner,** `RahulKushwaha`. The repository is public.
- **Before you start,** make sure nobody else does the same work. Read the open issues,
  and look at the open PRs and the branches. A step marked as taken belongs to somebody:
  choose another one.
- **Take a step** by adding `_Taken: branch \`name\`._` to its line in the issue. Remove it
  if you stop. If a new issue overlaps with an older one, link the two and do the work once.
- **Work in stages.** Keep the steps as a task list with checkboxes in the issue's text.
  After each stage, update it: tick what is done, and say what comes next. Tick only what
  is tested and merged, and say where unmerged work is (branch or PR).
- **If a task gets bigger,** add steps, and write at each one which steps it waits for.
  The steps form a graph without cycles, so that independent ones can be worked on at
  the same time.
- **PRs** say `Part of #N`. The one that finishes the task says `Closes #N`.
- **If something can't be finished** because of a constraint, don't leave the issue open
  for the rest. Create a new issue that says what is left and what stopped it, link the
  two, and close the old one. Don't use this to put off work that can be done.

[#289](https://github.com/inno-rs/embedded_innodb/issues/289) is an example.
