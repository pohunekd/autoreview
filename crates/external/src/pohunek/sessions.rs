//! The pohunek session calls of the engine: the session list, the session start and the session
//! that one review ensures.
//!
//! [`start_arguments`] and [`lookup_from_output`] are pure functions of their inputs, so the
//! argument list and the decoding are tested without a child process.

// Rust guideline compliant 2026-06-26

use std::error::Error as StdError;
use std::fmt;

use autoreview_engine::config::Config;
use autoreview_engine::error::BoxError;
use autoreview_engine::integrations::{
    HOOK_REQUIRED_SKIPPED, REPO_HOOKS_UNSUPPORTED, SessionRequest,
};
use autoreview_engine::model::SessionIdentity;
use autoreview_engine::{Error, error_code, leading_reason};
use autoreview_go_compat::{null_default, null_entries};
use autoreview_schedule::diagnostic::{
    SessionLoss, SessionWarning, fetch_failure, head_fetch_failure,
};
use autoreview_schedule::metadata::{WORK_LINK_ID_KEY, WorkSession, metadata_args, work_link_id};
use autoreview_schedule::scheduler::HEAD_FETCH_MISMATCH;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{
    decode_ok, failure_code, is_identifier, mismatch_commit, pohunek_arguments, pohunek_call,
    pohunek_environment, response_invalid,
};
use crate::process::run;

/// Name of the configuration key that holds the pohunek request timeout.
const POHUNEK_TIMEOUT_KEY: &str = "pohunek_timeout";

/// Error code of a reviewer session whose runtime pohunek reports as lost.
const SESSION_LOST: &str = "pohunek_session_lost";

/// Error code of a rejected session whose removal failed.
const SESSION_CLEANUP_FAILED: &str = "pohunek_session_cleanup_failed";

/// Error code of a session start that failed for any reason but its head fetch.
const SESSION_START_FAILED: &str = "pohunek_session_start_failed";

/// Kind of the session warning that pohunek reports while installed agent hook scripts are still
/// registered. The session runs without hook injection and autoreview reads the reviewer output
/// from the session stream, so the warning does not make the session unusable.
const HOOK_WARNING_KIND: &str = "hook";

/// One session of `pohunek session list --json`.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, remote = "Self")]
pub(crate) struct PohunekSession {
    /// Identifier of the session.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) id: String,
    /// Name of the session, which finds the session of a request.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) name: String,
    /// Agent profile the session runs.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) agent: String,
    /// Identifier of the project the session belongs to.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) project_id: String,
    /// Branch the session works on.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) branch: String,
    /// Lifecycle state of the session; `running` for a live session.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) state: String,
    /// Whether the session runs in a linked worktree.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) is_linked_worktree: bool,
    /// Warnings the session reported; a `null` list is empty and a `null` entry is empty.
    #[serde(deserialize_with = "null_entries::deserialize")]
    pub(crate) warnings: Vec<PohunekWarning>,
    /// Runtime of the worker that runs the session.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) runtime: PohunekRuntime,
}

autoreview_go_compat::object_only_serde!(PohunekSession);

/// One warning of a pohunek session.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, remote = "Self")]
pub(crate) struct PohunekWarning {
    /// Kind of the warning: `fetch` classifies a base fetch failure, `hook` is reported and
    /// ignored, and every other kind rejects the session.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) kind: String,
    /// Text of the warning.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) message: String,
    /// Detail that classifies the failure of a fetch.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) detail: String,
}

autoreview_go_compat::object_only_serde!(PohunekWarning);

/// The runtime of a pohunek session.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, remote = "Self")]
pub(crate) struct PohunekRuntime {
    /// Lifecycle state of the runtime; `live` for a live runtime.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) state: String,
    /// Identifier of the worker instance.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) worker_instance_id: String,
    /// Generation of the runtime, as decimal text.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) runtime_generation: String,
    /// Why the runtime was lost, for example `host_restarted`; empty when not reported.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) loss_cause: String,
    /// What was lost, for example `runtime_lost`; empty when not reported.
    #[serde(deserialize_with = "null_default::deserialize")]
    pub(crate) loss_reason: String,
}

