Fixed
- A Service written with `spec.selector: {}` stores no selector, as upstream does. Empty maps are
  now dropped from built-in kinds by the field's Go `omitempty` tag instead of by OpenAPI type, so
  a map field without `omitempty` would keep its `{}`.
- A ReplicationController written with `spec.selector: {}` takes its selector from the template
  labels, as it does when the selector is omitted.
