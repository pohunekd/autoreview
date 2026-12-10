//! Approval scenarios of the engine against the fake integration.

// Rust guideline compliant 2026-06-26

use std::collections::BTreeMap;

use autoreview_policy::{EVENTS, Event, Level, Rule};

use crate::config::{Credential, Credentials};
use crate::integrations::ChangedFile;
use crate::messages::APPROVAL_REQUESTED_TITLE;
use crate::model::ids::INPUT_VERSION;
use crate::model::pull_request::SCOPE_FULL;
use crate::model::{
    ProjectRoute, PullRequest, RequestedReviewer, ReviewInput, ReviewScope, RunLimits,
};
use crate::protocol::fixtures::sha;
use crate::testing::harness::{integration_pull_request, start_harness};

/// The notification level of every event in these scenarios.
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

/// The review input of `pull_request` under `rule`.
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

#[tokio::test]
async fn approval_expires_and_a_late_approval_is_rejected() {
    let mut h = start_harness(|_| {}).await;
    let pr = integration_pull_request("acme/manual", &sha("a"));
    h.fake.open(pr.clone(), h.rule(&pr.repository));
    let mut input = test_input(h.rule(&pr.repository), pr.clone());
    input.approval_timeout_seconds = 1;
    input.limits = h.engine.config.run_limits();
    let workflow_id = pr.workflow_id(0);
    h.store
        .in_tx(|transaction| h.store.enqueue_review(transaction, &workflow_id, &input))
        .expect("the review is enqueued");
    let level = input.notifications[&Event::ApprovalExpired].clone();
    h.wait_for("the approval to expire", || {
        h.fake
            .has_note(level.clone(), "expired after 1s without a reply")
    })
    .await;
    let approval = h.approve(&workflow_id, &pr);
    assert!(
        matches!(&approval, Err(err) if err.to_string().contains("approval_expired")),
        "a late approval must be rejected, got {approval:?}"
    );
    assert_eq!(h.publications(), 0, "an expired approval posted a review");
    h.stop_engine().await;
}

/// An approval wait whose pull request the search rejects holds up no other review (#475).
///
/// The pass ends the wait without a publication and queues the other reviews.
#[tokio::test]
async fn rejected_approval_wait_holds_up_no_other_review() {
    let mut h = start_harness(|_| {}).await;
    let waiting = integration_pull_request("acme/manual", &sha("a"));
    h.fake.open(waiting.clone(), h.rule(&waiting.repository));
    h.poll_until("the approval wait", || h.resolve(&waiting).is_ok())
        .await;
    let workflow_id = h.resolve(&waiting).expect("the review waits").workflow_id;
    // A retarget to a base branch that the engine cannot name drops the pull request from the
    // search, and its direct read fails.
    {
        let mut fake = h.fake.lock();
        fake.candidates.remove(&waiting.key());
        let code = "base_branch_unsupported".to_owned();
        fake.read_errors.insert(waiting.key(), code);
    }
    let other = integration_pull_request("acme/widget", &sha("b"));
    h.fake.open(other.clone(), h.rule(&other.repository));
    h.poll_until("the review of the other pull request", || {
        h.publications() == 1
    })
    .await;
    let approval = h.approve(&workflow_id, &waiting);
    assert!(
        matches!(&approval, Err(err) if err.to_string().contains("review_superseded")),
        "the rejected wait must end, got {approval:?}"
    );
    assert_eq!(h.publications(), 1, "the ended wait posted a review");
    h.stop_engine().await;
}

