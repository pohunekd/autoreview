//! The checks of a stored review input, the persisted step names and the slot state.

// Rust guideline compliant 2026-06-26

use std::collections::BTreeSet;

use autoreview_policy::{Checkout, OnClean, OnNotes, Rule, WORKFLOW_EVENTS, user_login_valid};
use serde::{Deserialize, Serialize};

use crate::config::identifier_valid;
use crate::error::{BoxError, Error};
use crate::integrations::GitHubReview;
use crate::model::ids::{
    INPUT_VERSION, MIN_INPUT_VERSION, PRIOR_FINDINGS_VERSION, review_identity_valid,
};
use crate::model::pull_request::{SCOPE_FULL, SCOPE_INCREMENTAL};
use crate::model::{
    Artifact, PullRequest, ReviewInput, ReviewerResult, SessionIdentity, branch_valid, prior_key,
    pull_request_url_valid, sha_valid,
};
use crate::verify::VerifierResult;

/// Step that stores the discussion the reviewers of prior findings read.
///
/// Step and state names are persisted; `STEP_ARTIFACT` and `STEP_PUBLICATION` are in `engine`.
pub(crate) const STEP_DISCUSSION: &str = "discussion";

/// Step that stores the issues the pull request closes, bounded, for an intent check.
pub(crate) const STEP_LINKED_ISSUES: &str = "linked_issues";

/// Step that stores the pull request title and description, bounded, for every reviewer.
pub(crate) const STEP_PULL_REQUEST_TEXT: &str = "pull_request_text";

/// Step that stores the outcome of the read of the repository's `REVIEW.md`.
pub(crate) const STEP_REVIEW_RULES: &str = "review_rules";

/// Step that stores the changed-files listing that the rules read and the human review share.
pub(crate) const STEP_CHANGED_FILES: &str = "changed_files";

/// Step that stores the lines that accept an inline comment.
pub(crate) const STEP_COMMENTABLE: &str = "commentable";

/// Step that stores the publication plan.
pub(crate) const STEP_PLAN: &str = "plan";

/// Step that stores the rendered GitHub review.
pub(crate) const STEP_RENDERED: &str = "rendered";

/// Step that stores the time of the publication.
pub(crate) const STEP_PUBLISHED_AT: &str = "published_at";

/// Step that stores the verification of the blocking claims.
pub(crate) const STEP_VERIFICATION: &str = "verification";

/// Step that stores the human review signals the review matched.
pub(crate) const STEP_HUMAN_REVIEW: &str = "human_review";

/// Step that stores the text guard result of a review whose rule has a guard.
pub(crate) const STEP_GUARD: &str = "guard";

/// State that holds the deadline of the reviewer sessions.
pub(crate) const STATE_DEADLINE: &str = "collect_deadline";

/// State that holds the deadline of the verifier, which runs after the reviewers.
pub(crate) const STATE_VERIFIER_DEADLINE: &str = "verify_deadline";

/// State that holds the commit of a fetched pull request head that was not the trusted head.
pub(crate) const STATE_FETCHED_HEAD: &str = "fetched_head";

/// State that holds the credential name a review stored before names adopted.
pub(crate) const STATE_CREDENTIAL: &str = "credential";

/// Prefix of the state that holds the progress of one slot.
pub(crate) const SLOT_STATE_PREFIX: &str = "slot/";

/// Prefix of the steps that record a sent notification.
pub(crate) const NOTIFY_STEP_PREFIX: &str = "notify/";

/// Separator between a notification step and a backend name in the step of one backend.
pub(crate) const BACKEND_STEP_SEPARATOR: &str = "@";

