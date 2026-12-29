//! A running review: its slots, stored steps, notifications and reviewer sessions.

// Rust guideline compliant 2026-06-26

use std::error::Error as StdError;
use std::future::Future;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use autoreview_policy::{Checkout, Event, Level, Reviewer};
use autoreview_schedule::diagnostic::{diagnostic, start_diagnostic};
use autoreview_schedule::scheduler::superseded;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use super::input::{
    BACKEND_STEP_SEPARATOR, NOTIFY_STEP_PREFIX, OrphanStart, SLOT_STATE_PREFIX, STATE_FETCHED_HEAD,
    SlotState, still_wanted,
};
use crate::config::Credential;
use crate::discovery::poll::live;
use crate::discovery::{SHUTDOWN, notification_span};
use crate::engine::{Clock, Engine, StepRetryPolicy, retry_step};
use crate::error::{
    BoxError, Error, WORKFLOW_FAILED, error_code, fetched_head_commit, pohunek_error_code,
};
use crate::integrations::{Integrations, SessionRequest};
use crate::messages::{
    SessionCleanupFailure, approved_review_failed_message, orphaned_session_message,
    session_cleanup_failed_message, superseded_message,
};
use crate::model::ReviewRulesOutcome;
use crate::model::review::milliseconds;
use crate::model::{
    Discussion, GuardOutcome, LinkedIssues, PullRequest, PullRequestText, ReviewInput, RunLimits,
};
use crate::notify::Notification;
use crate::review_rules::RequestSections;
use crate::store::{RESULT_FAILURE, ReviewStep, StepOutcome, StepRun};

/// Step name of the read of the current pull request in the retry log.
const STEP_CURRENT_PULL_REQUEST: &str = "current_pull_request";

/// Marks a review interrupted by an engine shutdown.
///
/// The review keeps its status and resumes from its stored steps on the next start.
#[derive(Debug, thiserror::Error)]
#[error("review interrupted by shutdown")]
pub(crate) struct Shutdown;

/// Marks a failure of a reviewer session itself.
///
/// The session did not start, could not be read, or gave no usable output in time.
#[derive(Debug, thiserror::Error)]
#[error("reviewer session failed")]
pub(crate) struct SessionFault {
    /// The error of the failed session read, kept as the diagnostic of the fault.
    #[source]
    source: Option<Error>,
}

/// The error that ended a recorded step, with the run that the failed review records.
#[derive(Debug)]
pub(crate) struct StepFailure {
    /// The error the step ended with.
    pub(crate) error: Error,
    /// The run of the step; `None` when a shutdown ended it or it had ended before.
    pub(crate) run: Option<StepRun>,
}

impl StepFailure {
    /// Returns the failure with `error` of a step that has no run to record.
    pub(crate) fn without_run(error: Error) -> Self {
        Self { error, run: None }
    }
}

/// Returns the error of a review interrupted by an engine shutdown.
///
/// Its code is `workflow_failed` and it is not permanent.
pub(crate) fn shutdown_error() -> Error {
    Error::workflow(WORKFLOW_FAILED, false, Some(Box::new(Shutdown)))
}

/// Reports whether `err` or an error in its chain is a [`Shutdown`].
pub(crate) fn is_shutdown(err: &Error) -> bool {
    chain_has::<Shutdown>(err)
}

/// Returns a permanent session failure with `code`, marked as a [`SessionFault`].
pub(crate) fn session_fault(code: &str) -> Error {
    Error::workflow(code, true, Some(Box::new(SessionFault { source: None })))
}

/// Returns a permanent session failure with the code of `err`, keeping `err` as its source.
///
/// Only the source differs from [`session_fault`]: the code and the permanent flag are the same.
pub(crate) fn session_fault_from(err: Error) -> Error {
    let code = error_code(&err).to_owned();
    Error::workflow(
        code,
        true,
        Some(Box::new(SessionFault { source: Some(err) })),
    )
}

/// Reports whether `err` or an error in its chain is a [`SessionFault`].
pub(crate) fn is_session_fault(err: &Error) -> bool {
    chain_has::<SessionFault>(err)
}

/// Reports whether an error of type `T` is in the source chain of `err`.
fn chain_has<T: StdError + 'static>(err: &Error) -> bool {
    let mut current: Option<&dyn StdError> = Some(err);
    while let Some(error) = current {
        if error.is::<T>() {
            return true;
        }
        current = error.source();
    }
    false
}

/// Returns the code, permanent flag and cause of the first workflow failure in the chain.
fn first_workflow(err: &Error) -> Option<(&str, bool, Option<&BoxError>)> {
    let mut current: Option<&dyn StdError> = Some(err);
    while let Some(error) = current {
        if let Some(Error::Workflow {
            code,
            permanent,
            cause,
        }) = error.downcast_ref::<Error>()
        {
            return Some((code.as_str(), *permanent, cause.as_ref()));
        }
        current = error.source();
    }
    None
}

/// Converts a duration to a wait; a negative duration waits zero.
pub(super) fn wait_of(value: time::Duration) -> Duration {
    Duration::try_from(value).unwrap_or(Duration::ZERO)
}

