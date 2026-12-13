Fixed
- DaemonSet `spec.selector` is validated as upstream (`matchLabels` key and value format,
  `matchExpressions` operator, values and key rules) on create and update. An update keeps
  accepting a label value in `matchExpressions` that the stored selector already holds.
