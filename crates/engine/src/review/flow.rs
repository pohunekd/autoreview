//! The review workflow: it runs a review, plans its publication and publishes it.

// Rust guideline compliant 2026-06-26

use std::sync::atomic::AtomicI64;

use autoreview_policy::{
    Event, HumanReview, IntentCheck, OnClean, OnSuspect, RepositoryReviewRules, Reviewer,
};
use autoreview_schedule::scheduler::superseded;
use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, UtcOffset};
use tokio_util::sync::CancellationToken;

use super::input::{
    ArtifactOutcome, RenderOutcome, SLOT_STATE_PREFIX, STATE_CREDENTIAL, STEP_COMMENTABLE,
    STEP_DISCUSSION, STEP_HUMAN_REVIEW, STEP_LINKED_ISSUES, STEP_PLAN, STEP_PUBLISHED_AT,
    STEP_PULL_REQUEST_TEXT, STEP_RENDERED, SlotState, validate_input,
};
use super::sessions::{Review, ReviewerSlot, StepFailure, is_shutdown};
use crate::discovery::poll::live;
use crate::engine::{Clock, Engine, STEP_ARTIFACT, STEP_COMBINED, STEP_PUBLICATION};
use crate::error::{BoxError, Error, WORKFLOW_FAILED, error_code};
use crate::integrations::{
    ChangedFiles, CommentableLines, GitHubReview, Integrations, SessionRequest,
};
use crate::intent::bound_issues;
use crate::messages::{
    guidance_suggested_message, published_message, review_rules_ignored_message,
};
use crate::model::{
    Artifact, Discussion, LinkedIssues, Outcome, PublishResult, PublishedRecord, PullRequest,
    PullRequestText, ReviewInput, ReviewOutcome,
};
use crate::prior::settle_prior;
use crate::protocol::codex::new_nonce;
use crate::protocol::combine::combine_results;
use crate::protocol::request::build_reviewer_request;
use crate::publish::anchor::anchor_findings;
use crate::publish::decision_text;
use crate::publish::plan::{PublicationPlan, blocking_count, plan_publication, publication_event};
use crate::publish::render::{
    HumanReviewFacts, RenderSettings, human_review_signals, render_review,
};
use crate::pull_request_text::bound_text;
use crate::review_rules::apply_skip;
use crate::store::{RESULT_SUCCESS, ReviewStep, StepOutcome, StoredReview};
use crate::verify::{apply_verification, claims_of, verifier_reviewer};

/// Human review signal of a pull request that changes the `REVIEW.md` that reviews it.
const REVIEW_RULES_CHANGED_SIGNAL: &str = "changes REVIEW.md";

/// Step name of the lookup of a review posted before a restart, in the retry log.
const STEP_PUBLISHED_REVIEW: &str = "published_review";

