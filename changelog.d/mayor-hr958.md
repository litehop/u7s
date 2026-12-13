Fixed
- A pod PUT or PATCH that changes `spec` (for example `activeDeadlineSeconds`) now holds the
  namespace quota lock from the write through the scoped ResourceQuota `status.used`
  adjustment, so a concurrent controller status write can no longer count the pod twice and
  make the next create fail with a spurious `exceeded quota` 403.
