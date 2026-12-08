---
"self-host": minor
---

Native Applications can run parallel slots. Set `replicas` on an unpublished
native Application without a Git source, and the Platform supervises that many
independent copies. Slot 1 keeps the Application's current service and working
directory. Slots 2 and up run as `<id>-<n>` in `slots/<n>`, each with its own
`SELF_HOST_SLOT` variables. Scaling up or down leaves running slots alone, and
start, stop, restart, status and logs can target one slot.
