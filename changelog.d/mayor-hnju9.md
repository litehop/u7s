Fixed
- A custom resource with `null` on a schema that has no `type` and is not
  `nullable` (for example a null `x-kubernetes-int-or-string` array item) is
  admitted, as upstream does; only `enum` is checked against null there.