/// Checks that a stored review input is complete and consistent.
///
/// The checks run in a fixed order, so the first failing one names the error. The pull request
/// URL must name the pull request on `github_host`.
pub(crate) fn validate_input(input: &ReviewInput, github_host: &str) -> Result<(), BoxError> {
    let pull_request = &input.pull_request;
    if input.version < MIN_INPUT_VERSION
        || input.version > INPUT_VERSION
        || !review_identity_valid(
            &pull_request.repository,
            pull_request.number,
            &pull_request.head_sha,
        )
        || input.attempt < 0
        || pull_request.review_request_id < 0
    {
        return Err(BoxError::from("review identity is invalid"));
    }
    // The base branch is written into trusted request lines; an empty one is unknown.
    if !pull_request.base_branch.is_empty() && !branch_valid(&pull_request.base_branch) {
        return Err(BoxError::from("base branch is invalid"));
    }
    // Discovery checked the base commit and URL; trusted request lines repeat them.
    if !sha_valid(&pull_request.base_sha) {
        return Err(BoxError::from("base commit is invalid"));
    }
    let (repository, number) = (&pull_request.repository, pull_request.number);
    if !pull_request_url_valid(&pull_request.url, github_host, repository, number) {
        return Err(BoxError::from("pull request URL is invalid"));
    }
    if input.rule.match_glob.is_empty() || input.reviewers.is_empty() {
        return Err(BoxError::from("review rule is missing"));
    }
    if input.author_class.untrusted() && !untrusted_rule_valid(&input.rule) {
        return Err(BoxError::from("untrusted review rule is invalid"));
    }
    for reviewer in &input.reviewers {
        let member = input
            .rule
            .pipeline
            .reviewers
            .iter()
            .any(|member| member == reviewer);
        if !member || reviewer.protocol != input.rule.pipeline.protocol {
            return Err(BoxError::from("reviewer is not part of the pipeline"));
        }
    }
    validate_prior(input)?;
    if let Some(handoff) = input.handoff.as_ref() {
        let workflow_valid = identifier_valid(&handoff.workflow_id);
        let head_valid = sha_valid(&handoff.head_sha);
        let head_current = !handoff.adopt || handoff.head_sha == pull_request.head_sha;
        if !workflow_valid || !head_valid || !head_current {
            return Err(BoxError::from("notes hand-off is invalid"));
        }
    }
    if input.scope.mode == SCOPE_FULL {
        if !input.scope.previous_head_sha.is_empty() {
            return Err(BoxError::from("full review names a previous head"));
        }
    } else if input.scope.mode == SCOPE_INCREMENTAL {
        if !sha_valid(&input.scope.previous_head_sha)
            || input.scope.previous_head_sha == pull_request.head_sha
        {
            return Err(BoxError::from(
                "incremental review needs a different previous head",
            ));
        }
    } else {
        return Err(BoxError::from("review scope is invalid"));
    }
    if !identifier_valid(&input.route.host)
        || !identifier_valid(&input.route.project_id)
        || !user_login_valid(&input.publisher_login)
        || input.approval_timeout_seconds <= 0
        || !input.limits.valid()
    {
        return Err(BoxError::from("review settings are invalid"));
    }
    for event in WORKFLOW_EVENTS {
        if !matches!(
            input.notifications.get(event),
            Some(autoreview_policy::Level::Action)
                | Some(autoreview_policy::Level::Digest)
                | Some(autoreview_policy::Level::Log)
        ) {
            return Err(BoxError::from(format!(
                "notification level of {} is missing",
                event.as_str()
            )));
        }
    }
    Ok(())
}

/// Accepts prior findings only from the input version that settles them.
///
/// Reviewers of both protocols return verdicts, so either pipeline may get them.
fn validate_prior(input: &ReviewInput) -> Result<(), BoxError> {
    if input.prior.is_empty() {
        return Ok(());
    }
    if input.version < PRIOR_FINDINGS_VERSION {
        return Err(BoxError::from(
            "prior findings are not supported by this input",
        ));
    }
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for finding in &input.prior {
        if !seen.insert(finding.key.as_str())
            || finding.key != prior_key(&finding.head_sha, &finding.id)
            || !sha_valid(&finding.head_sha)
            || finding.github_review_id < 0
        {
            return Err(BoxError::from("prior finding is invalid"));
        }
    }
    Ok(())
}

