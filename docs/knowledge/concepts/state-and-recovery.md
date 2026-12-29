---
type: Concept
id: concept/state-and-recovery
title: State and recovery
description: What the SQLite store keeps, how the single-engine lock and the discovery lock work, how reviews resume after a restart, the four retry layers (scheduler, step, session start and reviewer run), retention, backup-db and cleanup_manual.
source_kind: manual
intents: [debug, help, update]
---

# State and recovery

> **Status: after 0.7.0.** This page describes autoreview on `main` after the
> 0.7.0 release. A part that is not available names its open issue.

autoreview keeps all of its state in one SQLite file, `store.path` in
[config.yaml](../../configuration.md#store). A restart does not lose a review in
progress: the engine reads the file and carries on from the last step it finished.
This page describes what is stored, how the engine avoids two writers, which
retries happen at which layer, and what is deleted over time.

## What the store contains

The file holds eight kinds of data.

| Data | What it is for |
|---|---|
| Discovery state | The per-pull-request schedule (debounce, running, waiting for a retry, completed, failed), the last published decision of every pull request, the approval waits, and the candidates that were rejected, so that each rejection is reported once. |
| Reviews | One row per review: its identity, the frozen input (rule, pipeline, route, scope, prior findings, reviewers), its status (`queued`, `running`, `awaiting`, `completed`), its result, the approval decision and deadline, and its outcome. |
| Review steps | The output of each finished step of a review: the combined artifact, the discussion, the commentable lines, the publication plan, the rendered body, the GitHub publication, the publication time, and the verification. |
| Review state | The progress of each reviewer slot and of the verifier slot: the session identity, the run and start counters, the stored result, and the verification. |
| Step runs | How each run of a review step ended, with its retries and its duration, for the [statistics](../../stats.md#steps). |
| Finding outcomes | One row per published finding with what became of it, kept apart from the reviews, and per pull request with open outcomes the time of its last state read and how it ended; see [finding outcomes](finding-outcomes.md). |
| Finding signals | With `schedule.signal_check_interval_seconds`: per published finding the GitHub ID of its review, the ID of the finding in that review, whether the review requested changes, the reactions of the pull request author and the time of the last signal read; see [finding outcomes](finding-outcomes.md#signals-from-github). |
| Guidance data | With a `guidance` section, the category and the reviewer-written text of each published finding that has a category, and the guidance suggestions raised from them (`finding_categories`, `guidance_suggestions`). |

The database holds the published text of reviews and the finding excerpts that
refer to the repository. Protect it accordingly. Retention (below) limits how
long it keeps completed reviews. The finding text kept with a category lasts as
long as its finding outcome. A guidance suggestion keeps its own copy of the
text of the findings it counted, which lasts as long as the suggestion:
`store.outcome_retention_seconds` after the suggestion was raised, so up to
`guidance.window_days` longer than the outcomes it counted.

From 0.5.0 on the store is private to the user of the service. A new database
gets mode 0600, and `autoreview init` creates its `--dir` with mode 0700 when
the store lies inside it. `autoreview validate` refuses a store directory or
file that grants the group or other users any access, with
`configuration_invalid` naming `store.path` and the `chmod` that fixes each
path; it changes no mode itself.

## Single writer

Two engine processes must never run against one database. `autoreview serve`
takes an exclusive lock on a file next to the database when it starts. A second
`serve` on the same database fails with `engine_already_running` and exits. With
a [`metrics` section](../../configuration.md#metrics) it fails earlier, with
`metrics_listen_failed`, because the first `serve` holds `metrics.listen`.

Discovery has its own lock, on another file next to the database. A discovery
pass runs under that lock. The engine's own loop and `autoreview poll` both take
it, so a manual poll waits for a running pass instead of racing it. The wait lasts
at most `schedule.discovery_lock_timeout_seconds`, polled every
`schedule.discovery_lock_poll_ms`. A pass that cannot take the lock in time fails
and is retried on the next tick.

Within one process, SQLite runs writes one at a time on a single handle, so each
transaction is strictly sequential. The discovery state is read and written in
one transaction, together with the new review rows it creates.

## Resume after restart

`autoreview serve` ends by stopping its running reviews without marking them as
failed. A review keeps its status and its stored steps. On the next start the
engine finds every review in `queued` or `running`, and it resumes it:

- A step that already has stored output is not repeated. The stored output is read
  instead, so a publication that happened before the restart is not posted twice.
- A review that stopped after its review was posted to GitHub may find the pull
  request changed when it resumes: the review request answered by that review, a
  new head, another base branch, the pull request merged, closed or back in
  draft, or the label removed. It completes as published, without posting again,
  from its stored publication or, when the stop came before the publication was
  stored, from the review it finds on the reviewed head by the hidden marker;
  that lookup records the publication step. The new head or base branch then
  gets its own review. When neither exists, the review ends as superseded. A
  review dismissed on GitHub is not found, for example an approval that branch
  protection dismissed on a push: that review ends as superseded too. When the
  lookup itself fails, the review fails with the lookup's error code and a
  failed publication step.
- A review that waits for an approval keeps its first deadline. A restart does not
  extend the wait.
- A reviewer whose session was started before the restart is found by its name.
  The engine does not start a second session for it.
- A session started by an attempt that was given up is looked for and removed, so
  it cannot finish later and leave output behind.

Step names are part of the stored state. Renaming a step in a new release would
make a resumed review repeat that step, so the engine's step names are kept stable
across releases.

## Retry layers

There are four places where something is retried. Each has its own limit, and
they are not nested in a way that multiplies silently: each layer counts its own
attempts and stops when its limit is reached.

| Layer | What is retried | Limit | Result when the limit is reached |
|---|---|---|---|
| Step retry | A single GitHub read, a pohunek read or a similar step that failed for a transient reason | `schedule.step_retry_seconds` in total, with a backoff that starts at `schedule.step_retry_initial_seconds` and doubles up to `schedule.step_retry_max_interval_seconds` | The error is returned to the review. Permanent errors are never retried. Each retry is logged as `step failed, retrying` with the step, the code and `delay_ms`. A notification is never step-retried: it gets one attempt. With several credentials, each credential's search (discovery pass and review queue) gets one attempt; a failed one waits for the next pass or queue run. |
| Scheduler | A whole review attempt that failed with a retryable failure, such as a session that could not start, a pohunek request that failed or timed out, a base fetch that failed, or a GitHub request that failed | One automatic retry for each entry in `schedule.retry_delays_seconds` | `review_stopped` is raised, and the review waits for a manual `autoreview retry`. |
| Session start | Starting one reviewer session | `session.start_max_attempts`, waiting `session.start_retry_seconds` between them | The review attempt fails and goes to the scheduler. |
| Reviewer run | A reviewer whose run ended in `review_output_incomplete`, `review_output_invalid` (of a complete output), `review_wrapper_invalid`, `review_result_invalid` or `review_nonce_mismatch`; every other code ends the reviewer's runs at once | `session.reviewer_run_max_attempts` fresh sessions | The reviewer has no result, and the review fails. For the verifier, the claims are published unverified and the review goes on. |

These rules also apply to the layers:

- **Each start attempt gets its own branch.** A session start that fails leaves a
  branch behind. The next start uses another branch name, so it begins from the
  base again. The names are described in [how it works](how-it-works.md#4-sessions-per-reviewer).
- **A superseded attempt is not a failure.** When the head changes, the pull
  request is retargeted to another base branch, or the trigger stops asking, the
  attempt ends quietly. The pull request is reviewed again after the debounce
  time, with a new attempt number.
- **A fetched head of another commit is started again, within a bound.** A
  session start whose fetched `refs/pull/<n>/head` is at another commit than the
  trusted head (`pohunek_head_fetch_mismatch`) is planned again after the
  debounce, once for each entry in `schedule.retry_delays_seconds`, without a
  notice and without spending the scheduler's retries. The mismatch after the
  last entry stops the head with `review_stopped`.
- **A usage limit waits on its own delays.** A review that failed with
  `reviewer_usage_limited` is tried again after each delay of
  `schedule.usage_limit_retry_delays_seconds`, without spending the scheduler's
  retries; the limited attempt after the last delay stops it with
  `review_stopped`. Only the first limited attempt of a streak and the stop send
  a notice.
- **Both counts share one streak.** The consecutive runs of a head that failed
  with `pohunek_head_fetch_mismatch` or `reviewer_usage_limited` form its
  streak, and each count is the number of its own code in it. Neither code
  resets the other's count, and any other ending of a run ends the streak, so
  a head that alternates the two stops at the first bound it reaches. The
  schedule record of the head keeps both counts, so a restart, a pruned
  review, a retarget, a withdrawal that is listed again on the next pass and
  `autoreview retry` neither reset them nor count a run twice. A stopped head
  is withdrawn like a waiting one: a return on the next pass handles its
  stopping run again without a second notice, so a head that a streak, or a
  run's failure that is not retried, stopped stays stopped. One that spent its
  retries gets them again, as a waiting one does, and one that its route
  stopped before a run starts again. A retry by hand still starts after a
  withdrawal, or after a retarget away to a base branch that no run completed
  and back; a pass on the base branch of the published review ends the retry,
  and the head is stopped again. Both counts start again only on a new head or
  request, on any other ending of a run (a published review sets both to 0),
  and when a withdrawn record is still not listed on the next pass: it is
  dropped, and the head then starts both counts and its retries again.
- **A rule's author limit is read from the stored reviews.** A new start over a
  rule's `author_limit` waits for the window or is skipped (`author_limit_reached`).
  The count is the author's stored reviews of the window plus the starts of the
  same discovery pass, so a restart neither resets it nor counts a start twice.
- **A failure is notified once.** A pull request retargeted away from the base
  branch of a failed review and back before a new review runs gets no second
  notice for that failure. The review keeps its retry count: a review stopped
  by that failure stays stopped, and its retry is due one retry delay after the
  return. A review of the other base branch starts with its own retries. When
  it completes there, the head is still not reviewed on the base branch of the
  failed review: back there, the review stays stopped or waits for its retry.
  `autoreview review` shows the failed run as `handled_workflow` in the schedule
  record.
- **A dismissed approval is replaced.** A pull request retargeted back to a base
  branch whose review approved the head counts as reviewed there only while
  GitHub still shows that approval. When GitHub dismissed it, for example by the
  branch protection setting for stale approvals at the retarget, the head is
  reviewed again on that base branch, with a new attempt number.

A failure that is not in the retryable list is not retried by the scheduler. The
policy's notifications tell the user that the review stopped, and
[retry and recovery](../runbooks/retry-and-recovery.md) explains how to start it
again.

### Scheduler states

The scheduler keeps one internal state per pull request. The names below are not
CLI output:

| State | Meaning |
|---|---|
| `waiting` | A head was seen. The review starts after `schedule.debounce_seconds` of quiet time. |
| `running` | A review of this head is in progress. |
| `retry_wait` | The last attempt failed with a retryable failure, and the next attempt is due at a set time; or it failed with `reviewer_usage_limited` and waits for its next usage limit delay; or the review waits for a review host and is due on every pass. |
| `completed` | A published review covers the head, or the review finished. |
| `failed` | The attempts are used up, or the failure is not retryable. |

### Waiting for a review host

Finding a review host is not one of these layers, because it has no limit. A
review starts on a host only after a host's project list names its repository.
When a host the review may use fails that list (unreachable, a pohunek error,
a timeout) and no other host has the repository, no review started, so the
failure is an outage of the hosts and not of the review. Each skipped host is
still logged as `review host skipped`. The review is not given up and uses none
of `schedule.retry_delays_seconds`: it stays due, keeps its attempt number, and
is dispatched on the first discovery pass after a host answers again. No
`autoreview retry` is needed.

Each host outage is announced once, with the `review_stopped` event: the message
says that reviews wait for a review host, names the first waiting review and the
failed hosts, and ends with the host error code
(`Diagnostic: pohunek_request_failed.`). The announced hosts are stored with the
discovery state, so later passes, a push or `autoreview retry` of a waiting
review and a restart of the service do not announce the same outage again. A
host's outage ends on the first pass in which that host answers; its next
outage, or an outage of another host while a review still waits, is announced
again.

A review also waits when the
[`pohunek.host_state`](../../configuration.md#pohunekhost_state) rules held back
the only hosts that have the repository, with the code `host_state_ineligible`.
That wait is no outage: it is not announced, and it ends on the first pass in
which the state of a host that has the repository allows it. A host whose state
read fails as a pohunek call is a failed host, and its outage is announced as
above.

A due review asks its hosts in order until one serves the repository. When no
due review asked a host with a stored outage in a pass, the end of that pass asks the host once for its project
list, so a host that recovers while no review waits ends its outage, and its
next outage is announced again. The answer is logged as
`review host answers again`; a failure is logged at WARN as
`review host still unavailable` with the host error code. With no stored outage
no host is asked. While an outage is stored, a host that does not answer costs
one `pohunek.timeout_seconds` per pass, until it answers or leaves
`pohunek.hosts`.

The [review queue](notifications.md#review-queue) lists a review that waits for
a review host as `AI review waits for a review host: CODE`, with the host error
code, and `autoreview review` shows its schedule record with `awaits_host: true`.

A failure after a review started on a host (a session that could not start, a
lost session, a failed base fetch) keeps the retry budget of the scheduler row
above. A route error that the hosts answered is no outage: no host that answered
has the repository (`project_route_not_found`), or the host that serves it has it
twice (`project_route_ambiguous`). It fails through the scheduler and ends
`failed`.

## Cleanup of reviewer sessions

When a reviewer's output is stored, its session is removed. Removal is retried up
to `session.cleanup_max_attempts`, waiting `session.cleanup_retry_seconds` between
attempts. A session that cannot be removed in those attempts raises
`cleanup_manual`. The stored output is safe, so the review still completes.
A failed session stays stored until its `cleanup_manual` notice is sent, so a stop
before the notice retries the removal and reports the session after the restart.
A review that fails before it loads its slots still removes every stored session
and orphaned start, or reports it with `cleanup_manual`, before it completes as
failed. `cleanup_pending` clears only when no stored slot holds an open session or
an orphan.

A session left by a start attempt that was given up is tried once when the start
ends and removed with the same attempts when the reviewer finishes or the review
stops. Its start is recorded with the slot before the start is made, so a review
resumed after a restart still removes it, and `cleanup_manual` is raised for it
only after the last attempt.

To remove the session by hand, find it with the pohunek commands and remove it with
`pohunek session rm`. The notification names the session and its host. The runbook
[stale sessions and branches](../runbooks/stale-sessions-and-branches.md) gives the
steps. Removing a session leaves its review branch on the review host;
[`autoreview prune-branches`](../../cli.md#autoreview-prune-branches) removes such
branches.

## Retention

Three retention periods bound the store, and each is applied during the discovery
passes:

| Key | Removes | Why |
|---|---|---|
| `store.review_retention_seconds` | Completed reviews whose last update is older than this; their counts move to the daily statistics rollup, which has no retention | Their steps are no longer needed to resume anything |
| `store.published_retention_seconds` | Published decisions older than this | A published decision is the baseline of the next incremental review. Older baselines are not used. |
| `store.outcome_retention_seconds` | Finding outcomes whose last change is older than this, with their categories and finding text, the guidance suggestions made before this, their signals, and the state reads of pull requests older than this; a failed prune logs `finding outcome pruning failed` and the next pass tries again | They outlive the reviews, to measure review quality over a longer time ([finding outcomes](finding-outcomes.md)) |

Two consequences follow from the retention periods:

- An incremental review needs the stored result of the baseline review, which
  holds its prior findings. If that result has been removed, the review widens
  to a full review (see
  [incremental reviews](incremental-reviews.md#full-or-incremental)).
- A notes hand-off reminder reads the published decision, so the reminder period
  must be shorter than `store.published_retention_seconds`. The configuration
  validator also checks this, see [configuration](../../configuration.md#store).
  It reads the pull request with the credential stored with the review; once the
  review is removed after `store.review_retention_seconds`, the serving
  credential reads it (see
  [GitHub identity](github-identity.md#what-a-credential-is)).

Before it removes a completed review, the prune reads its row, its step runs,
for a published review its plan and its reviewer slots (`slot/<id>`), and for a
review with a verification its `verification` step and, when the verification
finished, its `artifact/combined` artifact. It adds their counts to the
statistics rollup in the same transaction. To count the time from a review
request once, it also reads every other review of each pull request it prunes
from, kept or not, and the `request_id` rows of the rollup of every day, one
per review request whose first publication was pruned. A review, step run, plan,
slot, verification or combined artifact among them that does not decode stops
the prune: nothing is removed, every discovery pass logs `review pruning failed`
with `error_code` `store_state_invalid`, and the store keeps growing until that
review is repaired or removed. The `error` field of the log line names the
review's workflow ID. Such a review is a defect or a damaged store to report
(see the [CLI error codes](../../cli.md#error-codes)). The same rows stop
`autoreview report` when its range reaches the review; `autoreview stats --since`
stops for the review row and the plan, and for a step run that ended in its
range with a column that does not read as its type or a `finished_at` that is
not an RFC 3339 time. It reads no slot, verification, combined artifact or
`request_id` row (see [`autoreview stats`](../../stats.md)).
A `request_id` row is read as a key and never decoded.

The two reads for the request time scan whole tables: `reviews` has no index on
the pull request of a review, and the `request_id` rows lie in `stats_rollup`
under keys that start with the day. Their cost grows with
`store.review_retention_seconds` and with the review requests whose first
publication was pruned. A discovery pass with nothing to prune reads neither.

The engine also refuses to grow the discovery state without limit. The state
holds at most `schedule.state_entry_limit` pull request entries and review
history entries. A pass that would go over the limit stops with an error rather
than dropping entries silently.

## Backup

`autoreview backup-db <path>` writes a consistent copy of the store while the
service runs. It uses SQLite's `VACUUM INTO`. The path must be absolute and must
not exist yet, so an old backup is never overwritten.

```bash
autoreview backup-db /var/backups/autoreview/autoreview-$(date +%F).db
```

A backup of the store is also a copy of the review bodies. Store it with the same
care as the database. The runbook [upgrade and backup](../runbooks/upgrade-and-backup.md)
describes restoring a copy and upgrading the engine.

## Related pages

- The keys of the store and the schedule: [configuration](../../configuration.md).
- The commands that act on a stopped review: [CLI](../../cli.md).
- The steps of one review: [how it works](how-it-works.md).
- Restart of a pending approval: [decisions: approval wait](decisions.md#approval-wait).
- Troubleshooting by error code: [troubleshooting](../runbooks/troubleshooting.md).
