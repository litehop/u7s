Changed
- Without `--advertise-address`, a wildcard or loopback `--listen` now advertises the host's
  default-route interface IP, as upstream's `DefaultAdvertiseAddress` does (it reads
  `/proc/net/route` and `/proc/net/ipv6_route`, and on hosts without them takes the first
  usable interface address). The apiserver exits with upstream's error when none exists. The
  `kubernetes` Endpoints and EndpointSlice are validated before they are written: an explicit
  loopback `--advertise-address` is kept but its endpoint is refused and logged, not stored.
  A kubeconfig written without `--advertise-address` dials the `--listen` address
  (wildcard replaced by loopback), not the advertised IP.