autoreview_go_compat::object_only_serde!(PohunekRuntime);

/// What the session list says about the session of one request.
#[derive(Debug)]
pub(crate) enum Lookup {
    /// No session of the request's name exists.
    Absent,
    /// The session of the request's name is live, healthy and owned by the request; the second
    /// field holds its `hook` warnings, which do not reject it.
    Owned(SessionIdentity, Vec<SessionWarning>),
    /// The session of the request's name is owned but unhealthy, and the error says why.
    Unhealthy(SessionIdentity, Error),
}

/// Returns the argument list of `session list` on `host`.
pub(crate) fn session_list_arguments(host: &str) -> Vec<String> {
    pohunek_arguments(host, &["session", "list", "--json"])
}

/// Returns the argument list of `session list` on `host` filtered to the pull request of
/// `request`.
///
/// The daemon applies the filter, so the answer of a remote host stays within the client's
/// read limit when the host knows many sessions.
pub(crate) fn request_session_list_arguments(host: &str, request: &SessionRequest) -> Vec<String> {
    let pull_request = &request.pull_request;
    let mut arguments = session_list_arguments(host);
    arguments.push("--meta-eq".to_owned());
    arguments.push(format!(
        "{WORK_LINK_ID_KEY}={}",
        work_link_id(&pull_request.repository, pull_request.number)
    ));
    arguments
}

/// Returns the argument list of `session new` for the reviewer session of `request`.
///
/// The list holds the request timeout in milliseconds, the terminal size and the session group
/// metadata, `--no-repo-hooks` for a head checkout, and with `fetch_head` the pull request head
/// ref and the trusted head SHA. The prompt is not part of the list; it is written to the
/// child's stdin.
pub(crate) fn start_arguments(
    request: &SessionRequest,
    group: &str,
    timeout_ms: i64,
    cols: i64,
    rows: i64,
) -> Result<Vec<String>, Error> {
    let work = WorkSession {
        repository: request.pull_request.repository.clone(),
        number: request.pull_request.number,
        url: request.pull_request.url.clone(),
        head_branch: request.pull_request.head_branch.clone(),
        head_sha: request.pull_request.head_sha.clone(),
    };
    let metadata = metadata_args(&work, group)
        .map_err(|error| Error::workflow("review_identity_invalid", true, Some(Box::new(error))))?;
    let name = request.name();
    let branch = request.branch();
    let base_ref = request.base_ref();
    let timeout = timeout_ms.to_string();
    let cols = cols.to_string();
    let rows = rows.to_string();
    let mut arguments = vec![
        "--host".to_owned(),
        request.route.host.clone(),
        "session".to_owned(),
        "new".to_owned(),
        "--agent".to_owned(),
        request.reviewer.agent_profile.clone(),
        "--request-timeout-ms".to_owned(),
        timeout,
        "--json".to_owned(),
        "--yes".to_owned(),
        "--name".to_owned(),
        name,
        "--project".to_owned(),
        request.route.project_id.clone(),
        "--branch".to_owned(),
        branch,
        "--base-branch".to_owned(),
        base_ref,
        "--cols".to_owned(),
        cols,
        "--rows".to_owned(),
        rows,
        "--input-stdin".to_owned(),
    ];
    if request.skips_repo_hooks() {
        arguments.push("--no-repo-hooks".to_owned());
    }
    if request.fetch_head {
        arguments.push("--fetch-ref".to_owned());
        arguments.push(request.head_ref());
        arguments.push("--fetch-commit".to_owned());
        arguments.push(request.pull_request.head_sha.clone());
    }
    for item in metadata {
        arguments.push(item);
    }
    Ok(arguments)
}