/// Fails when the pull request moved away from the reviewed diff.
///
/// The code is `head_changed` for a new head and `base_branch_changed` for another base branch.
/// A renewed review request of the same head keeps the running review, and an unknown base
/// branch on either side is not a change.
pub(crate) fn still_wanted(expected: &PullRequest, current: &PullRequest) -> Result<(), Error> {
    if current.head_sha != expected.head_sha {
        return Err(Error::workflow("head_changed", true, None));
    }
    if !expected.base_branch.is_empty()
        && !current.base_branch.is_empty()
        && current.base_branch != expected.base_branch
    {
        return Err(Error::workflow("base_branch_changed", true, None));
    }
    Ok(())
}

/// The persisted progress of one reviewer or of the verifier.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub(crate) struct SlotState {
    /// Counts the sessions of the slot; a fresh session gets the next run.
    pub(crate) run: i64,
    /// Start attempt of the current run, so a restart finds its session by name.
    #[serde(skip_serializing_if = "is_zero")]
    pub(crate) start: i64,
    /// The open session of the slot, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) session: Option<SessionIdentity>,
    /// The checked result of a reviewer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) result: Option<ReviewerResult>,
    /// The checked result of the verifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) verification: Option<VerifierResult>,
    /// Start attempts whose session may still be left on the host.
    ///
    /// Each entry is stored before the first removal try and dropped once its session is gone
    /// or its failure is reported. The slot's request names the session with the entry's run
    /// and start.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) orphans: Vec<OrphanStart>,
}

autoreview_go_compat::object_only_serde!(SlotState);

impl SlotState {
    /// Reports whether the slot may still own a session on the host.
    pub(crate) fn has_open_sessions(&self) -> bool {
        self.session.is_some() || !self.orphans.is_empty()
    }
}

/// A start attempt whose session may be left on the host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub(crate) struct OrphanStart {
    /// The run whose start attempt was given up.
    pub(crate) run: i64,
    /// The start attempt of `run` that may have created a session.
    pub(crate) start: i64,
}

autoreview_go_compat::object_only_serde!(OrphanStart);

/// Stored outcome of combining the reviewer results.
///
/// A combine failure is stored as its code, so a resumed review fails the same way.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub(crate) struct ArtifactOutcome {
    /// The combined artifact.
    pub(crate) artifact: Artifact,
    /// Code of the combine failure, empty on success.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) error_code: String,
}

autoreview_go_compat::object_only_serde!(ArtifactOutcome);

/// Stored outcome of rendering the GitHub review.
///
/// A render failure is stored as its code, so a resumed review fails the same way.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub(crate) struct RenderOutcome {
    /// The rendered review.
    pub(crate) review: GitHubReview,
    /// Code of the render failure, empty on success.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) error_code: String,
}

autoreview_go_compat::object_only_serde!(RenderOutcome);

/// Reports whether an integer is zero; the JSON omits a zero.
fn is_zero(value: &i64) -> bool {
    *value == 0
}

