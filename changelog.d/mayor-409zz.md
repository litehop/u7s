Fixed
- A Service or ReplicationController written with `spec.selector: {}` stores no selector, as
  upstream does. Empty maps are now dropped from built-in kinds by the field's Go `omitempty`
  tag instead of by OpenAPI type, so a map field without `omitempty` would keep its `{}`.
