---
kind: changed
---
`scripts/setup` installs no agent hooks, because autoreview does not need them. Hooks from an earlier setup stay installed: `pohunek integration status --agent <agent>` shows them and `pohunek integration uninstall --agent <agent>` removes them, after you make sure that no other session of that user relies on them.