/// Reports whether a rule is one that an untrusted author's review may run under.
///
/// Discovery gives such a review the untrusted section's rule; this check keeps a stored input
/// from checking out the head or approving without the user.
fn untrusted_rule_valid(rule: &Rule) -> bool {
    rule.pipeline.checkout == Checkout::Base
        && matches!(rule.on_clean, OnClean::Comment | OnClean::Await)
        && rule.on_notes == OnNotes::Unset
        && rule.human_review.is_none()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use autoreview_policy::{
        AuthorClass, Checkout, EVENTS, Event, HumanReview, Level, OnClean, OnFindings, OnNotes,
        Pipeline, Protocol, Reviewer, Rule, Trigger, TriggerKind,
    };

    use super::{SlotState, still_wanted, validate_input};
    use crate::error::error_code;
    use crate::model::ids::INPUT_VERSION;
    use crate::model::pull_request::{SCOPE_FULL, SCOPE_INCREMENTAL};
    use crate::model::{
        PriorFinding, ProjectRoute, PullRequest, ReviewInput, ReviewScope, RunLimits, prior_key,
    };

    /// One change that makes a valid input invalid.
    type Mutation = fn(&mut ReviewInput);

    fn sha(character: &str) -> String {
        character.repeat(40)
    }

    fn opus() -> Reviewer {
        Reviewer {
            id: "opus".to_owned(),
            label: "Opus".to_owned(),
            protocol: Protocol::ClaudeStructured,
            agent_profile: "claude-profile".to_owned(),
            finding_prefix: "O".to_owned(),
        }
    }

    fn codex() -> Reviewer {
        Reviewer {
            id: "codex".to_owned(),
            label: "Codex".to_owned(),
            protocol: Protocol::CodexEnvelope,
            agent_profile: "codex-profile".to_owned(),
            finding_prefix: "X".to_owned(),
        }
    }

    fn notification_levels() -> BTreeMap<Event, Level> {
        let mut levels: BTreeMap<Event, Level> = EVENTS
            .iter()
            .map(|event| (event.clone(), Level::Log))
            .collect();
        levels.insert(Event::ApprovalRequested, Level::Action);
        levels.insert(Event::FindingsOnOwnPr, Level::Action);
        levels.insert(Event::ReviewStopped, Level::Action);
        levels.insert(Event::CleanupManual, Level::Action);
        levels.insert(Event::Approved, Level::Digest);
        levels.insert(Event::ChangesRequested, Level::Digest);
        levels.insert(Event::Commented, Level::Digest);
        levels
    }

    fn test_rule(reviewer: Reviewer, on_findings: OnFindings, on_clean: OnClean) -> Rule {
        let (checkout, trigger) = if reviewer.protocol == Protocol::CodexEnvelope {
            let trigger = Trigger {
                kind: TriggerKind::Label,
                label: "ai:review".to_owned(),
            };
            (Checkout::Head, trigger)
        } else {
            let trigger = Trigger {
                kind: TriggerKind::ReviewRequested,
                label: String::new(),
            };
            (Checkout::Base, trigger)
        };
        Rule {
            match_glob: "acme/*".to_owned(),
            trigger,
            on_findings,
            on_clean,
            pipeline: Pipeline {
                name: "main".to_owned(),
                protocol: reviewer.protocol.clone(),
                reviewers: vec![reviewer.clone()],
                incremental_reviewers: vec![reviewer],
                prompt: "Review the pull request.".to_owned(),
                checkout,
                project_sources: vec!["manual".to_owned()],
                verifier: None,
                ..Pipeline::default()
            },
            ..Rule::default()
        }
    }

    fn test_pull_request(number: i64) -> PullRequest {
        PullRequest {
            repository: "acme/widget".to_owned(),
            number,
            head_sha: sha("a"),
            review_request_id: 7,
            title: "Add widget".to_owned(),
            url: format!("https://github.com/acme/widget/pull/{number}"),
            author: "colleague".to_owned(),
            head_branch: "feature".to_owned(),
            base_branch: "main".to_owned(),
            base_sha: sha("b"),
            ..PullRequest::default()
        }
    }

    fn test_input(rule: Rule, pull_request: PullRequest) -> ReviewInput {
        ReviewInput {
            version: INPUT_VERSION,
            pull_request,
            reviewers: rule.pipeline.reviewers.clone(),
            rule,
            scope: ReviewScope {
                mode: SCOPE_FULL.to_owned(),
                previous_head_sha: String::new(),
            },
            route: ProjectRoute {
                host: "review-host".to_owned(),
                project_id: "project".to_owned(),
            },
            notifications: notification_levels(),
            approval_timeout_seconds: 3600,
            policy_digest: "d".repeat(64),
            publisher_login: "reviewer".to_owned(),
            limits: RunLimits {
                session_timeout_ms: 60000,
                output_poll_ms: 1000,
                session_start_attempts: 2,
                session_start_retry_ms: 1000,
                session_cleanup_attempts: 2,
                session_cleanup_retry_ms: 1000,
                reviewer_run_attempts: 2,
                reviewer_run_retry_ms: 1000,
                step_retry_ms: 60000,
                step_retry_initial_ms: 10,
                step_retry_max_interval_ms: 1000,
            },
            ..ReviewInput::default()
        }
    }

    #[test]
    fn validate_input_rejects_inconsistent_input() {
        let rule = test_rule(opus(), OnFindings::RequestChanges, OnClean::Approve);
        let valid = test_input(rule, test_pull_request(2));
        if let Err(err) = validate_input(&valid, "github.com") {
            panic!("{err}");
        }
        let mut managed = valid.clone();
        managed.publisher_login = "mona-cat_octo".to_owned();
        if let Err(err) = validate_input(&managed, "github.com") {
            panic!("a managed user publishes: {err}");
        }
        // GitHub's URL keeps the repository's case; discovery stores the repository in lower case.
        let mut mixed_case = valid.clone();
        mixed_case.pull_request.url = "https://GitHub.com/Acme/Widget/pull/2".to_owned();
        if let Err(err) = validate_input(&mixed_case, "github.com") {
            panic!("a mixed-case URL: {err}");
        }
        let mutations: [(&str, Mutation); 16] = [
            ("version", |input| input.version = 1),
            ("foreign reviewer", |input| input.reviewers = vec![codex()]),
            ("incremental head", |input| {
                input.scope = ReviewScope {
                    mode: SCOPE_INCREMENTAL.to_owned(),
                    previous_head_sha: input.pull_request.head_sha.clone(),
                };
            }),
            ("missing level", |input| {
                input.notifications.remove(&Event::Superseded);
            }),
            ("no approval window", |input| {
                input.approval_timeout_seconds = 0
            }),
            ("no limits", |input| input.limits = RunLimits::default()),
            ("app publisher", |input| {
                input.publisher_login = "review-bot[bot]".to_owned();
            }),
            ("second underscore", |input| {
                input.publisher_login = "mona_cat_octo".to_owned();
            }),
            // #446: the stored base commit and URL get the decoder's checks.
            ("empty base commit", |input| {
                input.pull_request.base_sha = String::new()
            }),
            ("short base commit", |input| {
                input.pull_request.base_sha = "b".repeat(39)
            }),
            ("upper-case base commit", |input| {
                input.pull_request.base_sha = "B".repeat(40);
            }),
            ("empty URL", |input| input.pull_request.url = String::new()),
            ("URL of another host", |input| {
                input.pull_request.url = "https://example.invalid/acme/widget/pull/2".to_owned();
            }),
            ("URL of another number", |input| {
                input.pull_request.url = "https://github.com/acme/widget/pull/3".to_owned();
            }),
            ("URL of another repository", |input| {
                input.pull_request.url = "https://github.com/acme/other/pull/2".to_owned();
            }),
            ("URL with a suffix", |input| {
                input.pull_request.url = "https://github.com/acme/widget/pull/2/files".to_owned();
            }),
        ];
        for (name, mutate) in mutations {
            let mut input = valid.clone();
            input.notifications = notification_levels();
            mutate(&mut input);
            assert!(
                validate_input(&input, "github.com").is_err(),
                "{name}: invalid input accepted"
            );
        }
        // #436: the base branch is written into trusted request lines. No character of it may
        // be one that a reader takes as a line break; an empty base branch is unknown.
        let mut unknown_base = valid.clone();
        unknown_base.pull_request.base_branch = String::new();
        if let Err(err) = validate_input(&unknown_base, "github.com") {
            panic!("an unknown base branch: {err}");
        }
        let breaks = [
            '\n', '\r', '\u{000b}', '\u{000c}', '\u{001c}', '\u{001d}', '\u{001e}', '\u{0085}',
            '\u{2028}', '\u{2029}',
        ];
        for separator in breaks {
            let mut input = valid.clone();
            input.pull_request.base_branch = format!("release{separator}x");
            assert!(
                validate_input(&input, "github.com").is_err(),
                "U+{:04X}: base branch accepted",
                u32::from(separator)
            );
        }
    }

    #[test]
    fn untrusted_input_needs_a_base_checkout_and_no_approval() {
        let rule = test_rule(opus(), OnFindings::Comment, OnClean::Comment);
        let mut valid = test_input(rule, test_pull_request(3));
        valid.author_class = AuthorClass::Untrusted;
        if let Err(err) = validate_input(&valid, "github.com") {
            panic!("{err}");
        }
        let mutations: [(&str, Mutation); 4] = [
            ("approval", |input| input.rule.on_clean = OnClean::Approve),
            ("head checkout", |input| {
                input.rule.pipeline.checkout = Checkout::Head;
            }),
            ("notes hand-off", |input| {
                input.rule.on_notes = OnNotes::Comment
            }),
            ("human review", |input| {
                input.rule.human_review = Some(HumanReview::default());
            }),
        ];
        for (name, mutate) in mutations {
            for class in [AuthorClass::Untrusted, AuthorClass::Other("x".to_owned())] {
                let mut input = valid.clone();
                input.author_class = class.clone();
                mutate(&mut input);
                assert!(
                    validate_input(&input, "github.com").is_err(),
                    "{name} of a {class:?} review accepted"
                );
            }
        }
        let mut older = valid.clone();
        older.author_class = AuthorClass::Unset;
        older.rule.on_clean = OnClean::Approve;
        older.rule.pipeline.checkout = Checkout::Head;
        assert!(
            validate_input(&older, "github.com").is_ok(),
            "a review stored before author classes keeps its rule"
        );
    }

    #[test]
    fn prior_findings_need_the_input_version_that_settles_them() {
        let rule = test_rule(opus(), OnFindings::RequestChanges, OnClean::Await);
        let mut input = test_input(rule, test_pull_request(1));
        input.prior = vec![PriorFinding {
            key: prior_key(&sha("c"), "O001"),
            id: "O001".to_owned(),
            head_sha: sha("c"),
            github_review_id: 4,
            ..PriorFinding::default()
        }];
        if let Err(err) = validate_input(&input, "github.com") {
            panic!("a current input with prior findings must be valid: {err}");
        }
        input.version = 3;
        assert!(
            validate_input(&input, "github.com").is_err(),
            "an earlier input must not carry prior findings"
        );
        input.version = INPUT_VERSION;
        input.prior[0].key = "cccccccccccc:O002".to_owned();
        assert!(
            validate_input(&input, "github.com").is_err(),
            "a prior finding whose key does not name it was accepted"
        );
    }

    // A slot state stored by 0.12.0 keeps its shape; a slot without orphans stays byte-identical.
    #[test]
    fn slot_state_reads_without_orphans_and_omits_them() {
        let old = concat!(
            r#"{"run":2,"start":1,"session":{"host":"example-host","session_id":"s-1","#,
            r#""worker_instance_id":"worker","runtime_generation":"1","reviewer_id":"opus"}}"#
        );
        let loaded: SlotState = serde_json::from_str(old).expect("a 0.12.0 slot state loads");
        let encoded = serde_json::to_string(&loaded).expect("the slot state encodes");
        assert_eq!(
            (loaded.orphans.len(), encoded),
            (0, old.to_owned()),
            "a slot without orphans keeps the 0.12.0 shape"
        );
    }

    // A retarget supersedes the running review; an unknown base branch does not (#279).
    #[test]
    fn still_wanted_refuses_only_a_known_base_branch_change() {
        let expected = test_pull_request(1);
        let mut retargeted = expected.clone();
        retargeted.base_branch = "release".to_owned();
        let mut unknown = expected.clone();
        unknown.base_branch = String::new();
        let mut moved = expected.clone();
        moved.base_sha = sha("e");
        let code = |expected: &PullRequest, current: &PullRequest| {
            still_wanted(expected, current)
                .err()
                .map(|err| error_code(&err).to_owned())
        };
        assert_eq!(
            [
                code(&expected, &retargeted),
                code(&expected, &unknown),
                code(&unknown, &retargeted),
                code(&expected, &moved),
            ],
            [Some("base_branch_changed".to_owned()), None, None, None],
            "only a change between two known base branches supersedes the review"
        );
    }
}
