---
name: commit-message
description: Write a Conventional Commits message for the staged change.
disable-model-invocation: true
---
# Commit message

Read the staged diff, then write one commit message:

- a subject of at most 72 characters, `type(scope): summary`, in the
  imperative mood;
- a blank line;
- a body explaining why the change is needed, wrapped at 72 characters.

Use `feat`, `fix`, `docs`, `refactor`, `test`, or `chore` as the type.
