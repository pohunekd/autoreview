---
kind: fixed
---
A failed reviewer session stays stored until its `cleanup_manual` notice is sent, so an engine restart during session cleanup retries the removal and reports every session that stays. A review that fails before its slots are loaded removes every stored session and orphaned start, or reports it with `cleanup_manual`, and `cleanup_pending` clears only when no stored slot holds an open session or orphan.
