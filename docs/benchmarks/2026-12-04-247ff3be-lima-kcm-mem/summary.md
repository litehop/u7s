all {"H":5,"R":5,"T":5}: total_gate PASS, apiserver_growth_ok true, cumulative_cap PASS

burst: {"R":{"kcm_mib":46.98,"apiserver_mib":22.98},"H":{"kcm_mib":34.04,"apiserver_mib":24.79},"T":{"kcm_mib":38.04,"apiserver_mib":22.99},"hr_diff_mib":-12.94,"api_growth_mib":1.81,"ht_diff_mib":-4}
idle: {"R":{"kcm_mib":42.39,"apiserver_mib":19.11},"H":{"kcm_mib":30.11,"apiserver_mib":19.41},"T":{"kcm_mib":33.97,"apiserver_mib":19.24},"hr_diff_mib":-12.28,"api_growth_mib":0.3,"ht_diff_mib":-3.86}
wordpress: {"R":{"kcm_mib":46.05,"apiserver_mib":20.32},"H":{"kcm_mib":32.21,"apiserver_mib":21.22},"T":{"kcm_mib":34.90,"apiserver_mib":20.38},"hr_diff_mib":-13.84,"api_growth_mib":0.9,"ht_diff_mib":-2.69}

## Provenance

Measured SHA: 247ff3be260ea84545e081e9ada7240316e46027. All 15 runs record
`git_dirty=1`; the dirty diff was not captured at run time. The harness now
writes `git-diff.stat` and `git_diff_sha256` to run-meta.env when dirty.

Dirty delta (inferred, not recorded): the only non-benchmark tracked changes
between 247ff3be and the artefact commit b68debf9 are
`scripts/conformance/clear-native-units.sh` (adds `u7s-kcm-rust.service` to the
units cleared) and its test `scripts/conformance/test-install-mode-logic.sh`.
That script runs at VM teardown/start, outside the idle, wordpress and burst
sampling stages, so it does not affect the measured values. This is an
inference from the git diff, not from a captured working-tree diff.

Ported list: mode H used `kcm-ported-controllers.txt` at 247ff3be (21 names).
It was not captured per run (`ported_controllers` is `[]` in every
kcm-mem.json); the harness now records it for mode H.
