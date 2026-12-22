---
kind: changed
---
Every reviewer now receives the pull request's title and description, as untrusted data bounded by `limits.max_issue_characters`, and can compare the change with what the author states. Make sure each adapter profile's `--maximum-input-bytes` covers up to 7 more bytes for each of those characters.
