Security
- Endpoints and EndpointSlice writes (create, update, patch, apply) are refused with 422 when an address is unspecified, loopback, link-local (e.g. 169.254.169.254) or link-local multicast, like upstream; the IPv6 link-local multicast check now covers every ff0X:2 scope, which also tightens Service `externalIPs`.