/// The stored time of a publication, in the RFC 3339 UTC text form that stored rows use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
struct PublishedAt(#[serde(with = "autoreview_go_compat::go_time")] OffsetDateTime);

/// Returns the progress of a slot with no stored state: run 1, nothing started.
fn first_state() -> SlotState {
    SlotState {
        run: 1,
        start: 0,
        session: None,
        result: None,
        verification: None,
        orphans: Vec::new(),
    }
}

impl<I: Integrations, C: Clock> Engine<I, C> {
    /// Returns the name of the credential that the review `workflow_id` reads and publishes with.
    ///
    /// A review stored before names takes the name adopted for it. With `adopt`, it adopts the
    /// serving credential once, if that one belongs to its publisher. Empty when none fits.
    ///
    /// # Errors
    ///
    /// Returns the error of the store.
    pub(crate) fn review_credential(
        &self,
        workflow_id: &str,
        input: &ReviewInput,
        adopt: bool,
    ) -> Result<String, Error> {
        if !input.credential.is_empty() {
            return Ok(input.credential.clone());
        }
        if let Some(name) = self
            .store
            .get_state::<String>(workflow_id, STATE_CREDENTIAL)?
        {
            return Ok(name);
        }
        let repository = &input.pull_request.repository;
        let serving = (self.config.credentials).reviewing("", repository, &input.publisher_login);
        match serving {
            Ok(credential) if adopt => {
                (self.store).set_state(workflow_id, STATE_CREDENTIAL, &credential.name)?;
                Ok(credential.name.clone())
            }
            _ => Ok(String::new()),
        }
    }

    /// Runs or resumes `stored` until it completes or waits for an approval.
    ///
    /// # Errors
    ///
    /// Returns the shutdown error when the engine stops the review midway, or the error of
    /// the store. A failed review is completed as a failure and returns `Ok`.
    pub(crate) async fn run_review(
        &self,
        cancel: &CancellationToken,
        stored: StoredReview,
    ) -> Result<(), Error> {
        let mut review = Review {
            engine: self,
            cancel: cancel.clone(),
            workflow_id: stored.workflow_id,
            input: stored.input,
            credential_name: String::new(),
            slots: Vec::new(),
            verifier: None,
            discussion: Discussion::default(),
            text: None,
            linked: None,
            rules: None,
            guard: None,
            approved: false,
            retries: AtomicI64::new(0),
        };
        if let Err(err) = validate_input(&review.input, &self.config.github_host) {
            return review
                .fail(Error::workflow("review_input_invalid", true, Some(err)))
                .await;
        }
        live(&review.cancel)?;
        review.credential_name =
            self.review_credential(&review.workflow_id, &review.input, true)?;
        if !review.input.prior.is_empty() {
            let settled = review
                .once_recorded::<Discussion, _>(ReviewStep::Discussion, STEP_DISCUSSION, || {
                    let integration = &*self.integration;
                    let (cancel, credential) = (&review.cancel, review.credential());
                    let (pull_request, prior) = (&review.input.pull_request, &review.input.prior);
                    async move {
                        (integration.list_discussion(cancel, credential?, pull_request, prior))
                            .await
                    }
                })
                .await;
            match settled {
                Ok(discussion) => review.discussion = discussion,
                Err(failure) => return review.fail_step(failure).await,
            }
        }
        // An adopted hand-off runs no reviewer, so it reads no title or description.
        if !review.input.adopts_handoff() {
            review.text = Some(review.pull_request_text().await?);
        }
        // An adopted hand-off runs no reviewer, so it reads no issue.
        if review.input.rule.pipeline.intent_check == IntentCheck::Issues
            && !review.input.adopts_handoff()
        {
            review.linked = Some(review.linked_issues().await?);
        }
        // An adopted hand-off runs no reviewer, so it reads no rules either.
        if review.input.rule.pipeline.repository_review_rules == RepositoryReviewRules::Read
            && !review.input.adopts_handoff()
        {
            let outcome = match review.review_rules().await {
                Ok(outcome) => outcome,
                Err(err) => return review.fail(err).await,
            };
            if !outcome.invalid_code.is_empty() {
                // The policy has no event for a degraded review that goes on, so the notice
                // uses `review_stopped`, at that event's level.
                let message = review_rules_ignored_message(&review.input, &outcome.invalid_code);
                (review.notify("review_rules_ignored", Event::ReviewStopped, &message)).await?;
            }
            review.rules = Some(outcome);
        }
        for reviewer in review.input.reviewers.clone() {
            let prompt = match new_nonce().and_then(|nonce| {
                build_reviewer_request(
                    &self.config,
                    &review.input,
                    &reviewer,
                    &review.discussion,
                    review.sections(),
                    &nonce,
                    None,
                )
            }) {
                Ok(prompt) => prompt,
                Err(err) => return review.fail(err).await,
            };
            let slot = match review.new_slot(reviewer, prompt) {
                Ok(slot) => slot,
                Err(err) => return Err(err),
            };
            review.slots.push(slot);
        }
        if review.input.verifies() {
            let Some(reviewer) = verifier_reviewer(&review.input) else {
                return Err(Error::workflow(WORKFLOW_FAILED, true, None));
            };
            match review.new_slot(reviewer, String::new()) {
                Ok(slot) => review.verifier = Some(slot),
                Err(err) => return Err(err),
            }
        }
        live(&review.cancel)?;
        let plan = match self
            .store
            .load_step::<PublicationPlan>(&review.workflow_id, STEP_PLAN)?
        {
            Some(plan) => plan,
            None => {
                // The guard runs before any reviewer session starts, and an adopted hand-off
                // is gated by this review's own scan.
                if let Some(guard) = review.input.rule.guard.clone() {
                    match review.text_guard(&guard).await {
                        Ok(outcome) => review.guard = Some(outcome),
                        Err(err) => return review.fail(err).await,
                    }
                }
                if review.input.adopts_handoff() {
                    return review.adopt_handoff().await;
                }
                return review.review().await;
            }
        };
        let loaded = live(&review.cancel).and_then(|()| {
            self.store
                .load_step::<Artifact>(&review.workflow_id, STEP_ARTIFACT)
        });
        let artifact = match loaded {
            Ok(Some(artifact)) => artifact,
            Ok(None) => {
                return review
                    .fail(Error::workflow("review_incomplete", true, None))
                    .await;
            }
            Err(err) => {
                let source: BoxError = Box::new(err);
                return review
                    .fail(Error::workflow("review_incomplete", true, Some(source)))
                    .await;
            }
        };
        if !plan.await_approval {
            let current = match review.publication_target().await {
                Ok(current) => current,
                Err(failure) => return review.fail_step(failure).await,
            };
            return review.publish(&current, &artifact, &plan).await;
        }
        review
            .continue_after_approval(&stored.approval, artifact, plan)
            .await
    }
}

impl<I: Integrations, C: Clock> Review<'_, I, C> {
    /// Reads the title and description of the pull request once per review, bounded.
    ///
    /// A failed read never fails the review: a transient error gets the step retries, then the
    /// review stores the text as unread and logs it once. A shutdown stores nothing, so the
    /// resumed review reads again.
    ///
    /// # Errors
    ///
    /// Returns the shutdown error, or the error of the store.
    async fn pull_request_text(&self) -> Result<PullRequestText, Error> {
        let store = &self.engine.store;
        let stored = live(&self.cancel).and_then(|()| {
            store.load_step::<PullRequestText>(&self.workflow_id, STEP_PULL_REQUEST_TEXT)
        })?;
        if let Some(stored) = stored {
            return Ok(stored);
        }
        // A budget of its own, so the closed issues keep all of theirs.
        let max_characters = self.engine.config.max_issue_characters;
        let read = self
            .fresh(STEP_PULL_REQUEST_TEXT, || {
                let integration = &*self.engine.integration;
                let (cancel, credential) = (&self.cancel, self.credential());
                let pull_request = &self.input.pull_request;
                async move {
                    (integration.read_pull_request_text(cancel, credential?, pull_request)).await
                }
            })
            .await;
        let text = match read {
            Ok(text) => bound_text(text, max_characters),
            Err(err) if is_shutdown(&err) => return Err(err),
            Err(err) => {
                tracing::warn!(
                    review_id = %self.input.pull_request.review_id(),
                    workflow_id = %self.workflow_id,
                    code = error_code(&err),
                    "pull request title and description could not be read"
                );
                PullRequestText::default()
            }
        };
        live(&self.cancel)?;
        store.save_step(&self.workflow_id, STEP_PULL_REQUEST_TEXT, &text)?;
        Ok(text)
    }

    /// Reads the issues that the pull request closes once per review, bounded by the limit.
    ///
    /// A failed read never fails the review: a transient error gets the step retries, then the
    /// review stores the issues as unread and logs it once. A shutdown stores nothing, so the
    /// resumed review reads again.
    ///
    /// # Errors
    ///
    /// Returns the shutdown error, or the error of the store.
    async fn linked_issues(&self) -> Result<LinkedIssues, Error> {
        let store = &self.engine.store;
        let stored = live(&self.cancel).and_then(|()| {
            store.load_step::<LinkedIssues>(&self.workflow_id, STEP_LINKED_ISSUES)
        })?;
        if let Some(stored) = stored {
            return Ok(stored);
        }
        let max_characters = self.engine.config.max_issue_characters;
        let read = self
            .fresh(STEP_LINKED_ISSUES, || {
                let integration = &*self.engine.integration;
                let (cancel, credential) = (&self.cancel, self.credential());
                let pull_request = &self.input.pull_request;
                async move {
                    (integration.list_closing_issues(cancel, credential?, pull_request)).await
                }
            })
            .await;
        let linked = match read {
            Ok(linked) => bound_issues(linked, max_characters),
            Err(err) if is_shutdown(&err) => return Err(err),
            Err(err) => {
                tracing::warn!(
                    review_id = %self.input.pull_request.review_id(),
                    workflow_id = %self.workflow_id,
                    code = error_code(&err),
                    "linked issues could not be read"
                );
                LinkedIssues::default()
            }
        };
        live(&self.cancel)?;
        store.save_step(&self.workflow_id, STEP_LINKED_ISSUES, &linked)?;
        Ok(linked)
    }

    /// Returns the slot of `reviewer` with its stored progress, or its first progress.
    ///
    /// The prompt of the verifier is empty here: it depends on the combined findings.
    pub(super) fn new_slot(
        &self,
        reviewer: Reviewer,
        prompt: String,
    ) -> Result<ReviewerSlot, Error> {
        let request = SessionRequest {
            pull_request: self.input.pull_request.clone(),
            route: self.input.route.clone(),
            reviewer: reviewer.clone(),
            checkout: self.input.rule.pipeline.checkout.clone(),
            workflow_id: self.workflow_id.clone(),
            run: 0,
            start: 0,
            prompt,
            name_prefix: self.engine.config.session_name_prefix.clone(),
            branch_prefix: self.engine.config.session_branch_prefix.clone(),
            fetch_head: false,
            fetch_ref: None,
        };
        let key = format!("{SLOT_STATE_PREFIX}{}", reviewer.id);
        live(&self.cancel)?;
        let state = self
            .engine
            .store
            .get_state::<SlotState>(&self.workflow_id, &key)?
            .unwrap_or_else(first_state);
        Ok(ReviewerSlot {
            reviewer,
            request,
            state,
        })
    }

    /// Adds a slot with its stored progress for every input slot the review does not hold yet
    /// and whose stored state has an open session or an orphaned start.
    ///
    /// A failure before the slots are built still cleans up the sessions and orphaned starts
    /// stored under the input's slot keys. A slot added here never runs a reviewer.
    pub(super) fn load_missing_slots(&mut self) -> Result<(), Error> {
        for reviewer in self.input.reviewers.clone() {
            if self
                .slots
                .iter()
                .any(|slot| slot.reviewer.id == reviewer.id)
            {
                continue;
            }
            let slot = self.new_slot(reviewer, String::new())?;
            if slot.state.has_open_sessions() {
                self.slots.push(slot);
            }
        }
        if self.verifier.is_none()
            && self.input.verifies()
            && let Some(reviewer) = verifier_reviewer(&self.input)
        {
            let slot = self.new_slot(reviewer, String::new())?;
            if slot.state.has_open_sessions() {
                self.verifier = Some(slot);
            }
        }
        Ok(())
    }

    /// Runs the reviewers, combines and anchors their findings and plans the publication.
    async fn review(&mut self) -> Result<(), Error> {
        if let Err(err) = self.current_pull_request().await {
            return self.fail(err).await;
        }
        if let Err(failure) = self.collect().await {
            return self.fail_step(failure).await;
        }
        let mut results = Vec::with_capacity(self.slots.len());
        for slot in &self.slots {
            let Some(result) = slot.state.result.clone() else {
                return Err(Error::workflow(WORKFLOW_FAILED, true, None));
            };
            results.push(result);
        }
        let combined = self
            .once::<ArtifactOutcome, _>(STEP_COMBINED, || {
                let (engine, input, results) = (self.engine, &self.input, &results);
                async move {
                    let reviewed_at = engine.clock.wall_now();
                    match combine_results(&engine.config, input, results, reviewed_at) {
                        Ok(artifact) => Ok(ArtifactOutcome {
                            artifact,
                            error_code: String::new(),
                        }),
                        Err(err) => Ok(ArtifactOutcome {
                            artifact: Artifact::default(),
                            error_code: error_code(&err).to_owned(),
                        }),
                    }
                }
            })
            .await;
        let combined = match combined {
            Ok(combined) => combined,
            Err(err) => return self.fail(err).await,
        };
        if !combined.error_code.is_empty() {
            return self
                .fail(Error::workflow(combined.error_code, true, None))
                .await;
        }
        let current = match self.current_pull_request().await {
            Ok(current) => current,
            Err(err) => return self.fail(err).await,
        };
        let rules = (self.rules.clone()).and_then(|outcome| outcome.rules);
        let artifact = apply_skip(combined.artifact, rules.as_ref());
        if artifact.findings.is_empty() && artifact.prior_results.is_empty() {
            return self.plan(&current, artifact).await;
        }
        let commentable = self
            .once::<CommentableLines, _>(STEP_COMMENTABLE, || {
                let integration = &*self.engine.integration;
                let (cancel, credential) = (&self.cancel, self.credential());
                let current = &current;
                async move {
                    (integration.list_commentable_lines(cancel, credential?, current)).await
                }
            })
            .await;
        let commentable = match commentable {
            Ok(commentable) => commentable,
            Err(err) => return self.fail(err).await,
        };
        // An unanchored finding becomes a note first, so the verifier never checks it.
        // A reopened prior finding is published again, so the verifier runs first.
        let mut artifact = anchor_findings(&self.input, artifact, &commentable);
        let claims = claims_of(&self.input, &artifact);
        if self.input.verifies() && !claims.is_empty() {
            let verification = match self.verify(&claims).await {
                Ok(verification) => verification,
                Err(failure) => return self.fail_step(failure).await,
            };
            artifact = apply_verification(artifact, verification);
        }
        let settled = settle_prior(&self.input, &self.discussion, artifact);
        let settled = apply_skip(settled, rules.as_ref());
        let artifact = anchor_findings(&self.input, settled, &commentable);
        self.plan(&current, artifact).await
    }

    /// Plans the stored result of the review that handed the notes to the author.
    ///
    /// The head is unchanged, so running the reviewers again would only sample the same code.
    async fn adopt_handoff(&mut self) -> Result<(), Error> {
        let current = match self.current_pull_request().await {
            Ok(current) => current,
            Err(err) => return self.fail(err).await,
        };
        let Some(handoff) = self.input.handoff.as_ref().map(|h| h.workflow_id.clone()) else {
            return Err(Error::workflow(WORKFLOW_FAILED, true, None));
        };
        let loaded = live(&self.cancel).and_then(|()| {
            self.engine
                .store
                .load_step::<Artifact>(&handoff, STEP_ARTIFACT)
        });
        let artifact = match loaded {
            Ok(Some(artifact)) => artifact,
            Ok(None) => {
                return self
                    .fail(Error::workflow("handoff_review_not_stored", true, None))
                    .await;
            }
            Err(err) => {
                let source: BoxError = Box::new(err);
                return self
                    .fail(Error::workflow(
                        "handoff_review_not_stored",
                        true,
                        Some(source),
                    ))
                    .await;
            }
        };
        if artifact.repository != current.repository
            || artifact.number != current.number
            || artifact.head_sha != current.head_sha
        {
            return self
                .fail(Error::workflow("handoff_review_mismatch", true, None))
                .await;
        }
        // The stored outcome holds the `REVIEW.md` facts of the hand-off. The current rule still
        // decides whether they hold an approval, so a pipeline that reads the rules keeps them.
        if self.input.rule.pipeline.repository_review_rules == RepositoryReviewRules::Read {
            self.rules.clone_from(&artifact.review_rules);
        }
        self.plan(&current, artifact).await
    }

    /// Stores the final artifact with its publication plan, then publishes it or waits.
    async fn plan(&mut self, current: &PullRequest, mut artifact: Artifact) -> Result<(), Error> {
        let signals = match self.human_review(current, &artifact).await {
            Ok(signals) => signals,
            Err(err) => return self.fail(err).await,
        };
        artifact.human_review = signals;
        // An adopted hand-off keeps the outcome of the review that wrote it.
        if let Some(linked) = &self.linked {
            artifact.intent = Some(linked.outcome());
        }
        artifact.review_rules.clone_from(&self.rules);
        // Only a result that changes the publication rides on the artifact; `log` changes nothing.
        artifact.guard =
            (self.guard.clone()).filter(|guard| guard.suspect && guard.outcome != OnSuspect::Log);
        let plan = plan_publication(&self.input, &artifact, &self.input.publisher_login);
        live(&self.cancel)?;
        self.engine
            .store
            .save_step(&self.workflow_id, STEP_ARTIFACT, &artifact)?;
        live(&self.cancel)?;
        self.engine
            .store
            .save_step(&self.workflow_id, STEP_PLAN, &plan)?;
        if plan.await_approval {
            return self.await_approval(&artifact).await;
        }
        self.publish(current, &artifact, &plan).await
    }

    /// Evaluates the human review signals of the rule once per review.
    ///
    /// Only a clean review that its rule approves without the user needs them. A pull request
    /// that changes `REVIEW.md` on a pipeline that reads it is a signal of its own, also for a
    /// rule without `human_review`: a pull request cannot approve its own change to the rules.
    async fn human_review(
        &self,
        current: &PullRequest,
        artifact: &Artifact,
    ) -> Result<Vec<String>, Error> {
        let reads_rules = self.rules.is_some();
        let rules_changed =
            (self.rules.as_ref()).is_some_and(|rules| rules.changed_by_pull_request);
        let configured = HumanReview::default();
        let signals = match self.input.rule.human_review.as_ref() {
            Some(signals) => signals,
            None if reads_rules => &configured,
            None => return Ok(Vec::new()),
        };
        let blocking = blocking_count(&self.input, artifact);
        if self.input.rule.on_clean != OnClean::Approve || blocking > 0 {
            return Ok(Vec::new());
        }
        let author_class = &self.input.author_class;
        let list_budget =
            usize::try_from(self.engine.config.excerpt_characters).unwrap_or_default();
        let notes = i64::try_from(self.input.split_findings(&artifact.findings).1.len())
            .unwrap_or(i64::MAX);
        // A pipeline that read the rules shares the stored listing, whose cut-short end is a
        // signal too: a pull request could push `REVIEW.md` past the end. Any other pipeline
        // lists the files inside the step, and only when a signal reads them.
        let stored = if reads_rules {
            Some(self.changed_files(current).await?)
        } else {
            None
        };
        self.once::<Vec<String>, _>(STEP_HUMAN_REVIEW, || {
            let stored = stored.as_ref();
            let integration = &*self.engine.integration;
            let (cancel, credential) = (&self.cancel, self.credential());
            async move {
                let listing = match stored {
                    Some(listing) => listing.clone(),
                    None if signals.needs_changed_files() => {
                        integration
                            .list_changed_files(cancel, credential?, current)
                            .await?
                    }
                    None => ChangedFiles::default(),
                };
                let facts = HumanReviewFacts {
                    labels: &current.labels,
                    author: &current.author,
                    author_class,
                    changed: &listing.files,
                    truncated: listing.truncated,
                    notes,
                    list_budget,
                };
                let mut matched = human_review_signals(signals, &facts);
                if rules_changed {
                    matched.insert(0, REVIEW_RULES_CHANGED_SIGNAL.to_owned());
                }
                Ok(matched)
            }
        })
        .await
    }

    /// Reads the pull request that a resumed review publishes its stored plan on.
    ///
    /// A review posted before a stop may meet a superseding code on resume: its own answer to
    /// the review request, a push, a merge. When its publication is stored, or its rendered
    /// review is found on the reviewed head, the reviewed pull request is returned and the
    /// review completes as published. A found review is stored with a succeeded publication
    /// run of the lookup.
    ///
    /// # Errors
    ///
    /// Returns the read error without a run when no publication is stored or found, and a
    /// failed publication run when the lookup or its store write fails.
    pub(crate) async fn publication_target(&self) -> Result<PullRequest, StepFailure> {
        let cause = match self.current_pull_request().await {
            Ok(current) => return Ok(current),
            Err(cause) => cause,
        };
        if !superseded(error_code(&cause)) {
            return Err(StepFailure::without_run(cause));
        }
        // The review was posted on the reviewed head, which a push may have moved.
        let reviewed = self.input.pull_request.clone();
        let stored = live(&self.cancel).and_then(|()| {
            self.engine
                .store
                .load_step::<PublishResult>(&self.workflow_id, STEP_PUBLICATION)
        });
        match stored {
            Ok(Some(_)) => return Ok(reviewed),
            Ok(None) => {}
            Err(err) => return Err(StepFailure::without_run(err)),
        }
        let rendered = live(&self.cancel).and_then(|()| {
            self.engine
                .store
                .load_step::<RenderOutcome>(&self.workflow_id, STEP_RENDERED)
        });
        let review = match rendered {
            // A review that was not rendered was never posted.
            Ok(Some(rendered)) if rendered.error_code.is_empty() => rendered.review,
            Ok(_) => return Err(StepFailure::without_run(cause)),
            Err(err) => return Err(StepFailure::without_run(err)),
        };
        let started = self.step_started();
        let found = self
            .fresh(STEP_PUBLISHED_REVIEW, || {
                let integration = &*self.engine.integration;
                let (cancel, reviewed, review) = (&self.cancel, &reviewed, &review);
                let credential = self.credential();
                async move {
                    integration
                        .find_published_review(cancel, credential?, reviewed, review)
                        .await
                }
            })
            .await;
        let result = match found {
            Ok(Some(result)) => result,
            Ok(None) => return Err(StepFailure::without_run(cause)),
            Err(err) => return Err(self.step_failure(ReviewStep::Publication, started, err)),
        };
        let run = self.step_run(ReviewStep::Publication, started, StepOutcome::Succeeded);
        let saved = live(&self.cancel).and_then(|()| {
            self.engine
                .store
                .save_step_recorded(&self.workflow_id, STEP_PUBLICATION, &result, &run)
        });
        match saved {
            Ok(inserted) => {
                if inserted {
                    self.engine.count_step(&run);
                }
                Ok(reviewed)
            }
            Err(err) => Err(self.step_failure(ReviewStep::Publication, started, err)),
        }
    }

    /// Sends the guidance suggestions that the findings fixed so far made due in `repository`.
    ///
    /// Nothing is counted without the `guidance` section. A failed count is logged and never
    /// fails the review; a suggestion is sent once per review and category.
    ///
    /// # Errors
    ///
    /// Returns the shutdown error.
    async fn suggest_guidance(&self, repository: &str) -> Result<(), Error> {
        let Some(rule) = self.engine.config.guidance else {
            return Ok(());
        };
        let review_id = self.input.pull_request.review_id();
        let raised = (self.engine.store).raise_suggestions(repository, &self.workflow_id, rule);
        let suggestions = match raised {
            Ok(suggestions) => suggestions,
            Err(err) => {
                tracing::error!(
                    review_id = %review_id,
                    error_code = error_code(&err),
                    error = %err,
                    "guidance suggestions not raised"
                );
                return Ok(());
            }
        };
        for suggestion in suggestions {
            let level = match self.engine.level(Event::GuidanceSuggested) {
                Ok(level) => level,
                Err(err) => {
                    tracing::error!(
                        review_id = %review_id,
                        error_code = error_code(&err),
                        "guidance suggestion has no level"
                    );
                    return Ok(());
                }
            };
            let limit = self.engine.config.excerpt_characters;
            let message = guidance_suggested_message(&suggestion, limit);
            let name = format!("guidance-{}", suggestion.category);
            self.notify_at(&name, Event::GuidanceSuggested, level, &message)
                .await?;
        }
        Ok(())
    }

    /// Renders and publishes the review once, records it and completes the review.
    ///
    /// # Errors
    ///
    /// Returns the shutdown error, or the error of the store or of the discovery record. A
    /// failed render or publication completes the review as a failure and returns `Ok`.
    pub(crate) async fn publish(
        &mut self,
        current: &PullRequest,
        artifact: &Artifact,
        plan: &PublicationPlan,
    ) -> Result<(), Error> {
        let settings = RenderSettings {
            ai_signature: self.engine.config.ai_signature.clone(),
            marker: self.engine.config.review_marker,
            github_body_max_bytes: self.engine.config.github_body_max_bytes,
            excerpt_characters: self.engine.config.excerpt_characters,
        };
        let rendered = self
            .once::<RenderOutcome, _>(STEP_RENDERED, || {
                let (settings, input) = (&settings, &self.input);
                async move {
                    match render_review(settings, input, artifact, plan) {
                        Ok(review) => Ok(RenderOutcome {
                            review,
                            error_code: String::new(),
                        }),
                        Err(err) => Ok(RenderOutcome {
                            review: GitHubReview::default(),
                            error_code: error_code(&err).to_owned(),
                        }),
                    }
                }
            })
            .await;
        let rendered = match rendered {
            Ok(rendered) => rendered,
            Err(err) => return self.fail(err).await,
        };
        if !rendered.error_code.is_empty() {
            return self
                .fail(Error::workflow(rendered.error_code, true, None))
                .await;
        }
        let result = self
            .once_recorded::<PublishResult, _>(ReviewStep::Publication, STEP_PUBLICATION, || {
                let integration = &*self.engine.integration;
                let (cancel, credential) = (&self.cancel, self.credential());
                let review = &rendered.review;
                async move {
                    integration
                        .publish_review(cancel, credential?, current, review)
                        .await
                }
            })
            .await;
        let result = match result {
            Ok(result) => result,
            Err(failure) => return self.fail_step(failure).await,
        };
        let published_at = self
            .once::<PublishedAt, _>(STEP_PUBLISHED_AT, || async {
                Ok(PublishedAt(
                    self.engine.clock.wall_now().to_offset(UtcOffset::UTC),
                ))
            })
            .await?;
        let record = PublishedRecord {
            repository: current.repository.clone(),
            number: current.number,
            head_sha: current.head_sha.clone(),
            review_request_id: current.review_request_id,
            decision: plan.decision.clone(),
            workflow_id: self.workflow_id.clone(),
            published_at: published_at.0,
            awaits_author: plan.notes_to_author,
            reminded: false,
            // The base of the reviewed diff: a retarget during the review widens the next one.
            base_branch: self.input.pull_request.base_branch.clone(),
        };
        if let Err(err) = self.engine.mark_published(&self.cancel, &record).await {
            return Err(self.interrupted(err));
        }
        // A resumed publication records again; the store keeps the rows it has and settles
        // only rows that are still open.
        (self.engine).record_finding_outcomes(
            &self.workflow_id,
            &self.input,
            artifact,
            published_at.0,
        );
        (self.engine).record_signal_ids(&self.input, &rendered.review, &result, artifact);
        self.suggest_guidance(&current.repository).await?;
        let blocking = blocking_count(&self.input, artifact);
        let event: Event = publication_event(plan, blocking);
        let message = published_message(
            self.engine.config.excerpt_characters,
            &self.input,
            artifact,
            plan,
            &result,
        );
        self.notify("published", event, &message).await?;
        tracing::info!(
            review_id = %current.review_id(),
            decision = %decision_text(&plan.decision),
            findings = artifact.findings.len(),
            blocking_findings = blocking,
            review_url = %result.review_url,
            reused = result.reused,
            policy_digest = %self.input.policy_digest,
            "review published"
        );
        live(&self.cancel)?;
        self.engine.store.complete_review(
            &self.workflow_id,
            RESULT_SUCCESS,
            "",
            Some(&ReviewOutcome {
                outcome: Outcome::Published,
                publication: Some(result),
            }),
        )
    }
}
