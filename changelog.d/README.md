# Changelog fragments

A PR with a user-visible change adds one file here, `changelog.d/<bead-or-slug>.md`,
instead of editing `CHANGELOG.md` (concurrent edits conflict on every merge).

The first line is the section: `Breaking`, `Added`, `Changed`, `Fixed`, `Security` or
`Benchmark`. The rest is the entry, starting with a `- ` bullet:

```
Fixed
- A Service type change drops the fields upstream drops.
```

`scripts/changelog-assemble.sh <version>` folds all fragments into the release
section at release time and deletes them. This README is ignored.
