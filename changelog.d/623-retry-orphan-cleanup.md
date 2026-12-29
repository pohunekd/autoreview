---
kind: fixed
---
A reviewer session left behind by a timed out start is removed when its reviewer
finishes, also across a restart and after a passing removal failure. The
`cleanup_manual` notice for it arrives only after every removal attempt fails.