/// Returns the error code of a failed cleanup, with the pohunek code when there is one.
fn cleanup_code(err: &Error) -> String {
    let mut code = error_code(err).to_owned();
    if let Some(pohunek) = pohunek_error_code(err) {
        code.push('/');
        code.push_str(pohunek);
    }
    code
}

/// Adds the start attempts `starts` of `run` to `orphans` without duplicates.
fn store_orphans(orphans: &mut Vec<OrphanStart>, run: i64, starts: impl IntoIterator<Item = i64>) {
    for start in starts {
        let orphan = OrphanStart { run, start };
        if !orphans.contains(&orphan) {
            orphans.push(orphan);
        }
    }
}

/// Returns the session request of `template` that names `orphan`.
fn orphan_request(template: &SessionRequest, orphan: OrphanStart) -> SessionRequest {
    let mut request = template.clone();
    request.run = orphan.run;
    request.start = orphan.start;
    request
}

/// A persisted deadline, in the RFC 3339 UTC text form that stored rows use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
struct Deadline(#[serde(with = "autoreview_go_compat::go_time")] OffsetDateTime);

/// Names one slot of a review: a reviewer by its position, or the verifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotId {
    /// The reviewer at this position of `Review::slots`.
    Reviewer(usize),
    /// The verifier slot.
    Verifier,
}

/// One reviewer or the verifier, with its session request and its stored progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviewerSlot {
    /// The reviewer the slot runs.
    pub(crate) reviewer: Reviewer,
    /// The session request; its run and start are set from the state.
    pub(crate) request: SessionRequest,
    /// The persisted progress of the slot.
    pub(crate) state: SlotState,
}

/// One running review of one pull request head.
pub(crate) struct Review<'a, I, C> {
    /// The engine that runs the review.
    pub(crate) engine: &'a Engine<I, C>,
    /// Cancelled when the engine shuts down.
    pub(crate) cancel: CancellationToken,
    /// Workflow ID of the review attempt.
    pub(crate) workflow_id: String,
    /// The stored input the review decides by.
    pub(crate) input: ReviewInput,
    /// Name of the credential the review reads and publishes with; empty when none fits.
    pub(crate) credential_name: String,
    /// The reviewer slots, in the order of the input reviewers.
    pub(crate) slots: Vec<ReviewerSlot>,
    /// The verifier slot of a pipeline that has a verifier.
    pub(crate) verifier: Option<ReviewerSlot>,
    /// What the reviewers of a review with prior findings read.
    pub(crate) discussion: Discussion,
    /// The title and description of the pull request, read for the reviewers.
    pub(crate) text: Option<PullRequestText>,
    /// The issues the pull request closes, read for a pipeline with an intent check.
    pub(crate) linked: Option<LinkedIssues>,
    /// The outcome of the read of the base `REVIEW.md`, for a pipeline that reads it.
    pub(crate) rules: Option<ReviewRulesOutcome>,
    /// The text guard result of a review whose rule has a guard.
    pub(crate) guard: Option<GuardOutcome>,
    /// Set once the user approved a waiting review.
    pub(crate) approved: bool,
    /// Repeated attempts since the current step started.
    pub(crate) retries: AtomicI64,
}

