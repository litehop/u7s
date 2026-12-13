Added
- `u7s-kcm` runs `validatingadmissionpolicy-status-controller`, setting
  `ValidatingAdmissionPolicy` `status.observedGeneration`. It does not write
  `status.typeChecking` (no CEL type checker).
