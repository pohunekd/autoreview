//! The engine's side effects over the `gh` CLI, the pohunek CLI and the notifiers.
//!
//! Each method of [`Integrations`] hands its arguments to one client method.

// Rust guideline compliant 2026-06-26

use std::collections::BTreeSet;
use std::time::Duration;

use autoreview_engine::Error;
use autoreview_engine::config::{Config, Credential};
use autoreview_engine::integrations::{
    ChangedFiles, CommentableLines, CommitRead, GitHubReview, GuardTexts, HeadCheckoutHooks,
    Integrations, PullRequestSignals, PullRequestState, RangeFiles, ReadiedDraft, RepositoryFile,
    ReviewRequestList, SessionRequest, TokenAnswer,
};
use autoreview_engine::model::{
    CandidateList, Discussion, HostCapacity, LinkedIssues, PriorFinding, ProjectRoute,
    PublishResult, PullRequest, PullRequestText, SessionIdentity,
};
use autoreview_engine::notify::Notification;
use autoreview_guard::FieldKind;
use autoreview_policy::{Permission, Policy, Protocol, Trigger};
use reqwest::Client;
use tokio_util::sync::CancellationToken;

use crate::github::GitHub;
use crate::notify::{self, Backends};
use crate::pohunek::{self, output, sessions};

/// Configuration key named when the configuration holds no policy.
const POLICY_KEY: &str = "policy_file";

/// The [`Integrations`] of the engine: GitHub, pohunek and the notification backends.
///
/// The tokens of the configuration are left out of the `Debug` output. Once the token of a call
/// is cancelled, the call starts no child process or request, and one in flight is stopped.
/// `ensure_session` still reads the session list after a start and removes a rejected session,
/// even when the call is cancelled, so that a start the daemon accepted is still found.
#[derive(Debug)]
pub struct External {
    /// The engine configuration without its policy; the pohunek calls read their settings here.
    config: Config,
    /// The review policy that discovery searches with.
    policy: Policy,
    /// The `gh` client and the credentials of its calls.
    github: GitHub,
    /// The notification backends by name.
    backends: Backends,
    /// The HTTP client of the notification requests.
    http: Client,
}

impl External {
    /// Creates the integrations from the engine configuration.
    ///
    /// Each `gh` call that acts on a repository gets the token and the login of the credential
    /// that serves it; a search or a token check gets those of the credential it runs for.
    ///
    /// # Errors
    ///
    /// Returns `configuration_invalid` for `policy_file` when the configuration holds no
    /// policy, `matrix_unavailable` when the HTTP client cannot be built, and
    /// `webhook_unavailable` when the webhook client cannot be built.
    pub fn new(mut config: Config) -> Result<Self, Error> {
        let policy = config.policy.take().ok_or_else(|| {
            Error::config(
                "configuration_invalid",
                POLICY_KEY,
                Some("the configuration holds no policy".into()),
            )
        })?;
        let http = Client::builder()
            .timeout(config.matrix_timeout)
            .build()
            .map_err(|error| Error::workflow("matrix_unavailable", false, Some(Box::new(error))))?;
        let github = GitHub::new(&config);
        let backends = Backends::new(
            &config.notify,
            config.matrix_max_characters,
            config.matrix_timeout,
        )?;
        Ok(Self {
            config,
            policy,
            github,
            backends,
            http,
        })
    }

    /// Returns the version of the pohunek CLI at `pohunek.bin` when the engine supports it.
    ///
    /// # Errors
    ///
    /// Returns `pohunek_version_invalid` or `pohunek_version_unsupported` for `pohunek.bin`.
    pub async fn pohunek_version(&self, cancel: &CancellationToken) -> Result<String, Error> {
        pohunek::version::checked_version(&self.config, cancel).await
    }
}

impl Integrations for External {
    async fn list_candidates(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
    ) -> Result<CandidateList, Error> {
        self.github
            .list_candidates(cancel, &self.policy, credential)
            .await
    }

