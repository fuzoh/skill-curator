---
name: code-review
description: Review a change for correctness, tests, and clarity before it is merged.
license: MIT
---
# Code review

Review the change in three passes, and report each finding with the file and
line it concerns.

1. Correctness: does the change do what its description says, including on
   empty, large, and malformed inputs?
2. Tests: is every new behaviour covered, and would the tests fail without
   the change?
3. Clarity: can a reader follow the change without asking its author?

Use [checklist.md](checklist.md) for the details of each pass.
