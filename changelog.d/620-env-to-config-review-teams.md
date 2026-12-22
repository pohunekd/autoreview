---
kind: added
---
`scripts/env-to-config` writes `github.credentials.review_teams` from the optional `HERMES_PR_REVIEW_REVIEW_TEAMS_JSON` variable, so a converted deployment can count a team review request as a request to its credential's login.
