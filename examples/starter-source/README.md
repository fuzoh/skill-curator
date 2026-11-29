# Starter Source

Two dummy upstream Skills written for this repository, so that
[`../starter-collection/`](../starter-collection/) has a Source to fetch from
without redistributing anyone else's Skills. They are covered by this
repository's [MIT license](../../LICENSE).

```text
skills/
├── code-review/
│   ├── SKILL.md
│   ├── checklist.md
│   └── evals/basic.md     dropped by the example's file rules (D2)
└── commit-message/
    └── SKILL.md
```

The starter Collection declares this repository as its Source and points at
these directories with `upstream_path`. The integration tests build a local
Git repository from the same files, so they never touch the network.
