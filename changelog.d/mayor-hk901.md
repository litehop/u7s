Fixed
- A PUT that removes the last finalizer from a deleting PersistentVolumeClaim (what
  pvc-protection sends) no longer deadlocks on the namespace's quota lock. Before, the
  delete never completed and every later create in that namespace, such as the next PVC,
  hung.
