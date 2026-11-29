# Starter Collection

A minimal Collection showing every curation mode of `skill-curator`: a Copy,
an Adaptation, a Composition, a local Skill, and global instruction
Fragments. Its only Source is this repository, whose
[`examples/starter-source/`](../starter-source/) holds two dummy upstream
Skills written for it, so the example redistributes no third-party Skill.
The integration tests run the whole curation lifecycle on it, offline.

## Layout

```text
starter-collection/
├── manifest.toml                 Sources, Skills, presets, and Destinations
├── intents/
│   └── review-and-commit.md      written intent of the Composition
├── fragments/
│   ├── general.md                Fragment for every harness
│   └── git.md                    Fragment for Claude Code only
└── skills/
    └── project-notes/SKILL.md    local Skill, authored here
```

| Skill               | Mode        | What it shows                                              |
| ------------------- | ----------- | ---------------------------------------------------------- |
| `commit-message`    | copy        | an upstream Skill installed unchanged                      |
| `code-review`       | adapt       | a D2 preset dropping `evals/`, then D1 frontmatter rules   |
| `review-and-commit` | composition | two upstream Skills combined by your agent from an intent  |
| `project-notes`     | local       | a Skill authored in the Collection                         |

`skill-curator` writes the rest: `lock.toml` (pinned Revisions, hashes,
provenance, licenses), `ATTRIBUTION.md` (generated from `lock.toml`), and the
accepted upstream Skills under `skills/`. Commit them with the Collection.

## Trying it

Copy this directory outside this repository (a Collection is your own
repository, or a directory of your dotfiles), then run each command from it:

```sh
skill-curator status              # what differs, read-only
skill-curator check               # fetch the Source and classify each Skill
skill-curator update              # accept the Skills; the Composition goes to your agent (pi by default)
skill-curator materialize         # record the local Skill in lock.toml
skill-curator install --dry-run   # preview what install would write
skill-curator install             # copy the Skills and instruction files
skill-curator status              # clean
```

`install` writes into the Claude Code and pi Destinations of your home
directory (`~/.claude/skills/`, `~/.claude/CLAUDE.md`,
`~/.pi/agent/skills/`, `~/.pi/agent/AGENTS.md`). It never touches files it
did not write, but preview it with `--dry-run` first, or disable a
Destination on this machine in `~/.config/skill-curator/machine.toml`:

```toml
[destinations.claude]
enabled = false
```

Then replace the Source with the repositories you curate from, and the
example Skills with your own.