    async fn ready_drafts(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
    ) -> Result<Vec<ReadiedDraft>, Error> {
        self.github
            .ready_drafts(cancel, &self.policy, credential)
            .await
    }

    async fn get_pull_request(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        repository: &str,
        number: i64,
        trigger: &Trigger,
    ) -> Result<PullRequest, Error> {
        self.github
            .get_pull_request(cancel, credential, repository, number, trigger, false)
            .await
    }

    async fn read_pull_request_state(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        repository: &str,
        number: i64,
    ) -> Result<PullRequestState, Error> {
        self.github
            .read_pull_request_state(cancel, credential, repository, number)
            .await
    }

    async fn author_permission(
        &self,
        cancel: &CancellationToken,
        repository: &str,
        login: &str,
    ) -> Result<Option<Permission>, Error> {
        self.github
            .author_permission(cancel, repository, login)
            .await
    }

    async fn check_token(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
    ) -> Result<TokenAnswer, Error> {
        self.github.check_token(cancel, credential).await
    }

    async fn host_routes(
        &self,
        cancel: &CancellationToken,
        host: &str,
        repository: &str,
        sources: &[String],
    ) -> Result<Vec<ProjectRoute>, Error> {
        pohunek::host_routes(&self.config, cancel, host, repository, sources).await
    }

    async fn host_capacity(
        &self,
        cancel: &CancellationToken,
        host: &str,
        timeout: Duration,
    ) -> Result<HostCapacity, Error> {
        pohunek::host_capacity(&self.config, cancel, host, timeout).await
    }

    async fn fetch_ref_supported(
        &self,
        cancel: &CancellationToken,
        host: &str,
    ) -> Result<bool, Error> {
        pohunek::fetch_ref_supported(&self.config, cancel, host).await
    }

    async fn head_checkout_hooks(
        &self,
        cancel: &CancellationToken,
        host: &str,
    ) -> Result<HeadCheckoutHooks, Error> {
        pohunek::head_checkout_hooks(&self.config, cancel, host).await
    }

    async fn ensure_session(
        &self,
        cancel: &CancellationToken,
        request: &SessionRequest,
    ) -> Result<SessionIdentity, Error> {
        // A rejected session is removed even after `cancel` fires, so the removal gets its own
        // token.
        let remove = |session: SessionIdentity| async move {
            output::remove_session_confirmed(&self.config, &CancellationToken::new(), &session)
                .await
        };
        sessions::ensure_session(&self.config, cancel, request, &remove).await
    }

    /// Returns the session of the request's name, or `None` when there is none.
    ///
    /// An owned session that is unhealthy is returned too, so that the caller removes it.
    async fn find_session(
        &self,
        cancel: &CancellationToken,
        request: &SessionRequest,
    ) -> Result<Option<SessionIdentity>, Error> {
        match sessions::find_session(&self.config, cancel, request).await? {
            sessions::Lookup::Absent => Ok(None),
            sessions::Lookup::Owned(identity, _) | sessions::Lookup::Unhealthy(identity, _) => {
                Ok(Some(identity))
            }
        }
    }

    async fn session_output(
        &self,
        cancel: &CancellationToken,
        session: &SessionIdentity,
        protocol: Protocol,
    ) -> Result<Option<Vec<u8>>, Error> {
        output::session_output(&self.config, cancel, session, protocol).await
    }

    async fn remove_session_confirmed(
        &self,
        cancel: &CancellationToken,
        session: &SessionIdentity,
    ) -> Result<(), Error> {
        output::remove_session_confirmed(&self.config, cancel, session).await
    }

    async fn list_commentable_lines(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        pull_request: &PullRequest,
    ) -> Result<CommentableLines, Error> {
        self.github
            .commentable_lines(cancel, credential, pull_request)
            .await
    }

    async fn list_changed_files(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        pull_request: &PullRequest,
    ) -> Result<ChangedFiles, Error> {
        self.github
            .changed_files(cancel, credential, pull_request)
            .await
    }

