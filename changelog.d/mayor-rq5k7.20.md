Added
- `u7s-kcm` runs `validatingadmissionpolicy-status-controller`, which sets
  `ValidatingAdmissionPolicy` `status.observedGeneration` and
  `status.typeChecking` by forced server-side apply, as upstream does.
  `typeChecking` comes from string-pattern heuristics, not a CEL type checker.

Changed
- `u7s-apiserver` no longer writes `ValidatingAdmissionPolicy` status on
  create/update, nor a `Ready` condition on VAPs or status on
  `ValidatingAdmissionPolicyBinding`; upstream has no writer for those. VAP
  status is only populated while a KCM runs the
  `validatingadmissionpolicy-status` controller.
