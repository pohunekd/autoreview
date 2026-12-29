//! The engine's data model: pull requests, review inputs, results, records and their identifiers.
//!
//! The serde shapes are the stored JSON, so every existing row reads unchanged.

// Rust guideline compliant 2026-06-26

pub(crate) mod finding;
pub(crate) mod host_state;
pub(crate) mod ids;
pub(crate) mod pull_request;
pub(crate) mod review;
pub(crate) mod review_request;

#[doc(inline)]
pub use finding::{Finding, ReviewerResult, ReviewerSummary};
#[doc(inline)]
pub use host_state::{
    HOST_STATE_UNAVAILABLE, HostCapacity, HostCpu, HostGpu, HostMemory, HostModels, HostPolicy,
    HostWindow,
};
#[doc(inline)]
pub use ids::{
    HEAD_PREFIX_MIN_LEN, SHA_LEN, WORKFLOW_ID_PREFIX, branch_valid, head_prefix_valid,
    pull_request_url_valid, repository_valid, sha_valid,
};
#[doc(inline)]
pub use pull_request::{
    Candidate, CandidateList, CandidateSchedule, ClassifiedCandidates, NotesHandoff, PriorFinding,
    ProjectRoute, PullRequest, REJECTED_CANDIDATE_CODES, RejectedCandidate, ReviewInput,
    ReviewScope, RunLimits, SkippedCandidate,
};
#[doc(inline)]
pub use review::{
    ApprovalDecision, ApprovalResult, ApproveRequest, Artifact, AwaitRecord, Decision, Discussion,
    DiscussionComment, DiscussionThread, FindingCheck, GuardOutcome, GuardSignal, IntentOutcome,
    LinkedIssue, LinkedIssues, Outcome, PollResult, PriorCheck, PriorResult, PriorVerdict,
    PublishResult, PublishedRecord, PullRequestText, ResolveRequest, ResolveResult, RetryRequest,
    RetryResult, ReviewOutcome, ReviewRulesOutcome, SessionIdentity, Verification, prior_key,
};
#[doc(inline)]
pub use review_request::{RequestStatus, RequestedReviewer, request_status, team_listed};
