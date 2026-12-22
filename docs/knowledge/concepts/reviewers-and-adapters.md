---
type: Concept
id: concept/reviewers-and-adapters
title: Reviewers and adapters
description: What a reviewer is, the three protocols (claude-structured, codex-envelope and agy-structured), what an adapter enforces, the Claude, agy and Codex adapters, the pohunek agent profiles they run and how `autoreview profiles install` writes them, finding prefixes, mixing models, and how a new agent would be added.
source_kind: manual
intents: [setup, help]
---

# Reviewers and adapters

> **Status: after 0.7.0.** This page describes autoreview on `main` after the
> 0.7.0 release. A part that is not available names its open issue.

A **reviewer** is one coding agent run in its own pohunek session. The agent
reads the pull request in a worktree, writes findings, and returns them in a
format the engine can check. It never writes to GitHub and never changes the
repository. The policy names reviewers in `reviewers` and groups them in
`pipelines`; see [policy](../../policy.md#reviewers).

## Protocols

A protocol is the contract between the engine and one kind of agent run. Each
reviewer declares exactly one protocol.

| Protocol | Agent run | Result the engine reads | Used for |
|---|---|---|---|
| `claude-structured` | A Claude Code run with a JSON schema that the runtime enforces | The schema-enforced structured output of the run | Reviewers and the verifier |
| `codex-envelope` | A Codex run that prints a result envelope | A base64 result frame followed by a line that reports exit status 0 | Reviewers only |
| `agy-structured` | An Antigravity CLI (`agy`) run, for Gemini models, with a JSON schema | The `structured_output` of agy's JSON output envelope, which the engine validates itself | Reviewers only, on a `checkout: base` pipeline |

All three protocols return a summary, findings, the blocking flag of each
finding and one verdict per prior finding (see
[the Codex adapter](#the-codex-adapter) for the Codex report, which also lists
the tests the reviewer ran). An `agy-structured` result has the artifact of
`claude-structured`, so a finding carries the same fields and the optional
`category` below.

With `agy-structured` the engine does not rely on agy to enforce the schema.
It decodes `structured_output` strictly, as it does for Claude, and checks the
head SHA, the findings, the verdicts and the `limits` bounds itself (see
[the agy adapter](#the-agy-adapter)).

With `claude-structured` the runtime itself refuses output that does not match
the schema, and the engine also checks the output against the request. The
schema bounds the summary by `limits.min_summary_characters` and
`limits.max_summary_characters`, so the runtime asks the reviewer again within
the run for a summary outside them. The free-text answer of the run may be
prose. When it is JSON it has to agree with the structured output, or the run
is rejected. A result line without the checkout that the adapter checked, or
with another checkout than the request names, comes from an older adapter and
is refused with `review_adapter_outdated`, without a fresh session. So is a
result line in mode `text`, with or without a refusal: its adapter ran the
request as a plain prompt (see [wire names](#wire-names)).

A finding of a `claude-structured`, `agy-structured` or `codex-envelope` result may carry an
optional `category`: a slug of lowercase letters and digits joined by single
hyphens, 1 to 40 characters, such as `missing-test`. A result without it stays
valid. A string that is not such a slug does not refuse the review: the finding
is kept without a category and the engine logs one `finding category refused`
warning that names the review and the value (for a Codex report, the position of
the finding in the report). A `category` that is not a string is refused like any
other field of the wrong type. The engine uses the category only for the
[`guidance`](../../configuration.md#guidance) suggestions.

With `codex-envelope` the engine looks for one result frame at the end of the
output and decodes it strictly. The frame must not be larger than
`limits.result_max_bytes`, must contain only the known fields, and must name the
reviewed head SHA. A report without `prior_findings`, or with a finding without
`blocking`, comes from an older adapter and is refused with
`review_adapter_outdated`, without a fresh session.

### Wire names

Between the engine and an adapter the protocols are named `autoreview-claude/v1`,
`autoreview-agy/v1` and `autoreview-codex/v3`. The agy adapter accepts and
answers only `autoreview-agy/v1`. The Claude adapter answers in the name of the request
it got; the Codex adapter answers a `v3` request in the `autoreview-codex/v2`
markers, which carry the nonce of the request. Claude and Codex profiles must
be installed from this release before the engine is updated (see below); a
rollback of the engine to a release that sends these names needs no reinstall.

- `autoreview-claude/v1` is the `protocol` field of the request and of the
  result line, and the engine sends every Claude request under it. The adapter
  accepts a request of that name only and answers in the same name. A JSON
  prompt whose `protocol` starts with `autoreview-claude/` or
  `claude-otel-noninteractive/` but is not that name is refused with status 64;
  any other prompt runs as a plain prompt and is answered in mode `text`. An
  adapter from release 0.3.0 or earlier runs a request of the new name as a
  plain prompt: it answers in mode `text` under the result name
  `claude-otel-noninteractive/v2`, with the refusal `checkout_invalid`, as it
  finds no trusted line in the one-line request. The engine reads no result
  line under that name: it stops such a review with `review_adapter_outdated`,
  without a fresh session; run `autoreview profiles install` for the profile
  (#392, #393).
- `autoreview-agy/v1` is the `protocol` field of the request and of the result
  line of an `agy-structured` reviewer. The adapter has no plain-prompt mode: a
  prompt that is not a JSON envelope with exactly the fields `protocol`,
  `prompt` and `json_schema` under that name is refused with status 64.
- `autoreview-codex/v3` is named in the trusted line
  `- Trusted protocol: autoreview-codex/v3` of the request, followed by the line
  `- Trusted nonce: <nonce>`: 16 bytes from the engine host's random source in
  lowercase hex, fresh for every run. The head line of such a request is
  `- Trusted head commit:` instead of `- Trusted head SHA:`. The adapter
  removes the nonce line before Codex reads the prompt, so the model never sees
  the nonce, and writes it into every marker (the markers of `v3` carry the
  name `autoreview-codex/v2`, the name of the nonce markers):
  `[autoreview-codex/v2 <nonce> result:<base64>]`,
  `[autoreview-codex/v2 <nonce> reason:<base64>]`,
  `[autoreview-codex/v2 <nonce> refused:head_unavailable]`,
  `[autoreview-codex/v2 <nonce> refused:repository_skills]` and
  `[autoreview-codex/v2 <nonce> exited with status N]`. The engine reads only
  the markers with the nonce of the request, so markers that the Codex
  transcript prints, for example while the model pauses, never pass for the
  adapter's. An output that does not end with the exit line of that nonce is
  `review_nonce_mismatch`, which gets a fresh session.
- An adapter from an earlier release does not know `autoreview-codex/v3`: it
  stops the run with status 64 and the exit line of its own name, before Codex
  runs, and every run of the review ends in `review_nonce_mismatch`. Run
  `autoreview profiles install` for every Codex profile before the engine is
  updated. An adapter from release 0.3.0 or earlier reads no protocol line, but
  it finds no `- Trusted head SHA:` line either, so it stops the run the same
  way, with `trusted pull request head is missing or ambiguous`: no adapter
  release passes the nonce to Codex.
- For an older engine the adapter still answers a request with
  `- Trusted protocol: autoreview-codex/v2` in the same nonce markers as `v3`,
  with every finding `category` removed, because an engine of `v2` refuses a
  finding with a field it does not know; an engine rollback needs no profile
  reinstall. A request with
  `- Trusted protocol: autoreview-codex/v1` gets the markers
  `[autoreview-codex/v1 result:<base64>]` and so on. A request without the
  protocol line, a nonce line under `autoreview-codex/v1`, a second protocol
  line or nonce line, a missing or malformed nonce under `autoreview-codex/v2`
  or `v3`, or another name stops the run with status 64 and the exit line
  `[autoreview-codex/v1 exited with status 64]`.

## What the adapter enforces

Each protocol has an adapter: the wrapper that starts the run and turns its
output into the result the engine reads. The adapter enforces these rules, and
the engine checks them again on the result:

- **One bounded run.** One non-interactive run per reviewer session, limited by
  `session.timeout_seconds`. A run that does not finish in time gives no usable
  result.
- **Read-only.** The run is set up so that the agent reads the repository and
  does not change it or the pull request. The generic prompt also tells the
  agent that it is a read-only reviewer.
- **Schema-validated result.** A result that does not match the schema is
  unusable. Whether it gets a fresh session, up to
  `session.reviewer_run_max_attempts`, depends on its code: a Codex result
  that cannot be read (`review_result_invalid`) does, a Claude Code result
  message that does not decode (`claude_result_invalid`) ends the review at
  once (see [troubleshooting](../runbooks/troubleshooting.md#reviewer-output)).
- **No GitHub token.** The run receives no GitHub token. Only the engine's own `gh`
  calls receive one. See [secrets](../safety/secrets.md).
- **No pohunek identity.** The variables that bind a call to a pohunek session
  are removed from the environment of the run.

The output is also bounded. A result larger than `limits.result_max_bytes` is
rejected, and each finding and summary is bounded by the `limits` keys.

## Agent profiles

A pohunek **agent profile** is the named way a session starts an agent on a
host. autoreview does not replace the agent runtime. It creates one profile for
each reviewer, on top of the official pohunek runtime package for the agent:
Claude Code for `claude-structured`, the Antigravity CLI (`pohunek.runtime.agy`)
for `agy-structured`, Codex for `codex-envelope`. The runtime package must
already be installed on the review host.

`autoreview validate` prints the profiles the policy needs.
[`autoreview profiles install`](../../cli.md#autoreview-profiles-install) writes
one of them, with the adapter it starts, for the pohunek daemon of the machine it
runs on. The adapters are embedded in the autoreview binary, so the release
attestation of the archive covers them and an upgrade brings the new adapters:
run the command again with the same flags after each upgrade. The profile it
writes is the profile that `render_profile.py` (below) writes from a base profile
with the same package pin and no `[env]` entries; a test of each adapter and a
test of autoreview compare both with the same golden file under
`adapters/<agent>/tests/`. The command marks the profile as its own and never
overwrites a profile without that mark unless `--replace` is given; pohunek may
repin the package of a marked profile without making it foreign.

What keeps a profile written by the command read-only, beyond the adapter rules
below:

- A Claude profile passes `--permission-mode plan`, never `default`. Claude
  Code keeps plan mode's block on the edit tools in print mode, and only an
  approved plan lifts it, which a print-mode run cannot give. Its built-in
  read-only commands, read-only `git` among them, run without approval in every
  mode. Any other shell command runs only when an allow rule in the Claude user
  settings of the daemon user approves it, or, where Claude Code's auto mode is
  available, when the auto-mode classifier approves it. Keep the allow rules to
  read-only commands, and set `useAutoModeDuringPlan` to `false` in those user
  settings, so that every other command is denied (#243).
- Its `[env]` table is empty, so no variable is copied from another profile.
  The agent runs with the daemon's environment (pohunek's allowlist of session
  variables) and its default config home (`~/.claude`, `~/.codex`); a profile
  for a second subscription or with telemetry settings is written with
  `render_profile.py` from a base profile instead. Of the base profile's
  `[env]`, `render_profile.py` copies only the telemetry keys (names that start
  with `OTEL_`, and `CLAUDE_CODE_ENABLE_TELEMETRY` for Claude) and the config
  home of the runtime (`CLAUDE_CONFIG_DIR` for Claude, `CODEX_HOME` for Codex).
  It drops every other key and prints the dropped names, never their values, on
  stderr. With `CLAUDE_CONFIG_DIR`, the Claude user settings of the previous
  bullet (allow rules, `useAutoModeDuringPlan`) are the ones in that directory.

### The Claude adapter

The adapter for `claude-structured` lives in `adapters/claude/` and uses only
the Python standard library (Python 3.11 or newer). It has two parts:

- `claude-adapter` is the program a profile starts. It runs under `python3 -I`
  (its first line is `#!/usr/bin/env -S python3 -I`). It reads one request that
  pohunek writes into the session, runs Claude Code once in print mode with
  `--setting-sources user`, `--strict-mcp-config`, `--no-session-persistence`
  and, for a structured request, `--json-schema`, and prints one result line
  that carries the exit code and the output of the run, and the field `checked_checkout` with the
  checkout it checked (`base` or `head`). The Claude Code run gets the session
  environment without the pohunek session identity variables, the GitHub token
  variables (`GH_TOKEN`, `GITHUB_TOKEN`, `GH_ENTERPRISE_TOKEN`,
  `GITHUB_ENTERPRISE_TOKEN`), `MATRIX_ACCESS_TOKEN` and every `AUTOREVIEW_`
  variable. The adapter then stays alive so that the coordinator can read the
  result before it removes the session. The engine refuses a result line
  without a `refusal` whose exit code is not 0 as `review_wrapper_invalid` and
  logs the end of its stderr with it, when it has one (see
  [troubleshooting](../runbooks/troubleshooting.md#claude-code-failed)). A line
  without a `refusal` whose protocol is `autoreview-claude/v1` and whose
  `checked_checkout` is not the pipeline's checkout is
  `review_adapter_outdated` instead, whatever its exit code. A line of that
  name in mode `text` is `review_adapter_outdated` too, with or without a
  `refusal`: only an adapter that ran the request as a plain prompt writes it.
  So is a line under `claude-otel-noninteractive/v2`, the result name of the
  adapters from before the request protocol, whatever it holds.
  A line whose Claude Code result message has `is_error`, subtype `success`
  and `api_error_status` 429 is `reviewer_usage_limited`, whatever its exit
  code (see [troubleshooting](../runbooks/troubleshooting.md#reviewer-usage-limit)).
  Before and after the run it checks the review checkout against the trusted
  lines of the request (`- Trusted head SHA:`, `- Trusted base SHA:`,
  `- Trusted checkout:`), as the [Codex adapter](#the-codex-adapter) does, with
  local read-only git calls only. A `base` checkout gets the Codex base checks:
  clean work tree, both trusted commits present, `HEAD` neither the head nor a
  commit that contains it, the trusted base `HEAD` or an ancestor of it, and the
  same `HEAD` after the run. A `head` checkout needs `HEAD` to be the trusted
  head. A request without the checkout line is
  checked as `head`, with the head SHA of its `Head SHA:` line. A refused
  checkout prints only one result line, with exit code 64, no Claude Code
  output, the reason in `stderr_base64` and the field `refusal`:
  `head_unavailable` when the head commit is not in the repository (the engine
  stops the review with `review_head_unavailable`, without a fresh session), or
  `checkout_invalid` (the engine reads `review_result_invalid`, logs the
  message as its reason and starts a fresh session). A refusal before the run
  starts no Claude Code; a refusal after it drops Claude Code's output. See
  [troubleshooting](../runbooks/troubleshooting.md#head-commit-unavailable).
- `render_profile.py` writes a profile from a base Claude profile. It copies the
  runtime package pin, the arguments and the allowed environment keys (see
  [agent profiles](#agent-profiles)) of the base profile,
  refuses an argument that the adapter controls (`--print`, `--output-format`,
  `--settings`, `--setting-sources`, `--strict-mcp-config`, `--json-schema`,
  `--resume`, `--continue` and their short forms), and sets the model and the
  effort level of the new profile. The profile also turns off resuming and disables prompt-box
  detection, because the adapter reads its input without rendering one.

The empty detection manifest (`rules = []`) is deliberate. The Claude runtime
declares pohunek's `screen_idle` input readiness, which waits for an idle rule
on a screen region. An override manifest without one makes pohunek fall back to
`bracketed_paste` readiness: the request is written once the adapter's terminal
accepts a paste, which is what the adapter needs. `pohunek doctor` therefore
lists an installed Claude profile as a warning (check `agent_profile_<name>`),
and `pohunek service check` and the upgrade preflight list it under
`profile_warnings` with the code `profile_without_screen_readiness`. The
warning is expected and needs no change. Do not add the `prompt_box_body` idle
rule that pohunek suggests: the adapter draws no prompt box, so the rule never
matches and every session start would wait for input that is never written.

Read-only is enforced by the renderer as an allowlist for the permission mode
and a refusal list for everything that widens access. The base profile must set
`--permission-mode` exactly once, to `plan` or `default`; any other value
(`acceptEdits`, `auto`, `dontAsk`, a bypass mode) and a missing mode are
refused. It must not carry any of `--dangerously-*`, `--allow-dangerously-*`,
`--add-dir`, `--agents`, `--allowedTools` and `--allowed-tools`,
`--disallowedTools` and `--disallowed-tools`, `--tools`, `--mcp-config`,
`--plugin-dir`, `--plugin-url`, `--permission-prompt-tool`
and `--permission-prompts`, with or without `=value`.

A Claude review run loads no MCP server. The adapter passes `--strict-mcp-config`
and no `--mcp-config`, so Claude Code skips the servers of `~/.claude.json` (user
and local scope), of plugins and of a `.mcp.json` in the review checkout. Print
mode shows no approval prompt for a `.mcp.json` server, so the flag is what keeps
out one that a `checkout: head` pull request adds. With a managed
`managed-mcp.json` on the review host, Claude Code exits at startup when it gets
`--strict-mcp-config` (see
[managed MCP](https://code.claude.com/docs/en/managed-mcp)), so every Claude
review run on that host fails closed with the exit status of Claude Code; remove
the file or use Codex on that host.

A Codex run passes `--ignore-user-config`, so no MCP server of the Codex user
config loads. Codex 0.167.0 reads a `.codex/config.toml` in the checkout (MCP
servers, sandbox, approval policy, hooks) only for a trusted project, and only
the user config (ignored), the system config `/etc/codex/config.toml`, managed
configuration or a `--config` argument can mark a project trusted, never a file
in the checkout (`codex-rs/config/src/loader/mod.rs` at tag `rust-v0.167.0`).
Do not mark a review worktree or its repository trusted in the system or
managed configuration. Codex reads the `AGENTS.md` files of the checkout as
instructions unless the project is marked untrusted, so the adapter passes
`project_doc_max_bytes=0` and Codex reads none (`codex-rs/core/src/agents_md.rs`).
The prompt tells the reviewer to read the guidance from the trusted base.
Codex 0.167.0 also loads the repository skills of the checkout without host
trust: `.agents/skills/` and `.codex/skills/` of every directory from the
project root to the working directory, through folder links
(`codex-rs/ext/skills/src/host_roots.rs`, `loader/host.rs`). Every turn lists
them in the available-skills catalog, and a prompt that names a skill gets its
whole `SKILL.md` as instructions (`codex-rs/core/src/session/turn.rs`). The
adapter passes `skills.include_instructions=false`, which drops the catalog
only. On a `checkout: head` run it therefore compares those folders on disk
with the trusted base tree before Codex starts and again after the run (a
skill that the run leaves fails the run), without asking git's index, so
index flags, ignore rules and nested repositories hide nothing. It refuses the
run with `refused:repository_skills` when an entry there is a link or another
non-regular file, a folder or file that the base lacks (a `.git` entry too), or
a file whose mode or content differs from the base; a deleted skill is no
refusal (#454). No `features.skip_host_skill_discovery` is passed: the app
server that `codex exec` runs always installs a host skill provider, which
keeps discovery on (`codex-rs/app-server/src/extensions.rs`). A `checkout: base`
run reads the skills of the base branch. This is checked against Codex 0.167.0
only; autoreview does not pin a Codex version.

Configuration comes from the profile and a file next to the program, never from
a default in the code:

| Setting | Where | Meaning |
|---|---|---|
| Claude Code executable | `--claude-binary` of `render_profile.py`: written to the file `<wrapper>.claude-binary` next to the resolved wrapper, and passed as the first program argument | Absolute path. The file must be a regular file owned by the current user and not writable by the group or others. A missing or invalid file, or a first argument that differs from the file, stops the run with a message. |
| Input limit | `--maximum-input-bytes` | The largest request, and the largest schema, that the adapter accepts. |
| Model and effort | `--model`, `--effort` | `--effort` is one of `low`, `medium`, `high`, `xhigh`, `max`. |
| Detection manifest | `--manifest-name` | Name of the manifest that `render_profile.py` writes next to the profile. |
| Telemetry and config home | `env` table of the base profile | Optional. Only `OTEL_*`, `CLAUDE_CODE_ENABLE_TELEMETRY` and `CLAUDE_CONFIG_DIR` are copied; every other key is dropped and its name printed on stderr. Without them the run has no telemetry and uses `~/.claude`. |

The base profile must use `base = "claude"`. A bare `--version` call, which
pohunek uses to detect the runtime, gets no profile arguments and no profile
environment, only the launch `PATH`. The adapter therefore finds the Claude Code
executable through the file next to itself, never through the home directory,
the working directory or a `PATH` lookup, and prints the version line of that
executable. It runs the executable with the environment of a review run,
without the variables listed above.

The tests of the adapter are in `adapters/claude/tests` and run with
`scripts/gates adapters`. They use fake executables only. The protocol names
are in [wire names](#wire-names).

### The agy adapter

The adapter for `agy-structured` lives in `adapters/agy/` and uses only the
Python standard library (Python 3.11 or newer). It starts the Antigravity CLI
(`agy`) once in print mode and returns Gemini output in the same artifact as
the Claude adapter. It has the same two parts as the Claude adapter:
`agy-adapter`, the program a profile starts, and `render_profile.py`, which
writes a profile from a base `agy` profile.

**The run.** The adapter reads one request, a JSON envelope under
`autoreview-agy/v1`, and starts `agy` with the profile's `--model` and
`--effort`, then `--sandbox --settings <permission rules>
--disable-slash-commands --input-format stream-json --output-format stream-json
--json-schema <schema>`. `--print` takes its prompt only from its argument, never
from stdin, so the prompt goes on stdin as one stream-json `user` event; the
adapter closes stdin, reads the single `result` event of the stream and reports
it as the envelope that `--output-format json` prints. `--mode plan` is not
passed: agy ignores it while `--disable-slash-commands` is set and warns about
it. The profile may carry only one `--model` and one
`--effort`: the adapter refuses every other argument, among them `--mode`,
`--dangerously-skip-permissions`, `--add-dir`, `--settings`, `--json-schema`,
`--remote-agent`, `--resume` and `--continue`, before it reads the request.
`--print-timeout` is not used; `session.timeout_seconds` bounds the run. The
model name may hold spaces and parentheses
(`[A-Za-z0-9][A-Za-z0-9 ._()-]*`, at most 100 characters), and `--effort` is one
of `low`, `medium`, `high`, `xhigh`, `max`. Use the model id without an effort
suffix, such as `gemini-4-hydrogen`: agy refuses an id that carries the effort
(`gemini-4-hydrogen-low`) together with `--effort`, and refuses `--effort` with
a display name such as `Gemini 4 Hydrogen`. The adapter refuses an `agy` older
than 1.5.13, the oldest release that the runtime package supports, with the
refusal `version_unsupported`, which the engine maps to
`review_adapter_outdated` and does not retry with a fresh session.

**Read-only.** agy documents its own enforcement in print mode only in part, so
the run is held by several layers and fails closed:

1. `--sandbox`, which is meant to limit the network and the writes of shell
   commands. It is a no-op on a host without an operating-system sandbox. Every
   shell command is denied by the rules of item 3, so the sandbox is a second
   layer only.
2. `--disable-slash-commands`, which stops skill expansion from the checkout.
   With it agy ignores `--mode plan`, so the adapter does not pass it.
3. `--settings` with permission rules: the allow list is empty, and
   `command(*)`, `download_url(*)`, `execute_url(*)`, `mcp(*)`, `read_file(*)`,
   `read_url(*)` and `write_file(*)` are denied outright, which covers every
   action of agy's permission engine. No shell command or file read is allowed,
   because a prefix rule could match a compound command (`;`, `&&`, a pipe,
   `$(...)`) and a `read_file` rule names no path bound, so a prompt-injected
   model could read a file outside the worktree, such as the agy credential in
   the daemon user's home, and quote it in a finding that the engine publishes.
   A live run on agy 1.5.17 showed the deny rules refusing `read_file` of a path
   inside and outside the worktree, shell commands (`grep`, `find`, `curl`, `id`)
   and file writes, with `Permission denied ... Matches user-configured deny
   rule` in the model's tool result and a run that still exits 0. The web search
   tool (`search_web`) is not an action of the engine and ran despite the rules:
   it cannot be denied (see the residual risk). The reviewer does not need a shell command to read the change:
   the adapter reads the diff itself and appends it to the prompt (see "The
   change" below).
4. Workspace trust is never granted: the adapter writes no `trustedWorkspaces`
   entry and passes none.
5. A checkout that holds project configuration that agy loads as code or tool
   servers is refused before the run with the refusal `project_config`. The
   scan runs again after the run, behind the clean-tree check of item 7,
   so an entry that the run itself leaves fails the run as `checkout_invalid`.
   The adapter walks the worktree on disk, without git's index
   and without following links, and refuses an entry named `hooks.json`,
   `mcp_config.json`, `plugins`, `plugins.json`, `skills.json` or `agents` in a
   folder `.agents`, or `settings.json`, `hooks.json` or `mcp_config.json` in a
   folder `.gemini`, at any depth, comparing names without case. A link named
   `.agents` or `.gemini` is refused at any depth, because the walk does not
   enter it and agy would. Rule files (`AGENTS.md`, `GEMINI.md`,
   `.agents/rules/`) and skill folders (`.agents/skills/`) are text instructions
   and are not refused.
6. Only `checkout: base`. The policy refuses an `agy-structured` pipeline with
   `checkout: head`, and the adapter refuses a request whose
   `- Trusted checkout:` line is not `base`, because agy reads `AGENTS.md` and
   `GEMINI.md` from its working directory, and only the trusted base may supply
   them.
7. The checkout checks of the Claude adapter, before and after the run: both
   trusted commits present, `HEAD` neither the head nor a commit that contains
   it, the trusted base `HEAD` or an ancestor of it, a clean tree and the same
   `HEAD` after the run. The clean check also counts ignored files, so a write
   to an ignored file fails the run. A refused checkout prints one result line
   with exit code 64, the reason in `stderr_base64` and the field `refusal`
   (`head_unavailable`, `checkout_invalid`, `project_config`,
   `version_unsupported` or `diff_too_large`), and no agy output.
8. The environment rules below.

The residual risk is a call that the permission rules do not cover. The web
search tool is one: it ran in the live check although every action of the
permission engine was denied, so the model could put text of the diff or of the
request into a search query. Hooks and plugins that the daemon user installed in
`~/.gemini` also run, and a checkout's `.agents/mcp_config.json` started its
server in an untrusted run, which is why item 5 refuses it. The checks above do
not see such a call afterwards (see the
[threat model](../safety/threat-model.md)). The diff and the commit messages
that reach the model are controlled by the pull request, so run the reviewer on
a host and account that hold nothing else.

**The change.** The reviewer has no shell command, so it cannot run `git diff`.
The request carries a trusted line `- Trusted diff base SHA:`, the trusted base
for a first review and the trusted previous head for an incremental one. After
the checkout checks the adapter runs `git diff --no-ext-diff --no-textconv
<diff base>...<head>` itself and appends the output to the prompt as one JSON
string under `Pull request diff (untrusted JSON string):`, so no diff text
starts a line of the prompt. The reviewer sees the diff alone, with no file
tool and no shell command, so it reviews without the surrounding code. The
shipped generic prompt (`prompts/generic.md`) tells a reviewer to run `git show`
for repository guidance; the request of an agy reviewer says to ignore such
instructions, and a pipeline prompt for agy should not ask for git commands. A
diff of
more than 262144 bytes is refused with the refusal `diff_too_large`, which is
`review_diff_too_large` and is not retried, because a reviewer that saw only
part of the change could approve the rest. The incremental range is used only
when it holds the pull request's own later changes. When the previous head is
not in the checkout, or is not an ancestor of the head (the history was
rewritten, for example by a force push), or the base branch was merged into the
pull request since then (the merge base of the base and the head moved), or the incremental diff
is over the limit, the adapter shows the whole change from the base instead and
leads the diff with an adapter note. Only a whole change over the limit is
refused. A base that is not in the checkout is refused with `checkout_invalid`,
which the engine retries, and so is a checkout whose `HEAD` is not the base or a
descendant of it. A head that is not in the checkout is `head_unavailable`. The empty folders that agy
leaves are not trusted either: a `.agents/agents` folder that appears during the
run is `checkout_invalid` (the run left it, a retry is fine), while one that the
repository carries before the run is `project_config`.

**The result.** The result line is the one of the Claude adapter, under
`autoreview-agy/v1`, with `mode` `structured`, the exit code, the base64 stdout
and stderr of agy and `checked_checkout`. The stdout of a successful run is one
JSON envelope. The engine reads it strictly: `status` must be `SUCCESS`,
`structured_output` must be the review artifact, and `response`, when it parses
as JSON, must equal `structured_output`. Fields it does not know (`usage`,
`duration_seconds`) are ignored. The artifact has the repository, the pull
request number, the head SHA, the summary, the findings with their `blocking`
flag and `category`, and one verdict per prior finding in `prior_findings`, as a
Claude artifact has; the engine runs the same verdict check and the same
`limits` checks on it. A stderr that is not empty is allowed for an exit code of
0, because soft-denied tool calls write notices there.

The engine maps what it refuses to these codes:

- An envelope that is not a finished structured run, a `response` that
  disagrees with `structured_output`, or a repeated or case-variant key is
  `agy_result_invalid`, which gets a fresh session.
- An exit code other than 0 is `review_wrapper_invalid` with the end of the
  stderr in the log. The engine reads no usage limit from agy output.
- The refusal `head_unavailable` is `review_head_unavailable`, the refusal
  `project_config` is `review_project_config_refused` and the refusal
  `version_unsupported` is `review_adapter_outdated`, and the refusal
  `diff_too_large` is `review_diff_too_large`; none of them gets a fresh
  session. Any other refusal is `review_result_invalid`.
- A result line whose `checked_checkout` is not the pipeline's checkout is
  `review_adapter_outdated`.

**Environment.** The run gets the session environment without the pohunek
session identity variables, the GitHub token variables, `MATRIX_ACCESS_TOKEN`
and every `AUTOREVIEW_` variable; the variables of the runtime package, such as
the one that turns off the auto-update, reach it. The agy credential lives in
the home of the daemon user (`~/.gemini/`), so the account that signs in there
is the account that runs the reviews. The adapter does not cap what agy writes:
it collects the whole stdout and stderr of the run in memory before it prints
the result line. Only what the engine reads is bounded, by
`session.output_max_bytes` and by `limits.result_max_bytes`.

**The verifier.** `agy-structured` cannot be the verifier: the verifier stays
`claude-structured`. A pipeline of `agy-structured` reviewers may name a Claude
verifier.

Profile and settings follow the [Claude adapter](#the-claude-adapter): the
executable path is read from the file `<wrapper>.agy-binary` next to the
resolved wrapper, which a bare `--version` call also uses; the base profile must
use `base = "agy"`; `render_profile.py` copies only `OTEL_*` keys from its
`[env]`, names every other key on stderr and refuses any source argument other
than `--model` and `--effort`. The profile turns off resuming and writes the
empty detection manifest, because the adapter renders no prompt box, so
`pohunek doctor` lists it as a warning (check `agent_profile_<name>`, about the
missing idle rule on a screen region) as it does a Claude profile. The tests of the adapter are in `adapters/agy/tests` and use fake
executables only.

### The Codex adapter

The adapter for `codex-envelope` lives in `adapters/codex/` and uses only the
Python standard library (Python 3.11 or newer). It runs only on Linux: it needs
`PR_SET_CHILD_SUBREAPER` to end the processes that a run leaves, and exits with
status 64 on a host without it; from 0.6.0 on (#513), `autoreview profiles
install --agent codex` refuses such a host, a Mac for example, with
`profile_agent_unsupported`. It has two parts:

- `codex-adapter` is the program a profile starts. It runs under `python3 -I`.
  Before it reads the request it sets the fixed terminal title
  `autoreview codex adapter` (OSC 0), never on a bare `--version`. The Codex
  runtime declares pohunek's `manifest_idle` input readiness: pohunek writes the
  request only after the Codex detection manifest reads idle from the screen
  or the terminal title, and any non-blank title that does not start with a
  spinner glyph reads idle (`osc_title_idle`). The adapter draws nothing else,
  so without the title pohunek refuses the start with
  `session_input_not_ready`. The readiness gates only that first write: a
  later title, from `codex exec` or anything else in the session, does not
  affect the run, because the engine sends no further input and does not read
  the session state, only the output.
  It reads one request that pohunek writes into the session and checks the
  review checkout before it starts Codex. The request names the checkout in
  the trusted line `- Trusted checkout: base` or `head`; a request without the
  line is checked as `head`, and a second line or another value stops the run.
  - `head`: `HEAD` must be the trusted head SHA of the request, the work tree
    must be clean and the trusted base commit must be present.
  - `base`: the work tree must be clean, the trusted base and head commits must
    be present, `HEAD` must be neither the trusted head nor a commit that
    contains it, and the trusted base must be `HEAD` or an ancestor of it. Pohunek
    starts the worktree at the fetched base branch tip, which is the trusted base
    or a descendant of it; after a force push of the base branch the run is
    refused.
    The adapter reads only the local repository: no network, no write (its git
    calls run with `--no-optional-locks`, so `git status` leaves the index
    alone). The read-only Codex sandbox cannot fetch, so the head commit must
    already be in the repository: the session start fetches it with pohunek
    0.43.0 or later, an older pohunek fetches only the base branch (see
    [troubleshooting](../runbooks/troubleshooting.md#codex-checkout-refused)). The
    request tells Codex that the worktree is the base and to read the change
    with `git diff <base>...<head>` and `git show <head>:<path>`.

  It runs `codex exec` once with `--sandbox read-only`,
  `approval_policy="never"`, `project_doc_max_bytes=0`,
  `skills.include_instructions=false`, `--ignore-user-config`,
  `--ignore-rules`, `--ephemeral` and an output schema. It checks the report (status `completed`,
  the reviewed head, a blocking flag on every finding, well-formed prior
  findings, the result limit) and prints it as one frame,
  `[autoreview-codex/v2 <nonce> result:<base64>]`, followed by the line
  `[autoreview-codex/v2 <nonce> exited with status N]` (the markers of an older
  engine's request, see [wire names](#wire-names)). Codex reads the prompt
  without the nonce line. The Codex run gets
  the session environment without the variables that the Claude adapter drops
  (see above).
  When Codex exits, the adapter ends every process that the run left before
  it prints a marker: it is their reaper (`PR_SET_CHILD_SUBREAPER`), so a
  process that forks twice or starts its own session stays below it. The
  adapter's children get `SIGTERM`, every process still left gets `SIGKILL`
  after 2 seconds (a deeper descendant gets only `SIGKILL`), and the adapter
  stops copying Codex's stderr. So nothing that the run started can append to the
  output once the nonce is in it, apart from a process that the run had another
  service start (see [threat model](../safety/threat-model.md) row 19).
  The adapter then stays alive for the retention time, so that the coordinator
  can read the output before it removes the session.
  The engine reads the output as finished once its last line, read up to the
  current end of the output, is an exit line of `autoreview-codex/v1` or `v2`,
  or the one of an adapter older than `autoreview-codex/v3`, which ends the run
  with `review_nonce_mismatch`; an exit line that the Codex transcript quotes
  before the end does not finish it, and one without the request's nonce at the
  end ends the run with `review_nonce_mismatch`.
  The adapter exits with the status of
  Codex, or with status 64 when the request's trusted lines, the checkout check
  before or after the run, or the report fail. Codex's stderr goes on to the
  session output as it arrives; the adapter keeps its last 64 KiB. When Codex
  exits with a status other than 0, the line
  `[autoreview-codex/v2 <nonce> reason:<base64>]` comes right before the exit line,
  with the reason that the engine logs next to `review_result_invalid` (see
  [troubleshooting](../runbooks/troubleshooting.md#codex-program-failed)). A
  refusal after the run prints the same line with its own message,
  `codex-adapter: <reason>`, before the head marker of a missing head.
  After the run the checkout gets
  the same check again, and a base checkout must still be at the `HEAD`
  recorded before the run.
  A refused checkout prints `codex-adapter: <reason>`, no result frame and the
  exit line with status 64, and the adapter stays alive for the retention time
  as after a run. The engine reads that output at once as
  `review_result_invalid` (see
  [troubleshooting](../runbooks/troubleshooting.md#codex-checkout-refused)).
  When the head commit is not in the repository, the line
  `[autoreview-codex/v2 <nonce> refused:head_unavailable]` comes right before the
  exit line, and the engine stops the review with `review_head_unavailable`
  without a fresh session.
  A `head` checkout whose skill folders on disk differ from the trusted base
  (see [the Claude adapter](#the-claude-adapter) section) gets the
  line `[autoreview-codex/v2 <nonce> refused:repository_skills]` right before
  the exit line, before Codex starts, or after the run when the run left such
  a skill (then after the reason line). The engine stops the review with
  `review_head_skills_refused` without a fresh session, and nothing is
  published.
  An invalid argument, Codex path file or input frame, or a host without
  Linux's `PR_SET_CHILD_SUBREAPER`, stops the adapter before that: it prints
  the reason and exits with status 64 at once, without the exit line.
- `render_profile.py` writes a profile from a base Codex profile. It copies the
  runtime package pin and the allowed environment keys (see
  [agent profiles](#agent-profiles)) of the base profile, and turns off
  resuming.

The report has the fields `findings`, `summary`, `tests`, `status`,
`reviewed_head_sha` and `prior_findings`. A finding has `severity`,
`confidence`, `blocking`, `path`, `line`, `title`, `body` and `category`. The
output schema of Codex lists every property as required, so the adapter's
schema makes `category` a string or `null`. The adapter removes a `null`
one before it hands the report to the engine, and removes every category unless
the request names `autoreview-codex/v3`, so an engine of an older name gets the
report it always got. A prior finding
verdict has `key`, `status` (`fixed`, `still_open` or `answered`), `note` and
`relies_on`, as in the Claude result. The engine reads both fields and refuses
a report without them (`review_adapter_outdated`).

Read-only is fixed in the adapter: the arguments above are not configurable, and
the adapter accepts exactly the six arguments that the renderer writes, no
more, followed only by what pohunek's Codex hook handlers append to every Codex
launch, profile sessions included: at most one `--no-daemon` and, from the
`codex-launch-hook-v1` handler of the Codex package 1.11.0 on, at most one
`-c hooks=<inline table>`, in either order. The adapter drops both:
`--no-daemon` keeps an interactive Codex off the shared app-server daemon, and
`codex exec` always runs its app-server in its own process and has no such
option; the hooks override registers pohunek's hooks for an interactive Codex,
while the adapter runs Codex with `--ignore-user-config` and reports through its
own terminal title. Any other `-c` key is refused. The renderer is an allowlist for the arguments of the base profile: it
accepts these spellings, each setting at most once, and drops them because the adapter passes them itself. Every other
argument is refused, among them any other sandbox mode or approval policy,
`--dangerously-bypass-approvals-and-sandbox`, `--approve-for-me`, `--add-dir`,
`--cd`, `--profile`, `--model` and every other `--config` key.

- Sandbox: `--sandbox read-only`, `--sandbox=read-only`, `-s read-only` and
  `-s=read-only`.
- Approval policy: `--config` or `-c`, with the value as the next argument or
  after `=` (`--config=...`, `-c=...`), and the value `approval_policy="never"`
  or `approval_policy=never`.

Configuration comes from the profile and a file next to the program, never from
a default in the code:

| Setting | Where | Meaning |
|---|---|---|
| Codex executable | `--codex-binary` of `render_profile.py`: written to the file `<wrapper>.codex-binary` next to the resolved wrapper, and passed as the first program argument | Absolute path. The file must be a regular file owned by the current user and not writable by the group or others. A missing or invalid file, or a first argument that differs from the file, stops the run with a message. |
| Input limit | `--maximum-input-bytes` | The largest request that the adapter accepts. Every reviewer request carries the pull request's title and description (up to `limits.max_issue_characters` characters), a re-review request also carries the prior findings and the discussion (bounded by `limits.max_discussion_characters`), and with `intent_check: issues` every request carries the closed issues (bounded by `limits.max_issue_characters`), so the limit must cover them. Both limits count characters, not bytes. |
| Result limit | `--maximum-result-bytes` | The largest report that the adapter prints. |
| Retention | `--maximum-retention-seconds` | How long the adapter stays alive after the result, so that the coordinator can read it. |
| Model and reasoning effort | `--model`, `--reasoning-effort` | `--reasoning-effort` is one of `low`, `medium`, `high`, `xhigh`. |
| Telemetry and config home | `env` table of the base profile | Optional. Only `OTEL_*` and `CODEX_HOME` are copied; every other key is dropped and its name printed on stderr. Without them the run has no telemetry and uses `~/.codex`. |

The base profile must use `base = "codex"`. A bare `--version` call gets no
profile arguments and no profile environment, only the launch `PATH`, so the
adapter finds the Codex executable through the file next to itself, never
through the home directory, the working directory or a `PATH` lookup, and prints
the version line of that executable. It runs the executable with the environment
of a review run, without the variables that the Claude adapter drops.

The tests of the adapter are in `adapters/codex/tests` and run with
`scripts/gates adapters`. They use fake executables only. The marker names are
in [wire names](#wire-names).

The `agent_profile` key of a reviewer names the profile that its sessions start
with. The profile must exist on every review host that runs the reviewer.

## Finding prefixes

Every reviewer has a `finding_prefix`, one uppercase letter, unique across the
policy. The prefix becomes the first letter of every finding id the reviewer
produces, so findings from different reviewers stay apart in the body, in the
notifications and in the verifier claims.

```yaml
reviewers:
  opus:
    protocol: claude-structured
    agent_profile: autoreview-opus
    label: Opus
    finding_prefix: O
  sonnet:
    protocol: claude-structured
    agent_profile: autoreview-sonnet
    label: Sonnet
    finding_prefix: S
  codex:
    protocol: codex-envelope
    agent_profile: autoreview-codex
    label: Codex
    finding_prefix: X
```

The validation rules accept any uppercase letter, so a reviewer could take the
letter `P`. The engine uses `P` for the prior findings it publishes again (see
[incremental reviews](incremental-reviews.md)), so a reviewer with prefix `P`
can produce an id that is already in use. Choose prefixes other than `P`.

## Mixing models

Several reviewers in one pipeline give independent opinions on the same
change. Each reviewer runs its own session with its own agent profile, so the
reviewers can use different models, and different agents of the same protocol.
The published review still reads as one: a finding that several reviewers report
on the same path, line and severity appears once, labelled with every reviewer
(see [how it works](how-it-works.md#5-result-parsing-and-limits)).

```yaml
pipelines:
  core:
    reviewers: [opus, sonnet]     # two Claude models, same protocol
    incremental_reviewers: [opus] # cheaper re-review, see incremental reviews
    prompt: prompts/generic.md
    checkout: base
    project_sources: [manual]
    repository_review_rules: read
    verifier:
      reviewer: opus
      prompt: prompts/verifier.md
      escalate_severities: [critical]
      escalate_count: 3
```

Constraints on the mix:

- All reviewers of a pipeline use the same protocol. The prompt is written for
  one request and one result contract, and the engine combines the results of
  all reviewers in one step. A mixed pipeline fails validation with
  `all reviewers must use the same protocol`. Split the pipeline instead.
- `incremental_reviewers` is a subset of `reviewers`, and it has at least one
  member.
- The verifier must use `claude-structured`. Only that protocol carries the
  verdict schema that the verifier needs.
- A reviewer with `codex-envelope` or `agy-structured` cannot act as the
  verifier.
- A pipeline of `agy-structured` reviewers must use `checkout: base`; the policy
  refuses `checkout: head` for it with `agy-structured reviewers need checkout:
  base`.

## Why one pipeline uses one protocol

The engine combines the results of all protocols the same way: the decision,
the blocking flag, the settling of prior findings, the scope of an incremental
review and the notes hand-off do not depend on the protocol. Two differences
remain:

- **One protocol per pipeline.** The pipeline prompt is written for one request
  and one result format, and the engine combines the results of all reviewers of
  a pipeline in one step. A mixed pipeline fails validation with
  `all reviewers must use the same protocol`. Split the pipeline instead.
- **The verifier is `claude-structured`.** Only that protocol enforces the verdict
  schema the verifier needs (see [policy: verifier](../../policy.md#verifier)).
  A `codex-envelope` or `agy-structured` reviewer cannot be the verifier.

## Adding another agent later

autoreview ships exactly three protocols, and the policy
validator accepts only those three names. A new agent would need a new protocol,
and the design below is the outline that such a protocol would have to meet; the
[agy adapter](#the-agy-adapter) is the most recent one built to it.

1. **A run contract.** One non-interactive, read-only run per session, started
   through the agent's official pohunek runtime package, with a timeout.
2. **A request.** The trusted context (repository, pull request number, head SHA,
   base branch, review scope, prior findings) and the pipeline prompt, rendered
   the same way for every protocol. The pull request content is marked as
   untrusted; this includes its title and description, which every reviewer
   request carries as one line of JSON.
3. **A result.** A machine-checkable format with the reviewed head SHA, a summary,
   findings with severity, confidence, path, line, title and body, and the list of
   tests the agent ran. The engine must be able to reject anything that does not
   match exactly.
4. **Verdicts, when the protocol supports them.** One verdict per prior finding.
   A protocol without verdicts can run only in a pipeline that has no prior
   findings to settle, or it must add the verdicts first.
5. **A blocking flag.** The result carries it, as every protocol does.
6. **Environment rules.** No GitHub token, no pohunek identity variables, and
   bounded output.
7. **A profile installer.** Support for the new runtime in
   `autoreview profiles install`.
8. **Validation.** The new protocol name is added to the policy validator, and
   the pipeline rules above (one protocol per pipeline, verifier protocol) are
   checked for it.

The notifier design follows the same idea of a registry, see
[notifications](notifications.md#adding-a-backend).

## Related pages

- How the results of several reviewers are combined: [how it works](how-it-works.md#5-result-parsing-and-limits).
- Which decision a set of findings leads to: [decisions](decisions.md).
- The verifier and its verdicts: [verification](verification.md).
- Writing the prompt for a pipeline: [writing prompts](../guides/writing-prompts.md).
- Agent runs and untrusted input: [prompt injection](../safety/prompt-injection.md).
