//! Author classes of the candidates: the trust a rule gives each pull request author.

// Rust guideline compliant 2026-06-26

use std::collections::BTreeMap;

use autoreview_policy::{AuthorClass, AuthorType, Authors, Permission, Untrusted};
use autoreview_schedule::phase;
use tokio_util::sync::CancellationToken;

use crate::engine::{Clock, Engine};
use crate::error::{Error, error_code};
use crate::integrations::Integrations;
use crate::model::{
    Candidate, CandidateSchedule, ClassifiedCandidates, RejectedCandidate, SkippedCandidate,
};

/// Step name of the candidate search in the retry log.
const STEP_LIST_CANDIDATES: &str = "list_candidates";

/// Reason of a pull request whose rule skips its untrusted author (`untrusted: skip`).
pub(crate) const SKIPPED_UNTRUSTED_AUTHOR: &str = "untrusted_author";

/// Returns the candidate with its author class, or `None` when the rule skips the author.
///
/// An untrusted author's candidate takes the rule of the untrusted section, so every later step
/// reads its base-checkout pipeline and outcomes. `permission` is the author's repository
/// permission, `None` below write or when it was not read.
pub(crate) fn classify_candidate(
    authors: &Authors,
    mut candidate: Candidate,
    permission: Option<Permission>,
) -> Option<Candidate> {
    let pr = &candidate.pull_request;
    let author_type = AuthorType::from_typename(&pr.author_type);
    let class = authors.class(&pr.author, author_type, pr.fork, permission);
    if class == AuthorClass::Trusted {
        candidate.author_class = Some(class);
        return Some(candidate);
    }
    match authors {
        Authors::Restricted {
            untrusted: Untrusted::Review(review),
            ..
        } => {
            candidate.rule = review.rule(&candidate.rule);
            candidate.author_class = Some(AuthorClass::Untrusted);
            Some(candidate)
        }
        // Trusted any never yields an untrusted class; dropping the candidate is the safe side.
        Authors::Restricted {
            untrusted: Untrusted::Skip,
            ..
        }
        | Authors::Any => None,
    }
}

impl<I: Integrations, C: Clock> Engine<I, C> {
    /// Lists the candidates of every credential and resolves the author class of each one.
    ///
    /// A pull request counts only from the search of the credential that serves its
    /// repository. A credential whose search fails is skipped and named in the result. Each
    /// search runs once, without the step retries.
    ///
    /// The permission is read only when it can change the class, once per author and
    /// repository in a pass. A candidate whose rule skips untrusted authors is listed as skipped,
    /// and one without an authors section is dropped, each with a log line. A candidate whose
    /// permission read fails is rejected with the read's code, so it is never reviewed as
    /// trusted and the other candidates go on; the next pass reads it again. The trust section
    /// is the candidate's own, from the policy match that gave its rule.
    ///
    /// Each candidate whose stored schedule record of the same head and review request is
    /// `failed` carries that phase and error code in `schedule`.
    ///
    /// # Errors
    ///
    /// Returns the search error when every credential fails, the error of a search or a
    /// permission read after a cancel, and the error of the store.
    pub async fn list_classified(
        &self,
        cancel: &CancellationToken,
    ) -> Result<ClassifiedCandidates, Error> {
        let mut listed = self.classify_listed(cancel, false).await?;
        let state = self.store.load_discovery()?;
        for candidate in &mut listed.candidates {
            let pr = &candidate.pull_request;
            let identity = pr.target().identity();
            if let Some(record) = state.schedule.get(&pr.key())
                && record.identity == identity
                && record.phase == phase::FAILED
            {
                candidate.schedule = Some(CandidateSchedule {
                    phase: record.phase.clone(),
                    error_code: record.error_code.clone(),
                });
            }
        }
        Ok(listed)
    }