    async fn read_range_files(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        repository: &str,
        base: &str,
        head: &str,
    ) -> Result<RangeFiles, Error> {
        self.github
            .range_files(cancel, credential, repository, base, head)
            .await
    }

    async fn list_discussion(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        pull_request: &PullRequest,
        prior: &[PriorFinding],
    ) -> Result<Discussion, Error> {
        self.github
            .list_discussion(
                cancel,
                credential,
                pull_request,
                prior,
                self.config.max_discussion_characters,
            )
            .await
    }

    async fn list_closing_issues(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        pull_request: &PullRequest,
    ) -> Result<LinkedIssues, Error> {
        (self.github)
            .list_closing_issues(cancel, credential, pull_request)
            .await
    }

    async fn read_pull_request_text(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        pull_request: &PullRequest,
    ) -> Result<PullRequestText, Error> {
        (self.github)
            .pull_request_text(cancel, credential, pull_request)
            .await
    }

    async fn read_commit(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        repository: &str,
        sha: &str,
    ) -> Result<CommitRead, Error> {
        (self.github)
            .commit(cancel, credential, repository, sha)
            .await
    }

    async fn read_blob_ids(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        repository: &str,
        first: (&str, &str),
        second: (&str, &str),
    ) -> Result<[Option<String>; 2], Error> {
        (self.github)
            .blob_ids(cancel, credential, repository, first, second)
            .await
    }

    async fn read_repository_file(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        repository: &str,
        sha: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<RepositoryFile, Error> {
        (self.github)
            .read_repository_file(cancel, credential, repository, sha, path, max_bytes)
            .await
    }

    async fn read_guard_texts(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        pull_request: &PullRequest,
        fields: &BTreeSet<FieldKind>,
        max_bytes: usize,
        publisher: &str,
    ) -> Result<GuardTexts, Error> {
        (self.github)
            .guard_texts(
                cancel,
                credential,
                pull_request,
                fields,
                max_bytes,
                publisher,
            )
            .await
    }

    async fn linear_history(
        &self,
        cancel: &CancellationToken,
        repository: &str,
        previous: &str,
        head: &str,
    ) -> Result<bool, Error> {
        self.github
            .linear_history(cancel, repository, previous, head)
            .await
    }

    async fn publish_review(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        pull_request: &PullRequest,
        review: &GitHubReview,
    ) -> Result<PublishResult, Error> {
        self.github
            .publish_review(cancel, credential, pull_request, review)
            .await
    }

    async fn find_published_review(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        pull_request: &PullRequest,
        review: &GitHubReview,
    ) -> Result<Option<PublishResult>, Error> {
        self.github
            .published_review(cancel, credential, pull_request, review)
            .await
    }

    async fn read_pull_request_signals(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        repository: &str,
        number: i64,
    ) -> Result<PullRequestSignals, Error> {
        self.github
            .pull_request_signals(cancel, credential, repository, number)
            .await
    }

    async fn notify(
        &self,
        cancel: &CancellationToken,
        backend: &str,
        notification: &Notification,
    ) -> Result<(), Error> {
        let found = self.backends.get(backend)?;
        notify::deliver(&self.http, backend, found, cancel, notification, true).await
    }

    async fn notify_unmuted(
        &self,
        cancel: &CancellationToken,
        backend: &str,
        notification: &Notification,
    ) -> Result<(), Error> {
        let found = self.backends.get(backend)?;
        notify::deliver(&self.http, backend, found, cancel, notification, false).await
    }

    async fn list_review_requests(
        &self,
        cancel: &CancellationToken,
        credential: &Credential,
        max: i64,
    ) -> Result<ReviewRequestList, Error> {
        self.github
            .list_review_requests(cancel, credential, max)
            .await
    }

    async fn send_queue_digest(
        &self,
        cancel: &CancellationToken,
        backend: &str,
        transaction: &str,
        plain: &str,
        formatted: &str,
    ) -> Result<(), Error> {
        let found = self.backends.get(backend)?;
        notify::deliver_queue(&self.http, found, cancel, transaction, plain, formatted).await
    }
}
