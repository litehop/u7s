Generator for the `gen` rows of `../robfig_schedule.tsv`; each row's source column `gen:<case-id>` names its case in `main.go`.
Run `go run .` here (needs network for robfig/cron v3.0.1) and compare its output with the `gen:` rows of the fixture.
It is NOT built or run in CI.