    /// Lists and classifies as [`Engine::list_classified`]; `retried` adds the step retries.
    ///
    /// A discovery pass retries each credential's search; the `candidates` command does not.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Engine::list_classified`].
    pub(crate) async fn classify_listed(
        &self,
        cancel: &CancellationToken,
        retried: bool,
    ) -> Result<ClassifiedCandidates, Error> {
        let (searches, failed_credentials) = self
            .search_each(STEP_LIST_CANDIDATES, retried, cancel, |credential| {
                self.integration.list_candidates(cancel, credential)
            })
            .await?;
        let mut listed = Vec::new();
        let mut rejected = Vec::new();
        for (credential, list) in searches {
            let owned = |repository: &str| {
                (self.config.credentials.serving(repository))
                    .is_ok_and(|serving| serving.name == credential.name)
            };
            let found = list.candidates.into_iter();
            listed.extend(found.filter(|item| owned(&item.pull_request.repository)));
            rejected.extend(
                list.rejected
                    .into_iter()
                    .filter(|item| owned(&item.repository)),
            );
        }
        let mut candidates = Vec::new();
        let mut skipped = Vec::new();
        // A failed read is kept as its code, so a failing author costs one read per pass.
        let mut reads: BTreeMap<(String, String), Result<Option<Permission>, String>> =
            BTreeMap::new();
        for candidate in listed {
            let pr = &candidate.pull_request;
            let review_id = pr.review_id();
            let Some(authors) = candidate.authors.clone() else {
                tracing::info!(
                    review_id = %review_id,
                    "candidate is not covered by the policy"
                );
                continue;
            };
            let author_type = AuthorType::from_typename(&pr.author_type);
            let permission = if authors.needs_permission(&pr.author, author_type, pr.fork) {
                let key = (pr.repository.clone(), pr.author.clone());
                let read = if let Some(read) = reads.get(&key) {
                    read.clone()
                } else {
                    let read = match self
                        .integration
                        .author_permission(cancel, &pr.repository, &pr.author)
                        .await
                    {
                        Err(err) if cancel.is_cancelled() => return Err(err),
                        Err(err) => Err(error_code(&err).to_owned()),
                        Ok(permission) => Ok(permission),
                    };
                    reads.insert(key, read.clone());
                    read
                };
                match read {
                    Ok(permission) => permission,
                    Err(code) => {
                        tracing::warn!(
                            review_id = %review_id,
                            error_code = %code,
                            "author permission read failed"
                        );
                        rejected.push(RejectedCandidate {
                            repository: pr.repository.clone(),
                            number: pr.number,
                            code,
                            permission_login: Some(pr.author.clone()),
                        });
                        continue;
                    }
                }
            } else {
                None
            };
            let skip = SkippedCandidate {
                repository: pr.repository.clone(),
                number: pr.number,
                author: pr.author.clone(),
                fork: pr.fork,
                author_class: AuthorClass::Untrusted,
                reason: SKIPPED_UNTRUSTED_AUTHOR.to_owned(),
            };
            match classify_candidate(&authors, candidate, permission) {
                Some(classified) => candidates.push(classified),
                None => {
                    tracing::info!(
                        review_id = %review_id,
                        author_class = AuthorClass::Untrusted.as_str(),
                        fork = skip.fork,
                        "untrusted author skipped"
                    );
                    skipped.push(skip);
                }
            }
        }
        Ok(ClassifiedCandidates {
            candidates,
            rejected,
            skipped,
            failed_credentials,
        })
    }
}

#[cfg(test)]
mod tests {
    use autoreview_policy::{
        AuthorClass, Authors, Checkout, OnClean, OnFindings, OnNotes, Permission, Pipeline, Rule,
        TrustedAuthors, Untrusted, UntrustedReview,
    };

    use super::classify_candidate;
    use crate::model::{Candidate, PullRequest};

    /// A candidate of an approving rule with a head checkout, by `author`.
    fn candidate(author: &str, fork: bool) -> Candidate {
        Candidate {
            pull_request: PullRequest {
                repository: "public/widget".to_owned(),
                number: 7,
                author: author.to_owned(),
                author_type: "User".to_owned(),
                fork,
                ..PullRequest::default()
            },
            rule: Rule {
                match_glob: "public/*".to_owned(),
                pipeline: Pipeline {
                    name: "full".to_owned(),
                    checkout: Checkout::Head,
                    ..Pipeline::default()
                },
                on_findings: OnFindings::RequestChanges,
                on_clean: OnClean::Approve,
                on_notes: OnNotes::Comment,
                ..Rule::default()
            },
            author_class: None,
            authors: None,
            schedule: None,
        }
    }

    /// Trusts `maintainer` and anyone with maintain; `untrusted` is what everyone else gets.
    fn authors(untrusted: Untrusted) -> Authors {
        Authors::Restricted {
            trusted: TrustedAuthors {
                logins: vec!["maintainer".to_owned()],
                permission: Some(Permission::Maintain),
            },
            untrusted,
        }
    }

    #[test]
    fn untrusted_candidates_take_the_untrusted_rule_or_are_skipped() {
        let light = Pipeline {
            name: "light".to_owned(),
            checkout: Checkout::Base,
            ..Pipeline::default()
        };
        let review = authors(Untrusted::Review(Box::new(UntrustedReview {
            pipeline: light,
            on_findings: OnFindings::Comment,
            on_clean: OnClean::Await,
        })));
        let trusted =
            classify_candidate(&review, candidate("member", false), Some(Permission::Admin))
                .expect("an admin is reviewed");
        assert!(
            trusted.author_class == Some(AuthorClass::Trusted)
                && trusted.rule.on_clean == OnClean::Approve
                && trusted.rule.pipeline.name == "full",
            "a trusted author keeps the rule: {trusted:?}"
        );
        let untrusted = classify_candidate(&review, candidate("member", true), None)
            .expect("an untrusted author is reviewed");
        let rule = &untrusted.rule;
        assert!(
            untrusted.author_class == Some(AuthorClass::Untrusted)
                && rule.match_glob == "public/*"
                && rule.pipeline.name == "light"
                && rule.pipeline.checkout == Checkout::Base
                && rule.on_findings == OnFindings::Comment
                && rule.on_clean == OnClean::Await
                && rule.on_notes == OnNotes::Unset
                && rule.human_review.is_none(),
            "an untrusted author gets the untrusted rule: {untrusted:?}"
        );
        let skip = authors(Untrusted::Skip);
        assert!(
            classify_candidate(&skip, candidate("stranger", true), None).is_none()
                && classify_candidate(&skip, candidate("maintainer", true), None).is_some(),
            "skip drops only untrusted authors"
        );
    }
}
