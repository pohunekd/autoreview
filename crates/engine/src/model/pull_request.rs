//! Pull requests, discovery candidates and the stored review input.

// Rust guideline compliant 2026-06-26

use std::collections::BTreeMap;

use autoreview_policy::{AuthorClass, Authors, Event, Level, Reviewer, Rule};
use serde::{Deserialize, Serialize, Serializer};

/// Scope mode of a review that reads the whole pull request.
pub(crate) const SCOPE_FULL: &str = "full";

/// Scope mode of a review of the commits since the last published head.
pub(crate) const SCOPE_INCREMENTAL: &str = "incremental";

/// A pull request head as the stored review input names it.
///
/// The scheduler reads `repository`, `number`, `head_sha` and `review_request_id` from it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub struct PullRequest {
    /// Repository as `owner/name`.
    pub repository: String,
    /// Pull request number.
    pub number: i64,
    /// Head commit SHA.
    pub head_sha: String,
    /// Review request identifier.
    pub review_request_id: i64,
    /// When the review was requested from the reviewing login, RFC 3339 in UTC.
    ///
    /// Empty when unknown: a label trigger, or a review stored before this field.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub requested_at: String,
    /// Pull request title.
    pub title: String,
    /// Pull request URL.
    pub url: String,
    /// Login of the author.
    pub author: String,
    /// Marks an app author, such as a coding agent.
    ///
    /// Such an author never decides on notes handed to it.
    #[serde(skip_serializing_if = "is_false")]
    pub author_bot: bool,
    /// GraphQL type name of the author, such as `User` or `Bot`; empty when GitHub gave none.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub author_type: String,
    /// Marks a pull request whose head branch is in another repository, a fork.
    #[serde(skip_serializing_if = "is_false")]
    pub fork: bool,
    /// Head branch name.
    pub head_branch: String,
    /// Base branch name.
    pub base_branch: String,
    /// Base commit SHA.
    pub base_sha: String,
    /// The pull request's labels when it was read.
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "autoreview_go_compat::null_default::deserialize"
    )]
    pub labels: Vec<String>,
}

autoreview_go_compat::object_only_serde!(PullRequest);

/// A pull request the policy covers, found by its rule's trigger.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Candidate {
    /// The pull request head.
    pub pull_request: PullRequest,
    /// The policy rule that covers the repository; discovery replaces it with the untrusted
    /// section's rule for an untrusted author.
    pub rule: Rule,
    /// The author class; `None` until discovery resolves it, and a review needs it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_class: Option<AuthorClass>,
    /// The authors section of the policy match that gave `rule`; `None` drops the candidate.
    ///
    /// Not serialized: `rule` and `author_class` show its effect in the `candidates` output.
    #[serde(skip)]
    pub authors: Option<Authors>,
    /// The stored schedule of this head when it is `failed`; only the `candidates` command sets it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<CandidateSchedule>,
}

/// The stored failed schedule of a candidate pull request head.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CandidateSchedule {
    /// The schedule phase, `failed`.
    pub phase: String,
    /// The error code of the failure.
    pub error_code: String,
}

/// Read error codes of a pull request that the candidate search reports as rejected.
pub const REJECTED_CANDIDATE_CODES: [&str; 4] = [
    "github_response_invalid",
    "base_branch_unsupported",
    "review_request_event_missing",
    "review_requested_from_team",
];

/// A pull request a trigger found but whose data the engine refuses.
///
/// An example is a response that fails validation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RejectedCandidate {
    /// Repository as `owner/name`.
    pub repository: String,
    /// Pull request number.
    pub number: i64,
    /// Error code of the refusal.
    pub code: String,
    /// Login of the author whose permission read failed; `None` when GitHub's data was refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_login: Option<String>,
}

/// The result of one discovery search. A rejected pull request does not hold up the others.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CandidateList {
    /// Pull requests to review.
    pub candidates: Vec<Candidate>,
    /// Pull requests whose data was refused.
    pub rejected: Vec<RejectedCandidate>,
}

/// A pull request that its rule leaves out, because the rule skips its untrusted author.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SkippedCandidate {
    /// Repository as `owner/name`.
    pub repository: String,
    /// Pull request number.
    pub number: i64,
    /// Login of the author.
    pub author: String,
    /// Marks a pull request from a fork.
    pub fork: bool,
    /// The author class, always `untrusted`.
    pub author_class: AuthorClass,
    /// Why the pull request is not reviewed: `untrusted_author`.
    pub reason: String,
}

impl SkippedCandidate {
    /// Returns the `repository#number` key of the skipped pull request.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}#{}", self.repository, self.number)
    }
}

/// The candidates of one discovery search after each author was classified.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ClassifiedCandidates {
    /// Pull requests to review, each with its author class and the rule of that class.
    pub candidates: Vec<Candidate>,
    /// Pull requests whose data or author permission read was refused.
    pub rejected: Vec<RejectedCandidate>,
    /// Pull requests whose rule skips their untrusted author.
    pub skipped: Vec<SkippedCandidate>,
    /// Error code of each credential whose search failed, by credential name.
    ///
    /// The repositories that such a credential serves were not searched.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub failed_credentials: BTreeMap<String, String>,
}

/// Whether a review reads the whole pull request or only its newest commits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub struct ReviewScope {
    /// Scope mode, `full` or `incremental`.
    pub mode: String,
    /// Head of the last published review, set for an incremental review.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub previous_head_sha: String,
}

autoreview_go_compat::object_only_serde!(ReviewScope);