/// A pull request requested only from a team is announced once and holds up no other review
/// (#576).
#[tokio::test]
async fn team_only_request_is_announced_and_holds_up_no_other_review() {
    let mut h = start_harness(|_| {}).await;
    h.fake
        .lock()
        .rejected
        .push(crate::model::RejectedCandidate {
            repository: "acme/widget".to_owned(),
            number: 7,
            code: "review_requested_from_team".to_owned(),
            permission_login: None,
        });
    let other = integration_pull_request("acme/widget", &sha("b"));
    h.fake.open(other.clone(), h.rule(&other.repository));
    h.poll_until("the review of the other pull request", || {
        h.publications() == 1
    })
    .await;
    let (_, notes, _, _) = h.fake.snapshot();
    let announced = notes
        .iter()
        .filter(|note| {
            note.message.contains("acme/widget#7")
                && note
                    .message
                    .contains("requests the review only from a team")
        })
        .count();
    assert_eq!(announced, 1, "the team-only request is announced once");
    h.stop_engine().await;
}

/// A team-only request is announced and not reviewed until the credential lists the team in
/// `review_teams`; then the same pull request is reviewed once (#579).
#[tokio::test]
async fn listed_team_request_is_reviewed_and_an_unlisted_one_is_not() {
    let requested_from_team = || vec![RequestedReviewer::Team("acme/backend".to_owned())];

    let mut without = start_harness(|_| {}).await;
    let pr = integration_pull_request("acme/widget", &sha("a"));
    let rule = without.rule(&pr.repository);
    without
        .fake
        .open_requested(pr.clone(), rule, requested_from_team());
    without.settle().await;
    assert_eq!(without.publications(), 0, "an unlisted team asks nobody");
    let (_, notes, _, _) = without.fake.snapshot();
    let announced = notes
        .iter()
        .filter(|note| {
            note.message.contains(&pr.key())
                && note
                    .message
                    .contains("requests the review only from a team")
        })
        .count();
    assert_eq!(announced, 1, "the team-only request is announced once");
    without.stop_engine().await;

    let mut listed = start_harness(|config| {
        let credential = Credential {
            name: "default".to_owned(),
            login: "example-user".to_owned(),
            token: "placeholder-token".to_owned(),
            matches: vec!["*".to_owned()],
            review_teams: vec!["acme/backend".to_owned()],
        };
        config.credentials = Credentials::new(vec![credential]).expect("the credentials load");
    })
    .await;
    let pr = integration_pull_request("acme/widget", &sha("a"));
    let rule = listed.rule(&pr.repository);
    listed
        .fake
        .open_requested(pr.clone(), rule, requested_from_team());
    listed
        .poll_until("the review of the team request", || {
            listed.publications() == 1
        })
        .await;
    listed.settle().await;
    assert_eq!(
        listed.publications(),
        1,
        "the team request is reviewed once"
    );
    listed.stop_engine().await;
}

/// A clean review held by a human review signal names its rule and the matched path in the
/// approval request, before the reply instruction (#611).
#[tokio::test]
async fn human_review_hold_names_its_rule_and_path_in_the_approval_request() {
    let mut h = start_harness(|_| {}).await;
    h.fake.lock().changed = vec![ChangedFile {
        path: "db/schema.sql".to_owned(),
        status: "modified".to_owned(),
        ..ChangedFile::default()
    }];
    let pr = integration_pull_request("risky/tool", &sha("a"));
    h.fake.open(pr.clone(), h.rule(&pr.repository));
    h.poll_until("the approval request", || {
        h.fake.has_note(Level::Action, APPROVAL_REQUESTED_TITLE)
    })
    .await;
    assert_eq!(h.publications(), 0, "the held review posted a review");
    let (_, notes, _, _) = h.fake.snapshot();
    let request = notes
        .iter()
        .find(|note| note.message.contains(APPROVAL_REQUESTED_TITLE))
        .expect("the approval request was sent");
    let reason = request
        .message
        .lines()
        .position(|line| {
            line.starts_with("Reason: rule `risky/*` (review-requested)")
                && line.contains("db/schema.sql")
        })
        .expect("the request names the rule and the matched path");
    let reply = request
        .message
        .lines()
        .position(|line| line.starts_with("Reply to this message with: approve"))
        .expect("the request carries the reply instruction");
    assert!(reason < reply, "the reason follows the reply instruction");
    h.stop_engine().await;
}