impl<I: Integrations, C: Clock> Review<'_, I, C> {
    /// Returns what the request sections of this review carry besides the discussion.
    pub(crate) fn sections(&self) -> RequestSections<'_> {
        RequestSections {
            text: self.text.as_ref(),
            linked: self.linked.as_ref(),
            rules: self
                .rules
                .as_ref()
                .and_then(|outcome| outcome.rules.as_ref()),
        }
    }

    /// Returns the loop limits of the review, read from its input.
    pub(crate) fn limits(&self) -> &RunLimits {
        &self.input.limits
    }

    /// Returns the credential the review reads and publishes with.
    ///
    /// # Errors
    ///
    /// Returns `credential_not_covered` when it is missing, no longer matches the repository
    /// or belongs to another login than the publisher. The error is permanent: no step retry
    /// can bring the credential back.
    pub(crate) fn credential(&self) -> Result<&Credential, Error> {
        let (input, credentials) = (&self.input, &self.engine.config.credentials);
        let repository = &input.pull_request.repository;
        (credentials.reviewing(&self.credential_name, repository, &input.publisher_login))
            .map_err(|err| Error::workflow(error_code(&err).to_owned(), true, Some(Box::new(err))))
    }

    /// Returns the step retry policy of the review, read from its limits.
    fn retry_policy(&self) -> StepRetryPolicy {
        let limits = self.limits();
        StepRetryPolicy {
            total: wait_of(milliseconds(limits.step_retry_ms)),
            initial: wait_of(milliseconds(limits.step_retry_initial_ms)),
            max_interval: wait_of(milliseconds(limits.step_retry_max_interval_ms)),
        }
    }

    /// Turns an error into [`shutdown_error`] once the engine is shutting down.
    ///
    /// A shutdown is never recorded as a review failure.
    pub(crate) fn interrupted(&self, err: Error) -> Error {
        if self.cancel.is_cancelled() {
            shutdown_error()
        } else {
            err
        }
    }

    /// Runs `step` once per review with step retries and stores its output under `name`.
    ///
    /// A resumed review reads the stored output instead of repeating the side effect.
    pub(crate) async fn once<T, Fut>(
        &self,
        name: &str,
        step: impl FnMut() -> Fut,
    ) -> Result<T, Error>
    where
        T: Serialize + DeserializeOwned,
        Fut: Future<Output = Result<T, Error>>,
    {
        if let Some(value) = self.stored::<T>(name)? {
            return Ok(value);
        }
        self.run_and_save(name, step).await
    }

    /// Runs `step` as `once` does and records the run as the step `recorded`.
    ///
    /// The run is recorded in the transaction that stores the output, so a stored output has
    /// its record and a resumed review that reads it records nothing. A failed run is
    /// recorded when the review completes as failed. A run that the store inserts is counted
    /// in the metrics after the write.
    pub(crate) async fn once_recorded<T, Fut>(
        &self,
        recorded: ReviewStep,
        name: &str,
        step: impl FnMut() -> Fut,
    ) -> Result<T, StepFailure>
    where
        T: Serialize + DeserializeOwned,
        Fut: Future<Output = Result<T, Error>>,
    {
        let started = self.step_started();
        if let Some(value) = self.stored::<T>(name).map_err(StepFailure::without_run)? {
            return Ok(value);
        }
        let saved = match self.fresh(name, step).await {
            Ok(value) => {
                let run = self.step_run(recorded, started, StepOutcome::Succeeded);
                live(&self.cancel)
                    .and_then(|()| {
                        self.engine
                            .store
                            .save_step_recorded(&self.workflow_id, name, &value, &run)
                    })
                    .map(|inserted| {
                        if inserted {
                            self.engine.count_step(&run);
                        }
                        value
                    })
            }
            Err(err) => Err(err),
        };
        saved.map_err(|err| self.step_failure(recorded, started, err))
    }

    /// Reads the stored output of the step `name`, or `None` when it has not been saved.
    fn stored<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>, Error> {
        live(&self.cancel).and_then(|()| self.engine.store.load_step::<T>(&self.workflow_id, name))
    }

    /// Runs `step` with step retries and stores its output under `name`.
    async fn run_and_save<T, Fut>(&self, name: &str, step: impl FnMut() -> Fut) -> Result<T, Error>
    where
        T: Serialize,
        Fut: Future<Output = Result<T, Error>>,
    {
        let value = self.fresh(name, step).await?;
        live(&self.cancel)?;
        self.engine
            .store
            .save_step(&self.workflow_id, name, &value)?;
        Ok(value)
    }

    /// Runs `step` with step retries under `name` and never stores its output.
    ///
    /// It serves reads whose current answer matters on every resume. Every call of `step` after
    /// the first counts as a retry of the current step.
    pub(crate) async fn fresh<T, Fut>(
        &self,
        name: &str,
        mut step: impl FnMut() -> Fut,
    ) -> Result<T, Error>
    where
        Fut: Future<Output = Result<T, Error>>,
    {
        let mut retry = false;
        let counted = || {
            if retry {
                self.count_retry();
            }
            retry = true;
            step()
        };
        match retry_step(
            name,
            self.retry_policy(),
            &self.engine.clock,
            &self.cancel,
            counted,
        )
        .await
        {
            Ok(value) => Ok(value),
            Err(err) => Err(self.interrupted(err)),
        }
    }

    /// Counts one repeated attempt inside the current step.
    pub(crate) fn count_retry(&self) {
        self.retries.fetch_add(1, Ordering::Relaxed);
    }

    /// Starts a step: clears the retry count and returns the instant the step starts at.
    pub(crate) fn step_started(&self) -> Instant {
        self.retries.store(0, Ordering::Relaxed);
        self.engine.clock.now()
    }

    /// Returns the run of `step` that started at `started` and ends now with `outcome`.
    ///
    /// The caller writes it with the stored outcome of the step, never on its own.
    pub(crate) fn step_run(
        &self,
        step: ReviewStep,
        started: Instant,
        outcome: StepOutcome,
    ) -> StepRun {
        let elapsed = self.engine.clock.now().saturating_duration_since(started);
        StepRun {
            step,
            outcome,
            retries: self.retries.load(Ordering::Relaxed),
            duration_ms: i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        }
    }

    /// Returns the failure of `step`, started at `started`, that ends now with `error`.
    ///
    /// A run that a shutdown ends has no run to record: the resumed review runs the step
    /// again. A superseding code makes the run superseded, any other code failed.
    pub(crate) fn step_failure(
        &self,
        step: ReviewStep,
        started: Instant,
        error: Error,
    ) -> StepFailure {
        // An error during a shutdown may come from it, such as a cancelled host call.
        let outcome = if is_shutdown(&error) || self.cancel.is_cancelled() {
            None
        } else if superseded(error_code(&error)) {
            Some(StepOutcome::Superseded)
        } else {
            Some(StepOutcome::Failed)
        };
        let run = outcome.map(|outcome| self.step_run(step, started, outcome));
        StepFailure { error, run }
    }

    /// Waits for `delay`, or fails with [`shutdown_error`] when the engine shuts down.
    pub(crate) async fn sleep(&self, delay: Duration) -> Result<(), Error> {
        match self
            .cancel
            .run_until_cancelled(self.engine.clock.sleep(delay))
            .await
        {
            Some(()) => Ok(()),
            None => Err(shutdown_error()),
        }
    }

    /// Sends `message` at the level of `event` once per review, under the step `name`.
    ///
    /// The message takes the route of `event` in the engine configuration, see
    /// [`Config::notify_route`](crate::config::Config::notify_route).
    ///
    /// The message gets one attempt per backend of its route, bounded by the notifier's request
    /// timeout. A failure is logged per backend and the message is stored as handled, `true`
    /// only when every backend accepted it, so the review goes on and never sends it again.
    /// An event without a level fails with `review_input_invalid`. After a shutdown the message
    /// is not stored, so the resumed review attempts it again, on a route with several
    /// backends only on those that have not accepted it. A `digest` or `log` backend that
    /// answered during the shutdown is attempted again, because its drop of a failure looks
    /// like an acceptance.
    pub(crate) async fn notify(
        &self,
        name: &str,
        event: Event,
        message: &str,
    ) -> Result<(), Error> {
        let Some(level) = self.input.level(event.clone()) else {
            return Err(Error::workflow("review_input_invalid", true, None));
        };
        self.notify_at(name, event, level, message).await
    }

    /// Sends `message` as `notify` does, at `level` instead of the policy's level of `event`.
    pub(crate) async fn notify_at(
        &self,
        name: &str,
        event: Event,
        level: Level,
        message: &str,
    ) -> Result<(), Error> {
        let step_name = format!("{NOTIFY_STEP_PREFIX}{name}");
        let stored = live(&self.cancel).and_then(|()| {
            self.engine
                .store
                .load_step::<bool>(&self.workflow_id, &step_name)
        })?;
        if stored.is_some() {
            return Ok(());
        }
        let review_key = self.input.pull_request.key();
        let span = notification_span(&event, &review_key, &level);
        let route = self.engine.config.notify_route(&event, level.clone());
        let notification = Notification {
            event: event.clone(),
            level: level.clone(),
            text: message.to_owned(),
        };
        let dropped = |backend: &str, code: &str| {
            tracing::warn!(
                event = event.as_str(),
                review_key = %review_key,
                level = level.as_str(),
                backend,
                error_code = code,
                "review notification dropped"
            );
        };
        let backends = match self.engine.route_backends(&route) {
            Ok(backends) => backends,
            Err(err) => {
                dropped("", error_code(&err));
                return (self.engine.store).save_step(&self.workflow_id, &step_name, &false);
            }
        };
        // Each backend of a route with several records its acceptance, so a resumed review
        // never sends the message again to a backend that took it, also when the route has
        // shrunk since. An action message is never dropped, so its success is an acceptance
        // also during a shutdown. A one-backend route reads the step but never writes it.
        let several = backends.len() > 1;
        let accepted_on_shutdown = level == Level::Action;
        let mut delivered = true;
        for backend in backends {
            let backend_step = format!("{step_name}{BACKEND_STEP_SEPARATOR}{backend}");
            let store = &self.engine.store;
            if (store.load_step::<bool>(&self.workflow_id, &backend_step)?).is_some() {
                continue;
            }
            let sent = (self.engine)
                .deliver_to(&self.cancel, backend, &notification, true)
                .instrument(span.clone())
                .await;
            let shutdown = self.cancel.is_cancelled();
            match sent {
                Ok(()) if several && (accepted_on_shutdown || !shutdown) => {
                    store.save_step(&self.workflow_id, &backend_step, &true)?;
                }
                Ok(()) => {}
                Err(err) => {
                    // The notifier fails at once on a cancelled token, so the shutdown is the
                    // cause.
                    dropped(backend, if shutdown { SHUTDOWN } else { error_code(&err) });
                    delivered = false;
                }
            }
            if shutdown {
                return Err(shutdown_error());
            }
        }
        // `false` marks a message that a backend dropped; any stored value reads as handled.
        self.engine
            .store
            .save_step(&self.workflow_id, &step_name, &delivered)
    }

    /// Returns the slot that `id` names, or `None` when the review has no such slot.
    pub(crate) fn slot(&self, id: SlotId) -> Option<&ReviewerSlot> {
        match id {
            SlotId::Reviewer(index) => self.slots.get(index),
            SlotId::Verifier => self.verifier.as_ref(),
        }
    }

    /// Returns the slot that `id` names for a change, or `None` when there is no such slot.
    pub(crate) fn slot_mut(&mut self, id: SlotId) -> Option<&mut ReviewerSlot> {
        match id {
            SlotId::Reviewer(index) => self.slots.get_mut(index),
            SlotId::Verifier => self.verifier.as_mut(),
        }
    }

    /// Stores the progress of `slot` under `slot/<reviewer id>`.
    pub(crate) fn save_slot(&self, slot: &ReviewerSlot) -> Result<(), Error> {
        let name = format!("{SLOT_STATE_PREFIX}{}", slot.reviewer.id);
        live(&self.cancel)?;
        self.engine
            .store
            .set_state(&self.workflow_id, &name, &slot.state)
    }

    /// Stores the progress of `slot` as `save_slot` does and records `run` with it.
    ///
    /// A run that the store inserts is counted in the metrics after the write.
    pub(crate) fn save_slot_recorded(
        &self,
        slot: &ReviewerSlot,
        run: &StepRun,
    ) -> Result<(), Error> {
        let name = format!("{SLOT_STATE_PREFIX}{}", slot.reviewer.id);
        live(&self.cancel)?;
        let store = &self.engine.store;
        if store.set_state_recorded(&self.workflow_id, &name, &slot.state, run)? {
            self.engine.count_step(run);
        }
        Ok(())
    }

    /// Stores whether the review may still own open sessions.
    pub(crate) fn set_cleanup_pending(&self, pending: bool) -> Result<(), Error> {
        live(&self.cancel)?;
        self.engine
            .store
            .set_review_flags(&self.workflow_id, None, Some(pending))
    }

    /// Stores whether the review released its claim on the pull request.
    pub(crate) fn set_released(&self, released: bool) -> Result<(), Error> {
        self.engine
            .store
            .set_review_flags(&self.workflow_id, Some(released), None)
    }

    /// Returns the IDs of the reviewer slots, then the verifier slot when there is one.
    pub(crate) fn all_slots(&self) -> Vec<SlotId> {
        let mut ids: Vec<SlotId> = (0..self.slots.len()).map(SlotId::Reviewer).collect();
        if self.verifier.is_some() {
            ids.push(SlotId::Verifier);
        }
        ids
    }

    /// Reports whether any slot still has an open session or a stored orphan.
    pub(crate) fn sessions_open(&self) -> bool {
        self.slots
            .iter()
            .chain(self.verifier.iter())
            .any(|slot| slot.state.has_open_sessions())
    }

    /// Runs a session cleanup until it succeeds or the attempt limit is reached.
    ///
    /// `try_once` returns `Ok(())` when the session is gone or the host has no such session. A
    /// failed try is passed to `on_failure` with its attempt number. After the last failure the
    /// last error is returned so the caller can report it; a shutdown is returned at once.
    async fn retry_cleanup<F, Fut, L>(
        &self,
        mut try_once: F,
        mut on_failure: L,
    ) -> Result<Option<Error>, Error>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<(), Error>>,
        L: FnMut(i64, &Error),
    {
        let limits = self.limits().clone();
        let attempts = limits.session_cleanup_attempts.max(1);
        let mut last = None;
        for attempt in 1..=attempts {
            match try_once().await {
                Ok(()) => return Ok(None),
                Err(err) => {
                    let err = self.interrupted(err);
                    if is_shutdown(&err) {
                        return Err(err);
                    }
                    on_failure(attempt, &err);
                    last = Some(err);
                    if attempt < attempts {
                        self.sleep(wait_of(milliseconds(limits.session_cleanup_retry_ms)))
                            .await?;
                    }
                }
            }
        }
        Ok(last)
    }

    /// Drops `orphan` from slot `id` and stores the slot.
    fn drop_orphan(&mut self, id: SlotId, orphan: OrphanStart) -> Result<(), Error> {
        let Some(slot) = self.slot_mut(id) else {
            return Ok(());
        };
        slot.state.orphans.retain(|stored| *stored != orphan);
        let saved = slot.clone();
        self.save_slot(&saved)
    }

    /// Removes the sessions of the slots `ids` and their stored orphans with bounded attempts.
    ///
    /// A session the host keeps is reported for manual removal and the review goes on: its
    /// output is stored, so the session holds nothing. The slot keeps a failed session stored
    /// until the notice is sent, so a restart retries the removal and reports it. A stop between
    /// the notice and the save can send the notice a second time, with the names that are left;
    /// a notice is never lost to avoid a duplicate. Each orphan that stays after its last try is
    /// reported once under its own key and dropped.
    pub(crate) async fn remove_sessions(&mut self, ids: &[SlotId]) -> Result<(), Error> {
        self.load_missing_slots()?;
        let limits = self.limits().clone();
        let attempts = limits.session_cleanup_attempts.max(1);
        let cleanup_level = self
            .input
            .level(Event::CleanupManual)
            .unwrap_or(Level::Action);
        let review_id = self.input.pull_request.review_id();
        let mut failures: Vec<SessionCleanupFailure> = Vec::new();
        let mut failed: Vec<SlotId> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for id in ids {
            let Some((reviewer_id, run, session)) = self.slot(*id).map(|slot| {
                (
                    slot.reviewer.id.clone(),
                    slot.state.run,
                    slot.state.session.clone(),
                )
            }) else {
                continue;
            };
            let Some(session) = session else {
                continue;
            };
            names.push(format!("{reviewer_id}-{run}"));
            let reviewer = session.reviewer_id.clone();
            let integration = &*self.engine.integration;
            let cancel = &self.cancel;
            let cleanup = self
                .retry_cleanup(
                    || {
                        let session = session.clone();
                        async move { integration.remove_session_confirmed(cancel, &session).await }
                    },
                    |attempt, err| {
                        let code = cleanup_code(err);
                        tracing::warn!(
                            review_id = %review_id,
                            reviewer = %reviewer,
                            session_id = %session.session_id,
                            host = %session.host,
                            attempt = attempt,
                            error_code = %code.as_str(),
                            "reviewer session cleanup failed"
                        );
                    },
                )
                .await?;
            if let Some(err) = cleanup {
                failures.push(SessionCleanupFailure {
                    code: cleanup_code(&err),
                    session,
                });
                failed.push(*id);
                continue;
            }
            if let Some(slot) = self.slot_mut(*id) {
                slot.state.session = None;
                let saved = slot.clone();
                self.save_slot(&saved)?;
            }
        }
        if !failures.is_empty() {
            names.sort();
            let message =
                session_cleanup_failed_message(&self.input.pull_request, &failures, attempts);
            self.notify_at(
                &format!("cleanup/{}", names.join(",")),
                Event::CleanupManual,
                cleanup_level.clone(),
                &message,
            )
            .await?;
            for id in failed {
                if let Some(slot) = self.slot_mut(id) {
                    slot.state.session = None;
                    let saved = slot.clone();
                    self.save_slot(&saved)?;
                }
            }
        }
        for id in ids {
            let Some((orphans, template)) = self
                .slot(*id)
                .map(|slot| (slot.state.orphans.clone(), slot.request.clone()))
            else {
                continue;
            };
            for orphan in orphans {
                let request = orphan_request(&template, orphan);
                let reviewer = request.reviewer.id.clone();
                let integration = &*self.engine.integration;
                let cancel = &self.cancel;
                let cleanup = self
                    .retry_cleanup(
                        || {
                            let request = request.clone();
                            async move {
                                match integration.find_session(cancel, &request).await? {
                                    Some(session) => {
                                        integration.remove_session_confirmed(cancel, &session).await
                                    }
                                    None => Ok(()),
                                }
                            }
                        },
                        |attempt, err| {
                            tracing::warn!(
                                review_id = %review_id,
                                reviewer = %reviewer,
                                run = orphan.run,
                                start = orphan.start,
                                attempt = attempt,
                                error_code = %error_code(err),
                                diagnostic = %diagnostic(Some(err)),
                                "orphaned reviewer session cleanup failed"
                            );
                        },
                    )
                    .await?;
                if let Some(err) = cleanup {
                    self.notify_at(
                        &format!("orphan/{}/{}/{}", reviewer, orphan.run, orphan.start),
                        Event::CleanupManual,
                        cleanup_level.clone(),
                        &orphaned_session_message(&request, error_code(&err)),
                    )
                    .await?;
                }
                self.drop_orphan(*id, orphan)?;
            }
        }
        if !self.sessions_open() {
            self.set_cleanup_pending(false)?;
        }
        Ok(())
    }

    /// Starts the session of slot `id`, retrying transient start failures inside the review.
    ///
    /// A slow host then does not cost a whole scheduler attempt. The integration finds a session
    /// started before a restart by its name.
    pub(crate) async fn start_session(&mut self, id: SlotId) -> Result<(), Error> {
        let limits = self.limits().clone();
        let Some(state) = self.slot(id).map(|slot| slot.state.clone()) else {
            return Err(session_fault(WORKFLOW_FAILED));
        };
        let Some(template) = self.slot(id).map(|slot| slot.request.clone()) else {
            return Err(session_fault(WORKFLOW_FAILED));
        };
        let mut request = template;
        request.run = state.run;
        let mut start = state.start.max(1);
        while start <= limits.session_start_attempts {
            let attempt = start;
            if let Some(slot) = self.slot_mut(id) {
                let mut changed = slot.state.start != attempt;
                slot.state.start = attempt;
                let stored = slot.state.orphans.len();
                store_orphans(&mut slot.state.orphans, request.run, 1..=attempt);
                changed |= slot.state.orphans.len() != stored;
                if changed {
                    let saved = slot.clone();
                    self.save_slot(&saved)?;
                }
            }
            self.set_cleanup_pending(true)?;
            request.start = attempt;
            request.fetch_head = self.fetches_head(&request).await;
            let integration = &*self.engine.integration;
            let started = match self.check_repo_hooks(&request).await {
                Ok(()) => integration.ensure_session(&self.cancel, &request).await,
                Err(err) => Err(err),
            };
            let started = match started {
                Ok(session) => Ok(session),
                Err(err) => Err(self.interrupted(err)),
            };
            match started {
                Ok(session) => {
                    let current = OrphanStart {
                        run: request.run,
                        start: attempt,
                    };
                    if let Some(slot) = self.slot_mut(id) {
                        slot.state.orphans.retain(|stored| *stored != current);
                        slot.state.session = Some(session);
                        let saved = slot.clone();
                        self.save_slot(&saved)?;
                    }
                    return self
                        .remove_orphaned_sessions(id, &request, attempt - 1)
                        .await;
                }
                Err(err) => {
                    if is_shutdown(&err) {
                        return Err(err);
                    }
                    let (code, permanent) = match first_workflow(&err) {
                        Some((code, permanent, cause)) => {
                            let reviewer =
                                self.slot(id).map_or("", |slot| slot.reviewer.id.as_str());
                            tracing::warn!(
                                review_id = %self.input.pull_request.review_id(),
                                reviewer = %reviewer,
                                host = %request.route.host,
                                start_attempt = attempt,
                                error_code = %code,
                                diagnostic = %start_diagnostic(
                                    cause.and_then(|cause| pohunek_error_code(&**cause)),
                                    cause.map(|cause| &**cause),
                                ),
                                "reviewer session start failed"
                            );
                            (code.to_owned(), permanent)
                        }
                        None => (WORKFLOW_FAILED.to_owned(), true),
                    };
                    if permanent || attempt == limits.session_start_attempts {
                        self.remove_orphaned_sessions(id, &request, attempt).await?;
                        // The failure keeps the commit of a fetched head for the stop notice.
                        if fetched_head_commit(&err).is_some() {
                            return Err(session_fault_from(err));
                        }
                        return Err(session_fault(&code));
                    }
                    self.count_retry();
                    self.sleep(wait_of(milliseconds(limits.session_start_retry_ms)))
                        .await?;
                }
            }
            start += 1;
        }
        Err(session_fault(WORKFLOW_FAILED))
    }

    /// Reports whether the session start of `request` fetches the pull request head.
    ///
    /// Only a base checkout does, on a host that supports it. The host is asked before every
    /// start attempt, so a pohunek upgrade or downgrade applies from the next attempt on. A
    /// failed read starts without the fetch; the adapter still refuses a missing head.
    async fn fetches_head(&self, request: &SessionRequest) -> bool {
        if request.checkout != Checkout::Base {
            return false;
        }
        let integration = &*self.engine.integration;
        let host = &request.route.host;
        match integration.fetch_ref_supported(&self.cancel, host).await {
            Ok(supported) => supported,
            Err(err) => {
                if !self.cancel.is_cancelled() {
                    let (code, cause) = match first_workflow(&err) {
                        Some((code, _, cause)) => (code, cause),
                        None => (WORKFLOW_FAILED, None),
                    };
                    tracing::warn!(
                        review_id = %self.input.pull_request.review_id(),
                        host = %host,
                        error_code = %code,
                        diagnostic = %start_diagnostic(
                            cause.and_then(|cause| pohunek_error_code(&**cause)),
                            cause.map(|cause| &**cause),
                        ),
                        "head fetch capability unknown, starting without the fetch"
                    );
                }
                false
            }
        }
    }

    /// Refuses the start of `request` on a host that would run code of its checkout.
    ///
    /// Only a session that skips the checkout's hooks is checked, before every start attempt,
    /// so a pohunek upgrade or downgrade applies from the next attempt on. A failed read fails
    /// the attempt: no head checkout starts without the host's answer.
    async fn check_repo_hooks(&self, request: &SessionRequest) -> Result<(), Error> {
        if !request.skips_repo_hooks() {
            return Ok(());
        }
        let integration = &*self.engine.integration;
        let host = &request.route.host;
        let hooks = integration.head_checkout_hooks(&self.cancel, host).await?;
        match hooks.refusal(self.engine.config.head_checkout_host_hooks) {
            Some(code) => Err(Error::workflow(code, true, None)),
            None => Ok(()),
        }
    }

    /// Tries once to remove the sessions of the first `starts` start attempts of the run of
    /// `request`.
    ///
    /// These are sessions the host created after their start was given up. A failure keeps the
    /// start stored for the retry at the slot cleanup and logs it; a removed or absent session
    /// drops its entry.
    async fn remove_orphaned_sessions(
        &mut self,
        id: SlotId,
        request: &SessionRequest,
        starts: i64,
    ) -> Result<(), Error> {
        for start in 1..=starts {
            let orphan = OrphanStart {
                run: request.run,
                start,
            };
            let stored = self
                .slot(id)
                .is_some_and(|slot| slot.state.orphans.contains(&orphan));
            if !stored {
                continue;
            }
            let request = orphan_request(request, orphan);
            self.try_remove_orphan(id, orphan, &request).await?;
        }
        Ok(())
    }

    /// Makes one removal try for `orphan` of slot `id`, named by `request`.
    ///
    /// On success or when the host has no such session the entry is dropped and the slot
    /// saved. On an error the entry stays stored for the retry at the slot cleanup and the
    /// failure is logged; a shutdown is returned at once.
    async fn try_remove_orphan(
        &mut self,
        id: SlotId,
        orphan: OrphanStart,
        request: &SessionRequest,
    ) -> Result<(), Error> {
        let integration = &*self.engine.integration;
        let found = integration.find_session(&self.cancel, request).await;
        let removed: Result<(), Error> = match found {
            Ok(Some(session)) => {
                integration
                    .remove_session_confirmed(&self.cancel, &session)
                    .await
            }
            Ok(None) => Ok(()),
            Err(err) => Err(err),
        };
        match removed {
            Ok(()) => self.drop_orphan(id, orphan),
            Err(err) => {
                let err = self.interrupted(err);
                if is_shutdown(&err) {
                    return Err(err);
                }
                tracing::warn!(
                    review_id = %self.input.pull_request.review_id(),
                    reviewer = %request.reviewer.id,
                    error_code = %error_code(&err),
                    diagnostic = %diagnostic(Some(&err)),
                    "orphaned reviewer session cleanup failed"
                );
                Ok(())
            }
        }
    }

    /// Reads the pull request again and fails when it moved away from the reviewed diff.
    ///
    /// A new head fails with `head_changed`, another base branch with `base_branch_changed`.
    pub(crate) async fn current_pull_request(&self) -> Result<PullRequest, Error> {
        let repository = self.input.pull_request.repository.clone();
        let number = self.input.pull_request.number;
        let trigger = self.input.rule.trigger.clone();
        let current = self
            .fresh(STEP_CURRENT_PULL_REQUEST, || {
                let integration = &*self.engine.integration;
                let (cancel, credential) = (&self.cancel, self.credential());
                let repository = repository.clone();
                let trigger = trigger.clone();
                async move {
                    integration
                        .get_pull_request(cancel, credential?, &repository, number, &trigger)
                        .await
                }
            })
            .await?;
        still_wanted(&self.input.pull_request, &current)?;
        Ok(current)
    }

    /// Ends the review as a failure with the code of `cause`.
    ///
    /// A shutdown returns `cause` unchanged. A superseded review is reported quietly; any other
    /// cause is logged, and the scheduler retries or reports it.
    pub(crate) async fn fail(&mut self, cause: Error) -> Result<(), Error> {
        self.fail_step(StepFailure::without_run(cause)).await
    }

    /// Ends the review as `fail` does with the error of `failure`, and records its run.
    ///
    /// The run is written in the transaction that completes the review, so a shutdown before
    /// that leaves no record and the resumed review runs the step again. A run that the store
    /// inserts is counted in the metrics after the write.
    pub(crate) async fn fail_step(&mut self, failure: StepFailure) -> Result<(), Error> {
        let StepFailure { error: cause, run } = failure;
        if is_shutdown(&cause) {
            return Err(cause);
        }
        self.load_missing_slots()?;
        let ids = self.all_slots();
        self.remove_sessions(&ids).await?;
        let code = error_code(&cause).to_owned();
        if superseded(&code) {
            self.notify(
                "superseded",
                Event::Superseded,
                &superseded_message(&self.input, &code),
            )
            .await?;
        } else {
            tracing::error!(
                review_id = %self.input.pull_request.review_id(),
                error_code = %code.as_str(),
                "review failed"
            );
        }
        if self.approved && !superseded(&code) {
            self.notify(
                "approved_failed",
                Event::ReviewStopped,
                &approved_review_failed_message(&self.input, &code),
            )
            .await?;
        }
        live(&self.cancel)?;
        let (store, id) = (&self.engine.store, self.workflow_id.as_str());
        // The scheduler's stop notice names the commit of the last fetched head.
        if let Some(commit) = fetched_head_commit(&cause) {
            store.set_state(id, STATE_FETCHED_HEAD, commit)?;
        }
        let Some(run) = run else {
            return store.complete_review(id, RESULT_FAILURE, &code, None);
        };
        if store.complete_review_recorded(id, RESULT_FAILURE, &code, None, &run)? {
            self.engine.count_step(&run);
        }
        Ok(())
    }

    /// Returns the deadline stored under `key`, storing one on the first call.
    ///
    /// The first deadline is now plus the session timeout times the run attempts; the product
    /// wraps on overflow instead of panicking.
    pub(crate) fn deadline(&self, key: &str) -> Result<OffsetDateTime, Error> {
        let stored = live(&self.cancel).and_then(|()| {
            self.engine
                .store
                .get_state::<Deadline>(&self.workflow_id, key)
        })?;
        if let Some(deadline) = stored {
            return Ok(deadline.0);
        }
        let limits = self.limits();
        let nanos = i64::try_from(milliseconds(limits.session_timeout_ms).whole_nanoseconds())
            .unwrap_or_default();
        let total = time::Duration::nanoseconds(nanos.wrapping_mul(limits.reviewer_run_attempts));
        let deadline = self.engine.clock.wall_now().saturating_add(total);
        live(&self.cancel)?;
        self.engine
            .store
            .set_state(&self.workflow_id, key, &Deadline(deadline))?;
        Ok(deadline)
    }
}