/// Returns what the session list `output` says about the session of `request`.
///
/// The output must hold a session list; a second session of the same name is ambiguous.
pub(crate) fn lookup_from_output(output: &str, request: &SessionRequest) -> Result<Lookup, Error> {
    let entries: Vec<Option<PohunekSession>> = decode_ok(output).ok_or_else(response_invalid)?;
    let sessions = null_entries::zero_entries(entries);
    let name = request.name();
    let mut matches: Vec<PohunekSession> = Vec::new();
    for session in sessions {
        if session.name == name {
            matches.push(session);
        }
    }
    if matches.is_empty() {
        return Ok(Lookup::Absent);
    }
    if matches.len() > 1 {
        return Err(Error::workflow("session_identity_ambiguous", true, None));
    }
    let session = matches.pop().ok_or_else(response_invalid)?;
    let generation = session.runtime.runtime_generation.parse::<i64>();
    let identity_valid = session.agent == request.reviewer.agent_profile
        && session.project_id == request.route.project_id
        && session.branch == request.branch()
        && is_identifier(&session.id)
        && is_identifier(&session.runtime.worker_instance_id)
        && generation.as_ref().is_ok_and(|value| *value > 0);
    if !identity_valid {
        let cause = match generation {
            Err(error) => Some(Box::new(error) as BoxError),
            Ok(_) => None,
        };
        return Err(Error::workflow("session_identity_invalid", true, cause));
    }
    let identity = SessionIdentity {
        host: request.route.host.clone(),
        session_id: session.id.clone(),
        worker_instance_id: session.runtime.worker_instance_id.clone(),
        runtime_generation: session.runtime.runtime_generation.clone(),
        reviewer_id: request.reviewer.id.clone(),
    };
    if runtime_lost(&session) {
        let loss = SessionLoss::new(&session.runtime.loss_cause, &session.runtime.loss_reason);
        let cause = loss.map(|loss| Box::new(loss) as BoxError);
        return Ok(Lookup::Unhealthy(
            identity,
            Error::workflow(SESSION_LOST, false, cause),
        ));
    }
    if session.state != "running" || !session.is_linked_worktree || session.runtime.state != "live"
    {
        return Ok(Lookup::Unhealthy(
            identity,
            Error::workflow("session_identity_invalid", true, None),
        ));
    }
    Ok(match warning_verdict(&session.warnings) {
        WarningVerdict::Usable(hooks) => Lookup::Owned(identity, hooks),
        WarningVerdict::Unexpected(warning) => Lookup::Unhealthy(
            identity,
            Error::workflow("pohunek_session_warning", true, Some(Box::new(warning))),
        ),
        WarningVerdict::Fetch(code, permanent) => {
            Lookup::Unhealthy(identity, Error::workflow(code, permanent, None))
        }
    })
}