impl ReviewScope {
    /// Reports whether the scope mode is `incremental`.
    #[must_use]
    pub fn incremental(&self) -> bool {
        self.mode == SCOPE_INCREMENTAL
    }
}

/// The pohunek host and project that run the reviewer sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub struct ProjectRoute {
    /// Pohunek host name.
    pub host: String,
    /// Pohunek project identifier.
    pub project_id: String,
}

autoreview_go_compat::object_only_serde!(ProjectRoute);

/// Everything the workflow decides by.
///
/// A policy or configuration change never alters a review that is already running.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub struct ReviewInput {
    /// Contract version of the input.
    pub version: i64,
    /// The pull request head under review.
    pub pull_request: PullRequest,
    /// Attempt number of the review identity.
    pub attempt: i64,
    /// The policy rule the review runs under.
    pub rule: Rule,
    /// The author class decided at dispatch; the rule is already the one of that class.
    ///
    /// Unset only in a review stored before author classes, whose rule trusted every author.
    #[serde(skip_serializing_if = "is_unset_class")]
    pub author_class: AuthorClass,
    /// Reviewers that run this review.
    #[serde(
        serialize_with = "nil_when_empty",
        deserialize_with = "autoreview_go_compat::null_default::deserialize"
    )]
    pub reviewers: Vec<Reviewer>,
    /// Scope of the review.
    pub scope: ReviewScope,
    /// Route of the reviewer sessions.
    pub route: ProjectRoute,
    /// Notification level of each event.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    pub notifications: BTreeMap<Event, Level>,
    /// How long an approval waits for the user, in seconds.
    pub approval_timeout_seconds: i64,
    /// Digest of the policy the review was dispatched with.
    pub policy_digest: String,
    /// GitHub login that publishes the review.
    pub publisher_login: String,
    /// Name of the credential that served the repository at dispatch.
    ///
    /// Empty in a review stored before names; that review adopts the serving credential.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub credential: String,
    /// Loop limits of the review.
    pub limits: RunLimits,
    /// Blocking findings that earlier reviews left open. A full review carries them too.
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "autoreview_go_compat::null_default::deserialize"
    )]
    pub prior: Vec<PriorFinding>,
    /// The published review that handed non-blocking findings to the author.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff: Option<NotesHandoff>,
}

autoreview_go_compat::object_only_serde!(ReviewInput);

impl ReviewInput {
    /// Reports whether the review takes the stored result of its handoff.
    pub(crate) fn adopts_handoff(&self) -> bool {
        self.handoff.as_ref().is_some_and(|handoff| handoff.adopt)
    }
}

/// A published review that handed non-blocking findings to the author.
///
/// Adopt means the head is unchanged and its result is stored, so the review reuses it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub struct NotesHandoff {
    /// Workflow ID of the published review.
    pub workflow_id: String,
    /// Head SHA of the published review.
    pub head_sha: String,
    /// Takes the stored result instead of running the reviewers again.
    #[serde(skip_serializing_if = "is_false")]
    pub adopt: bool,
}

autoreview_go_compat::object_only_serde!(NotesHandoff);

/// A blocking finding of an earlier review.
///
/// The key is unique across reviews, because each review numbers its findings from 1 again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub struct PriorFinding {
    /// Key that is unique across reviews.
    pub key: String,
    /// Finding ID within its review.
    pub id: String,
    /// Head SHA the finding was made on.
    pub head_sha: String,
    /// GitHub review that published the finding.
    pub github_review_id: i64,
    /// Severity of the finding.
    pub severity: String,
    /// File path of the finding.
    pub path: String,
    /// Line of the finding.
    pub line: i64,
    /// Finding title.
    pub title: String,
    /// Finding body.
    pub body: String,
}

autoreview_go_compat::object_only_serde!(PriorFinding);

/// Bounds of the loops of one review, in milliseconds.
///
/// They are part of the input, so a resumed review keeps its limits after a config change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub struct RunLimits {
    /// Timeout of one reviewer session.
    pub session_timeout_ms: i64,
    /// Interval between output polls.
    pub output_poll_ms: i64,
    /// Attempts to start a session.
    pub session_start_attempts: i64,
    /// Delay between session start attempts.
    pub session_start_retry_ms: i64,
    /// Attempts to clean up a session.
    pub session_cleanup_attempts: i64,
    /// Delay between session cleanup attempts.
    pub session_cleanup_retry_ms: i64,
    /// Attempts to run a reviewer.
    pub reviewer_run_attempts: i64,
    /// Delay between reviewer run attempts.
    pub reviewer_run_retry_ms: i64,
    /// Delay before a failed step is retried.
    pub step_retry_ms: i64,
    /// First delay of the step retry backoff.
    pub step_retry_initial_ms: i64,
    /// Largest delay of the step retry backoff.
    pub step_retry_max_interval_ms: i64,
}

autoreview_go_compat::object_only_serde!(RunLimits);

/// Reports whether an author class is unset, which a review stored before classes holds.
pub(crate) fn is_unset_class(value: &AuthorClass) -> bool {
    *value == AuthorClass::Unset
}

/// Reports whether a flag is unset; the JSON omits an unset flag.
fn is_false(value: &bool) -> bool {
    !*value
}

/// Writes an empty list as JSON null; rows written by earlier releases use this form.
fn nil_when_empty<T: Serialize, S: Serializer>(
    value: &[T],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if value.is_empty() {
        serializer.serialize_none()
    } else {
        value.serialize(serializer)
    }
}
