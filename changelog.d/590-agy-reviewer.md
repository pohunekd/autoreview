---
kind: added
---
A policy reviewer can use `protocol: agy-structured` to review with Gemini models through the Antigravity CLI (`agy`), on a pipeline with `checkout: base`, and `autoreview profiles install --agent agy` writes its pohunek profile and adapter. The adapter runs agy in plan mode with a sandbox and deny rules, and refuses a checkout that holds agy hooks, MCP servers or plugins with the new `review_project_config_refused`. The reviewer has no shell command or file tool: the adapter appends the diff to the request, and a change of more than 262144 bytes of diff is refused with the new `review_diff_too_large`, which is not retried. The reviewer has not run against a real agy account yet; its permission rules and sandbox are unverified until that test.
