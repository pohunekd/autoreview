---
kind: fixed
---
The Codex adapter accepts and drops the `-c hooks=<inline table>` override that the `codex-launch-hook-v1` handler of pohunek's Codex package 1.11.0 or newer appends to every Codex launch after `--no-daemon`; before, the adapter exited 64 before its title and every Codex review failed with `pohunek_session_start_failed`. Any other appended argument is still refused.