/// What the warnings of a session decide.
#[derive(Debug, PartialEq, Eq)]
enum WarningVerdict {
    /// No warning rejects the session; the `hook` warnings to report.
    Usable(Vec<SessionWarning>),
    /// A warning that is neither `hook` nor a classified fetch failure.
    Unexpected(SessionWarning),
    /// Fetch failures: the failure code and whether it is permanent.
    Fetch(&'static str, bool),
}

/// Returns what `warnings` decide about the session.
///
/// `hook` warnings are set aside first, so they never rank as the first fetch warning.
fn warning_verdict(warnings: &[PohunekWarning]) -> WarningVerdict {
    let (hooks, others): (Vec<&PohunekWarning>, Vec<&PohunekWarning>) = warnings
        .iter()
        .partition(|warning| warning.kind == HOOK_WARNING_KIND);
    let Some((first, rest)) = others.split_first() else {
        return WarningVerdict::Usable(hooks.into_iter().map(session_warning).collect());
    };
    for warning in &others {
        if warning.kind != "fetch"
            || warning.message.trim().is_empty()
            || warning.detail.trim().is_empty()
        {
            return WarningVerdict::Unexpected(session_warning(warning));
        }
    }
    let (mut code, mut permanent) = fetch_failure(&first.detail);
    for warning in rest {
        let (next_code, next_permanent) = fetch_failure(&warning.detail);
        if next_permanent || code == "pohunek_base_fetch_failed" {
            code = next_code;
            permanent = next_permanent;
        }
    }
    WarningVerdict::Fetch(code, permanent)
}

/// Returns `warning` with its message bounded and neutralized for a log line.
fn session_warning(warning: &PohunekWarning) -> SessionWarning {
    SessionWarning::new(&warning.kind, leading_reason(warning.message.as_bytes()))
}

/// Reports whether pohunek says that the worker runtime of `session` is lost.
///
/// The runtime state is `lost`, or the session failed and names a loss reason.
fn runtime_lost(session: &PohunekSession) -> bool {
    session.runtime.state == "lost"
        || (session.state == "failed" && !session.runtime.loss_reason.is_empty())
}

/// Returns the session of `request` as the session list reports it.
pub(crate) async fn find_session(
    config: &Config,
    cancel: &CancellationToken,
    request: &SessionRequest,
) -> Result<Lookup, Error> {
    let output = pohunek_call(
        config,
        cancel,
        &request_session_list_arguments(&request.route.host, request),
    )
    .await?;
    lookup_from_output(&output, request)
}

/// Returns the identity of the reviewer session of `request`, starting the session when absent.
///
/// `remove` removes a session and confirms that it is gone; it is called only on a session that
/// this request owns and that cannot be used. The daemon may accept a start after the client
/// timed out, so the session list is read again after every start. That read ignores `cancel`,
/// so a start the daemon accepted after a cancelled call is still found.
pub(crate) async fn ensure_session<R, F>(
    config: &Config,
    cancel: &CancellationToken,
    request: &SessionRequest,
    remove: &R,
) -> Result<SessionIdentity, Error>
where
    R: Fn(SessionIdentity) -> F,
    F: Future<Output = Result<(), Error>>,
{
    match find_session(config, cancel, request).await {
        Ok(Lookup::Owned(identity, hooks)) => {
            log_ignored_warnings(request, &hooks);
            return Ok(identity);
        }
        Ok(Lookup::Absent) => {}
        Ok(Lookup::Unhealthy(identity, cause)) => {
            log_rejecting_warning(request, &cause);
            return Err(reject(remove, Some(identity), cause).await);
        }
        Err(cause) => return Err(reject(remove, None, cause).await),
    }
    let timeout_ms = i64::try_from(config.pohunek_timeout.as_millis()).map_err(|error| {
        Error::config(
            "configuration_invalid",
            POHUNEK_TIMEOUT_KEY,
            Some(Box::new(error)),
        )
    })?;
    let arguments = start_arguments(
        request,
        &config.session_group,
        timeout_ms,
        config.terminal_cols,
        config.terminal_rows,
    )?;
    let environment = pohunek_environment(config, std::env::vars_os());
    let started = run(
        cancel,
        &config.pohunek_bin,
        &arguments,
        request.prompt.as_bytes(),
        &environment,
        config.pohunek_timeout,
    )
    .await;
    match find_session(config, &CancellationToken::new(), request).await {
        Ok(Lookup::Owned(identity, hooks)) => {
            log_ignored_warnings(request, &hooks);
            return Ok(identity);
        }
        Ok(Lookup::Unhealthy(identity, cause)) => {
            log_rejecting_warning(request, &cause);
            return Err(reject(remove, Some(identity), cause).await);
        }
        Err(cause) => return Err(cause),
        Ok(Lookup::Absent) => {}
    }
    match started {
        Err(error) => {
            let output = error.stdout().to_owned();
            let code = failure_code(&output);
            let (name, permanent) = repo_hooks_failure(&code)
                .or_else(|| head_fetch_failure(&code))
                .unwrap_or((SESSION_START_FAILED, false));
            let mut cause: BoxError = if code.is_empty() {
                Box::new(error)
            } else {
                Box::new(Error::pohunek_code(code, Box::new(error)))
            };
            if name == HEAD_FETCH_MISMATCH {
                let fetched = mismatch_commit(&output, &request.pull_request.head_sha);
                if !fetched.is_empty() {
                    cause = Box::new(Error::fetched_head(fetched, cause));
                }
            }
            Err(Error::workflow(name, permanent, Some(cause)))
        }
        Ok(_) => Err(response_invalid()),
    }
}

/// Logs each `hook` warning of an owned session that the review ignores.
fn log_ignored_warnings(request: &SessionRequest, warnings: &[SessionWarning]) {
    for warning in warnings {
        tracing::warn!(
            host = %request.route.host,
            session = %request.name(),
            warning_kind = %warning.kind(),
            warning_message = %warning.message(),
            "pohunek session warning ignored"
        );
    }
}

/// Logs the session warning, if any, that `cause` holds as the reason the session is rejected.
fn log_rejecting_warning(request: &SessionRequest, cause: &Error) {
    let warning = std::iter::successors(Some(cause as &(dyn StdError + 'static)), |&error| {
        error.source()
    })
    .find_map(|error| error.downcast_ref::<SessionWarning>());
    if let Some(warning) = warning {
        tracing::warn!(
            host = %request.route.host,
            session = %request.name(),
            warning_kind = %warning.kind(),
            warning_message = %warning.message(),
            "pohunek session warning rejects the session"
        );
    }
}

/// Returns the error code and permanence of a start refused for the checkout's hooks.
///
/// The CLI refuses `--no-repo-hooks` when the daemon lacks the switch, and the daemon refuses
/// a required hook event that only the skipped checkout layer could run. Both happen before
/// the session is created.
fn repo_hooks_failure(code: &str) -> Option<(&'static str, bool)> {
    match code {
        "session_new_skip_repo_hooks_unsupported" => Some((REPO_HOOKS_UNSUPPORTED, true)),
        "hook_required_skipped" => Some((HOOK_REQUIRED_SKIPPED, true)),
        _ => None,
    }
}

/// Returns the error of a failed request: `cause`, or the failed removal of an owned session.
///
/// A failed removal is `pohunek_session_cleanup_failed`, except after `pohunek_session_lost`,
/// which keeps its code: the lost runtime is the cause the operator has to fix. The start
/// path removes the sessions of failed starts again and reports any that stays.
async fn reject<R, F>(remove: &R, session: Option<SessionIdentity>, cause: Error) -> Error
where
    R: Fn(SessionIdentity) -> F,
    F: Future<Output = Result<(), Error>>,
{
    let Some(session) = session else {
        return cause;
    };
    match remove(session).await {
        Ok(()) => cause,
        Err(cleanup) => {
            let code = if error_code(&cause) == SESSION_LOST {
                SESSION_LOST
            } else {
                SESSION_CLEANUP_FAILED
            };
            Error::workflow(code, false, Some(Box::new(JoinedError { cause, cleanup })))
        }
    }
}

/// A failed removal together with the failure it followed. Both are shown, one per line.
#[derive(Debug)]
struct JoinedError {
    /// The failure that made the session unusable.
    cause: Error,
    /// The failed removal.
    cleanup: Error,
}

impl fmt::Display for JoinedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}\n{}", self.cause, self.cleanup)
    }
}

impl StdError for JoinedError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.cause)
    }
}

#[cfg(test)]
mod tests {
    use super::{PohunekSession, SessionWarning, WarningVerdict, warning_verdict};
    use crate::pohunek::decode_ok;
    use autoreview_go_compat::null_entries;

    #[test]
    fn hook_warning_with_null_detail_does_not_reject_or_rank_as_fetch() {
        let output = r#"{"ok":[{"id":"s-1","name":"review-1","warnings":[
            {"kind":"hook","message":"the installed agent hook scripts are still registered","detail":null},
            {"kind":"fetch","message":"base fetch failed","detail":"fatal: Could not resolve host: example.test"}
        ]}]}"#;
        let entries: Vec<Option<PohunekSession>> = decode_ok(output).expect("session list decodes");
        let sessions = null_entries::zero_entries(entries);
        let warnings = &sessions[0].warnings;
        assert_eq!(
            warning_verdict(&warnings[..1]),
            WarningVerdict::Usable(vec![SessionWarning::new(
                "hook",
                "the installed agent hook scripts are still registered".to_owned()
            )])
        );
        assert_eq!(
            warning_verdict(warnings),
            WarningVerdict::Fetch("pohunek_base_fetch_dns_failed", false)
        );
    }
}
