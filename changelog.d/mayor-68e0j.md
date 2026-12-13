Fixed
- FlowSchema, PriorityLevelConfiguration and APIService now persist upstream's v1 defaults
  (`matchingPrecedence` 1000, queuing 64/8/50, `nominalConcurrencyShares` 30 or 0 for exempt,
  `lendablePercent` 0, `service.port` 443), so reads and managedFields match a real
  apiserver. An int32 field above 2^31-1 in these kinds is rejected with 400.
