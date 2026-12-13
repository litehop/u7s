# Releasing

Mayor/operator only: a release publishes to GitHub, so confirm with the
operator first. Every release is gated, patch releases included. Whether
`-snapshot.N` prereleases need the gate is undecided.

1. **Finalize the changelog on main.** A PR with a user-visible change
   (install, manifests, API behaviour, flags) adds a fragment
   `changelog.d/<bead-or-slug>.md` (format:
   [changelog.d/README.md](../changelog.d/README.md)) rather than editing
   `CHANGELOG.md`, so queued PRs do not conflict. Internal work gets no entry.
   Before cutting the snapshot, run `scripts/changelog-assemble.sh X.Y.Z` and
   commit the result: it moves the `## [Unreleased]` body and all fragments
   into `## [X.Y.Z] - <date>` (one heading per section), leaves an empty
   Unreleased and deletes the fragments, so the gated commit already carries
   the release section.
2. **Cut a snapshot from main**: tag main's commit and push the tag
   (`git tag vX.Y.Z-snapshot.N <sha>`, then
   `git push origin vX.Y.Z-snapshot.N`). A tag containing `-` is a
   prerelease and gets the one-line notes.
3. **Run the gate against that snapshot** on GCP, on the release-gate shape
   (`n1-custom-1-1024`, 20-pod burst, 3 runs):
   `scripts/release-gate/burst-gate.sh --backend gcp --release <snapshot-tag> --confirm`.
   Flags and exit codes: the script header and
   [dev-setup.md](dev-setup.md#release-gate-1-gib-burst-survival).
   Also run the upgrade check, previous release to the same snapshot:
   `scripts/release-gate/upgrade-gate.sh --backend gcp --from <previous-release-tag> --release <snapshot-tag>`
   ([dev-setup.md](dev-setup.md#upgrade-check)).
   **Minor releases only** (`X.Y.0`; patch releases skip it): also run the
   capacity benchmark against the same snapshot, agent-run like the burst gate
   and on its own GCP VM, never concurrently with it:
   `scripts/release-gate/capacity-benchmark.sh --backend gcp --release <snapshot-tag>`.
   Commit the resulting `docs/benchmarks/<date>-<sha>-gcp/` on main and update
   the "Latest stamped benchmark" link in [capacity.md](capacity.md); the
   tagged CHANGELOG omits them because the tag points at the gated commit,
   which predates the artefact. The release workflow publishes on tag push,
   so after it finishes edit the GitHub release notes
   (`gh release edit vX.Y.Z`) to add
   `- Capacity benchmark (<date>, <sha>): [benchmark.md](https://github.com/litehop/u7s/blob/main/docs/benchmarks/<date>-<sha>-gcp/benchmark.md)`.
   A minor release cannot be tagged until its stamped artefact is committed on
   main; after the release workflow publishes, add the link to the release
   notes. The numbers never gate; only the 20-pod burst gates. An INVALID or
   non-authoritative (Lima) artefact does not satisfy this step.
4. **Release only on 3/3 PASS and an upgrade-check PASS** (minor releases
   also need the capacity artefact from step 3; its numbers are not a
   condition). On a failure,
   find the root cause; do not retry until it passes. INVALID and PREEMPTED runs are not verdicts.
5. **Tag `vX.Y.Z`** on the exact commit whose snapshot passed the gate; the
   release is rebuilt from the tag, not promoted from the snapshot. The
   workflow publishes the changelog section as the release notes and fails the
   build, before compiling, if the section is missing or empty
   (`scripts/changelog-section.sh`).
