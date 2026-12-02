//! Reading and validating the policy file and the prompt files it references.

// Rust guideline compliant 2026-06-26

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde::de::{self, Deserializer, Unexpected, Visitor};
use serde_saphyr::granit_parser::{Event as YamlEvent, Parser, ScalarStyle, Tag};

use crate::Error;
use crate::author_limit::{AuthorLimit, FileAuthorLimit, parse_author_limit, present};
use crate::authors::{Authors, FileAuthors, parse_authors, user_login_valid};
use crate::digest::digest_of;
use crate::guard::{FileGuard, parse_guard};
use crate::human_review::{FileHumanReview, parse_human_review};
use crate::types::{
    Checkout, EVENTS, Event, IntentCheck, Level, MAX_APPROVAL_HOURS, MAX_POLICY_BYTES,
    MAX_PROMPT_BYTES, MAX_REVIEWERS_PER_PR, MAX_RULES, OPTIONAL_EVENTS, OnClean, OnFindings,
    OnNotes, Pipeline, Policy, Protocol, REPUBLISHED_PREFIX, RepositoryReviewRules, Reviewer, Rule,
    Trigger, TriggerKind, VERIFIER_REVIEWER_ID, Verifier, is_finding_prefix, is_identifier,
    is_label, is_owner, is_profile, is_repo_name, is_source,
};

/// Most characters a reviewer label may have.
const MAX_REVIEWER_LABEL_CHARS: usize = 64;

/// The only policy file version.
const POLICY_VERSION: i64 = 1;

/// The only accepted value of unmatched.
const UNMATCHED_SKIP: &str = "skip";

/// Prefix of a label trigger.
const LABEL_TRIGGER_PREFIX: &str = "label:";

/// The `notifications` key of the weekly report in the review queue digest.
const WEEKLY_REPORT: &str = "weekly_report";

/// Severities a blocking finding can have, so the only ones a verifier can demote.
const BLOCKING_SEVERITIES: &[&str] = &["critical", "high"];

/// The only `%YAML` directive version a policy file may use, as major and minor.
const GO_YAML_VERSION: (u32, u32) = (1, 1);

/// Error for a `%YAML` directive of another version.
const INCOMPATIBLE_DOCUMENT: &str = "yaml: found incompatible YAML document";

/// Error for a merge value that is not a mapping or a sequence of mappings.
const MERGE_NOT_MAPPING: &str = "yaml: map merge requires map or sequence of maps as the value";

/// The YAML merge key.
const MERGE_KEY: &str = "<<";

/// Handle of the YAML core schema tags.
const CORE_TAG_HANDLE: &str = "tag:yaml.org,2002:";

/// Suffix of the core schema merge tag.
const MERGE_TAG_SUFFIX: &str = "merge";

/// Handle of the non-specific tag `!`.
const NON_SPECIFIC_TAG_HANDLE: &str = "!";

/// Reads the prompt at a path as written in the policy file.
type ReadPrompt<'a> = &'a dyn Fn(&str) -> io::Result<Vec<u8>>;

/// A reviewer as written in the policy file.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileReviewer {
    /// Protocol name.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    protocol: String,
    /// Agent profile name.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    agent_profile: String,
    /// Display label.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    label: String,
    /// Finding prefix letter.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    finding_prefix: String,
}

/// A pipeline as written in the policy file.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FilePipeline {
    /// Reviewer ids of a full review.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    reviewers: Vec<String>,
    /// Reviewer ids of an incremental review.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    incremental_reviewers: Vec<String>,
    /// Prompt path relative to the policy directory.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    prompt: String,
    /// Checkout name.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    checkout: String,
    /// Project source names.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    project_sources: Vec<String>,
    /// Verifier section, absent for unchecked findings.
    verifier: Option<FileVerifier>,
    /// Intent check name; absent means off, null is refused.
    #[serde(deserialize_with = "present")]
    intent_check: Option<Option<String>>,
    /// Repository review rules mode; required, null is refused.
    #[serde(deserialize_with = "present")]
    repository_review_rules: Option<Option<String>>,
}

/// A verifier as written in the policy file.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileVerifier {
    /// Reviewer id of the verifier.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    reviewer: String,
    /// Prompt path relative to the policy directory.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    prompt: String,
    /// Severities whose demotion escalates to the user.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    escalate_severities: Vec<String>,
    /// Blocking findings count that escalates to the user.
    #[serde(deserialize_with = "go_int")]
    escalate_count: i64,
}

/// A repository rule as written in the policy file.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileRule {
    /// Repository glob.
    #[serde(
        rename = "match",
        deserialize_with = "autoreview_go_compat::null_default::deserialize"
    )]
    match_glob: String,
    /// Trigger text.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    trigger: String,
    /// Pipeline name.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    pipeline: String,
    /// Outcome name for findings.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    on_findings: String,
    /// Outcome name for clean reviews.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    on_clean: String,
    /// Outcome name for notes-only reviews; empty when unset.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    on_notes: String,
    /// Human review section, absent when the rule has none.
    human_review: Option<FileHumanReview>,
    /// Authors section; absent or null is refused, because no rule trusts by default.
    authors: Option<FileAuthors>,
    /// Author limit; absent sets no limit, null is refused.
    #[serde(deserialize_with = "present")]
    author_limit: Option<Option<FileAuthorLimit>>,
    /// Text guard; absent sets no guard, null is refused.
    #[serde(deserialize_with = "present")]
    guard: Option<Option<FileGuard>>,
}

/// The approval section of the policy file.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileApproval {
    /// Hours a review waits for the user's approval.
    #[serde(deserialize_with = "go_int")]
    timeout_hours: i64,
}

/// The notes_handoff section of the policy file.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileNotesHandoff {
    /// Hours handed-off notes wait before the user is reminded.
    #[serde(deserialize_with = "go_int")]
    reminder_hours: i64,
}

/// The policy file as written.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FilePolicy {
    /// File format version.
    #[serde(deserialize_with = "go_int")]
    version: i64,
    /// Reviewers by id.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    reviewers: BTreeMap<String, FileReviewer>,
    /// Pipelines by name.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    pipelines: BTreeMap<String, FilePipeline>,
    /// Repository rules in priority order.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    repositories: Vec<FileRule>,
    /// What happens to repositories no rule matches.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    unmatched: String,
    /// Approval settings.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    approval: FileApproval,
    /// Notes handoff settings, absent when no rule hands notes off.
    notes_handoff: Option<FileNotesHandoff>,
    /// Level names by event name; a null level reads as empty.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    notifications: BTreeMap<String, Option<String>>,
    /// Coding agents that open drafts and never mark them ready for review.
    #[serde(deserialize_with = "autoreview_go_compat::null_default::deserialize")]
    ready_draft_authors: Vec<String>,
}

/// Reads an integer field; null reads as zero and quoted text is refused.
///
/// A leading-zero integer such as `030` is refused: serde_saphyr reads it as a float, which
/// this reader does not accept.
fn go_int<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    deserializer.deserialize_any(GoIntVisitor)
}

/// Accepts a YAML integer or null for go_int.
struct GoIntVisitor;

impl Visitor<'_> for GoIntVisitor {
    type Value = i64;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an integer")
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(value)
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        i64::try_from(value).map_err(|_| E::invalid_value(Unexpected::Unsigned(value), &self))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(0)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(0)
    }
}

/// Reads the policy file and the prompt files it references.
///
/// Prompt paths are relative to the policy file and must stay inside its directory.
///
/// # Errors
///
/// Returns [`Error::PolicyFile`] when the policy file cannot be read or exceeds its size limit, and
/// any error of [`parse`].
pub fn load(path: &Path) -> Result<Policy, Error> {
    let data = read_bounded(path, MAX_POLICY_BYTES).map_err(|source| Error::PolicyFile {
        path: path.to_path_buf(),
        source,
    })?;
    // A root or empty path has no parent, so its directory is taken as "/" or ".". A prompt
    // path joined onto "/" or "" names the same file.
    let directory = path.parent().unwrap_or(path);
    parse(&data, |relative| {
        read_bounded(&directory.join(relative), MAX_PROMPT_BYTES)
    })
}

/// Reads a file of at most limit bytes.
fn read_bounded(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let limit_u64 = u64::try_from(limit).map_err(io::Error::other)?;
    let mut limited = file.take(limit_u64.saturating_add(1));
    let mut buffer = Vec::new();
    let read = limited.read_to_end(&mut buffer)?;
    if read > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("file exceeds {limit} bytes"),
        ));
    }
    Ok(buffer)
}

/// Validates a policy document; read_prompt returns the content of a prompt path as written.
///
/// # Errors
///
/// Returns an error when the document is not one YAML document of the policy structure or breaks
/// a policy rule, or when a prompt cannot be read or is not valid prompt text.
pub fn parse(
    data: &[u8],
    read_prompt: impl Fn(&str) -> io::Result<Vec<u8>>,
) -> Result<Policy, Error> {
    let text = std::str::from_utf8(data).map_err(|error| Error::InvalidYaml {
        message: error.to_string(),
    })?;
    if let Some(message) = go_yaml_refusal(text) {
        return Err(Error::InvalidYaml {
            message: message.to_owned(),
        });
    }
    let document: FilePolicy = serde_saphyr::from_str(text).map_err(|error| yaml_error(&error))?;
    if document.version != POLICY_VERSION {
        return Err(Error::Version);
    }
    if document.unmatched != UNMATCHED_SKIP {
        return Err(Error::Unmatched);
    }
    if !(1..=MAX_APPROVAL_HOURS).contains(&document.approval.timeout_hours) {
        return Err(Error::ApprovalTimeout {
            max: MAX_APPROVAL_HOURS,
        });
    }
    let reviewers = parse_reviewers(&document.reviewers)?;
    let pipelines = parse_pipelines(&document.pipelines, &reviewers, &read_prompt)?;
    let (rules, rule_authors) = parse_rules(&document.repositories, &pipelines)?;
    let author_limits = parse_author_limits(&document.repositories)?;
    let (notifications, weekly_report) = parse_notifications(&document.notifications)?;
    let reminder_hours = parse_notes_handoff(document.notes_handoff.as_ref(), &rules)?;
    let mut authors = Vec::new();
    for author in &document.ready_draft_authors {
        if !is_owner(author) || authors.contains(author) {
            return Err(Error::ReadyDraftAuthor {
                author: author.clone(),
            });
        }
        authors.push(author.clone());
    }
    authors.sort();
    let digest = digest_of(
        &rules,
        &rule_authors,
        &author_limits,
        &notifications,
        document.approval.timeout_hours,
        reminder_hours,
        &authors,
    );
    Ok(Policy {
        rules,
        authors: rule_authors,
        author_limits,
        ready_draft_authors: authors,
        notifications,
        weekly_report,
        approval_timeout: Duration::from_hours(document.approval.timeout_hours.unsigned_abs()),
        handoff_reminder: Duration::from_hours(reminder_hours.unsigned_abs()),
        digest,
    })
}

/// What an alias names, as the merge check classifies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    /// A mapping.
    Mapping,
    /// A sequence or a scalar.
    Other,
}

/// The collection that holds the next node, while walking parser events.
#[derive(Debug)]
enum Frame {
    /// A mapping and the role of its next node.
    Mapping {
        /// Whether the next node is a key.
        key: bool,
        /// Whether the next node is the value of a merge key.
        merge: bool,
    },
    /// A sequence.
    Sequence {
        /// Whether the sequence is the value of a merge key.
        merge: bool,
    },
}

/// Returns the refusal for YAML that serde_saphyr reads but the policy rejects.
///
/// These are a `%YAML` directive other than 1.1 and a merge value other than a mapping, an alias
/// of a mapping or a sequence of those (the yaml.v3 `decoder.merge` rule). Only the first
/// document is walked. A parser error returns `None`, so serde_saphyr reports it: the whole
/// document is parsed before a merge is decoded, while a directive fails before the document
/// content is read.
fn go_yaml_refusal(text: &str) -> Option<&'static str> {
    let mut anchors: BTreeMap<usize, NodeKind> = BTreeMap::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut merge_refused = false;
    for item in Parser::new_from_str(text) {
        let Ok((event, _)) = item else {
            return None;
        };
        match event {
            YamlEvent::DocumentStart(_, Some(version))
                if (version.major, version.minor) != GO_YAML_VERSION =>
            {
                return Some(INCOMPATIBLE_DOCUMENT);
            }
            YamlEvent::DocumentEnd => break,
            YamlEvent::Scalar(value, style, anchor, tag) => {
                record_anchor(&mut anchors, anchor, NodeKind::Other);
                merge_refused |= !merge_accepts(&stack, NodeKind::Other, false);
                let merge_key = value == MERGE_KEY && is_merge_key_tag(style, tag.as_deref());
                finish_node(&mut stack, merge_key);
            }
            YamlEvent::Alias(anchor) => {
                let kind = if anchors.get(&anchor) == Some(&NodeKind::Mapping) {
                    NodeKind::Mapping
                } else {
                    NodeKind::Other
                };
                merge_refused |= !merge_accepts(&stack, kind, false);
                finish_node(&mut stack, false);
            }
            YamlEvent::MappingStart(_, anchor, _) => {
                record_anchor(&mut anchors, anchor, NodeKind::Mapping);
                merge_refused |= !merge_accepts(&stack, NodeKind::Mapping, false);
                stack.push(Frame::Mapping {
                    key: true,
                    merge: false,
                });
            }
            YamlEvent::SequenceStart(_, anchor, _) => {
                record_anchor(&mut anchors, anchor, NodeKind::Other);
                merge_refused |= !merge_accepts(&stack, NodeKind::Other, true);
                let merge = matches!(
                    stack.last(),
                    Some(Frame::Mapping {
                        key: false,
                        merge: true
                    })
                );
                stack.push(Frame::Sequence { merge });
            }
            YamlEvent::MappingEnd | YamlEvent::SequenceEnd => {
                stack.pop();
                finish_node(&mut stack, false);
            }
            _ => {}
        }
    }
    merge_refused.then_some(MERGE_NOT_MAPPING)
}

/// Records the kind of an anchored node; anchor 0 means the node has no anchor.
fn record_anchor(anchors: &mut BTreeMap<usize, NodeKind>, anchor: usize, kind: NodeKind) {
    if anchor != 0 {
        anchors.insert(anchor, kind);
    }
}

/// Reports whether the merge accepts a node of kind at the position the stack names.
///
/// A merge value may be a mapping or a sequence; an entry of that sequence must be a mapping.
/// Nodes outside a merge value are always accepted.
fn merge_accepts(stack: &[Frame], kind: NodeKind, sequence: bool) -> bool {
    match stack.last() {
        Some(Frame::Mapping {
            key: false,
            merge: true,
        }) => kind == NodeKind::Mapping || sequence,
        Some(Frame::Sequence { merge: true }) => kind == NodeKind::Mapping,
        _ => true,
    }
}

/// Moves the parent mapping from a finished key to its value, or from a value to the next key.
fn finish_node(stack: &mut [Frame], merge_key: bool) {
    if let Some(Frame::Mapping { key, merge }) = stack.last_mut() {
        *merge = *key && merge_key;
        *key = !*key;
    }
}

/// Reports whether a `<<` scalar is a merge key: plain without a tag, `!` or `!!merge`.
fn is_merge_key_tag(style: ScalarStyle, tag: Option<&Tag>) -> bool {
    match tag {
        None => style == ScalarStyle::Plain,
        Some(tag) => {
            (tag.handle() == CORE_TAG_HANDLE && tag.suffix() == MERGE_TAG_SUFFIX)
                || (tag.handle() == NON_SPECIFIC_TAG_HANDLE && tag.suffix().is_empty())
        }
    }
}

/// Maps a YAML reader error to the policy error.
///
/// Unknown and repeated keys keep the wording that earlier releases reported.
fn yaml_error(error: &serde_saphyr::Error) -> Error {
    let without = error.without_snippet();
    match without {
        serde_saphyr::Error::MultipleDocuments { .. } => Error::MultipleDocuments,
        serde_saphyr::Error::SerdeUnknownField {
            field, location, ..
        } => Error::InvalidYaml {
            message: format!("line {}: field {field} not found", location.line()),
        },
        serde_saphyr::Error::DuplicateMappingKey {
            key: Some(key),
            location,
            ..
        } => Error::InvalidYaml {
            message: format!(
                "line {}: mapping key {key:?} already defined",
                location.line()
            ),
        },
        other => Error::InvalidYaml {
            message: other.to_string(),
        },
    }
}

/// Validates the reviewers of the policy file and returns them by id.
fn parse_reviewers(
    raw: &BTreeMap<String, FileReviewer>,
) -> Result<BTreeMap<String, Reviewer>, Error> {
    if raw.is_empty() {
        return Err(Error::NoReviewers);
    }
    let mut reviewers = BTreeMap::new();
    let mut prefixes: BTreeMap<String, String> = BTreeMap::new();
    for (id, value) in raw {
        if !is_identifier(id) || id == VERIFIER_REVIEWER_ID {
            return Err(Error::ReviewerId { id: id.clone() });
        }
        let protocol = find_value(
            &[
                Protocol::ClaudeStructured,
                Protocol::CodexEnvelope,
                Protocol::AgyStructured,
            ],
            &value.protocol,
            Protocol::as_str,
        );
        let Some(protocol) = protocol else {
            return Err(Error::ReviewerProtocol { id: id.clone() });
        };
        if !is_profile(&value.agent_profile) {
            return Err(Error::ReviewerProfile { id: id.clone() });
        }
        if !valid_text(&value.label, MAX_REVIEWER_LABEL_CHARS) {
            return Err(Error::ReviewerLabel {
                id: id.clone(),
                max: MAX_REVIEWER_LABEL_CHARS,
            });
        }
        if !is_finding_prefix(&value.finding_prefix) {
            return Err(Error::ReviewerPrefix { id: id.clone() });
        }
        if value.finding_prefix == REPUBLISHED_PREFIX {
            return Err(Error::ReviewerPrefixReserved {
                id: id.clone(),
                prefix: value.finding_prefix.clone(),
            });
        }
        if let Some(first) = prefixes.get(&value.finding_prefix) {
            return Err(Error::SharedPrefix {
                first: first.clone(),
                second: id.clone(),
                prefix: value.finding_prefix.clone(),
            });
        }
        prefixes.insert(value.finding_prefix.clone(), id.clone());
        reviewers.insert(
            id.clone(),
            Reviewer {
                id: id.clone(),
                label: value.label.clone(),
                protocol,
                agent_profile: value.agent_profile.clone(),
                finding_prefix: value.finding_prefix.clone(),
            },
        );
    }
    Ok(reviewers)
}

/// Validates the pipelines, loads their prompts and returns them by name.
fn parse_pipelines(
    raw: &BTreeMap<String, FilePipeline>,
    reviewers: &BTreeMap<String, Reviewer>,
    read_prompt: ReadPrompt<'_>,
) -> Result<BTreeMap<String, Pipeline>, Error> {
    if raw.is_empty() {
        return Err(Error::NoPipelines);
    }
    let mut pipelines = BTreeMap::new();
    for (name, value) in raw {
        if !is_identifier(name) {
            return Err(Error::PipelineName { name: name.clone() });
        }
        let selected = select_reviewers(name, "reviewers", &value.reviewers, reviewers)?;
        let incremental = select_reviewers(
            name,
            "incremental_reviewers",
            &value.incremental_reviewers,
            reviewers,
        )?;
        for id in &incremental {
            if !selected.iter().any(|reviewer| reviewer.id == id.id) {
                return Err(Error::IncrementalReviewer {
                    pipeline: name.clone(),
                    id: id.id.clone(),
                });
            }
        }
        let Some(first) = selected.first() else {
            return Err(Error::ReviewerCount {
                pipeline: name.clone(),
                field: "reviewers",
                max: MAX_REVIEWERS_PER_PR,
            });
        };
        let first_protocol = first.protocol.clone();
        if selected
            .iter()
            .any(|reviewer| reviewer.protocol != first_protocol)
        {
            // The prompt is written for one request and result contract.
            return Err(Error::MixedProtocols {
                pipeline: name.clone(),
            });
        }
        let checkout = find_value(
            &[Checkout::Base, Checkout::Head],
            &value.checkout,
            Checkout::as_str,
        );
        let Some(checkout) = checkout else {
            return Err(Error::PipelineCheckout {
                pipeline: name.clone(),
            });
        };
        if first_protocol == Protocol::AgyStructured && checkout != Checkout::Base {
            // The agy CLI reads rule files from its working directory, which only the trusted
            // base checkout may hold.
            return Err(Error::AgyCheckout {
                pipeline: name.clone(),
            });
        }
        if value.project_sources.is_empty() {
            return Err(Error::NoProjectSources {
                pipeline: name.clone(),
            });
        }
        let mut sources = Vec::new();
        for source in &value.project_sources {
            if !is_source(source) || sources.contains(source) {
                return Err(Error::ProjectSource {
                    pipeline: name.clone(),
                    name: source.clone(),
                });
            }
            sources.push(source.clone());
        }
        let intent_check = match value.intent_check.as_ref() {
            None => IntentCheck::Off,
            Some(Some(raw)) if raw == "off" => IntentCheck::Off,
            Some(Some(raw)) if raw == "issues" => IntentCheck::Issues,
            Some(_) => {
                return Err(Error::PipelineIntentCheck {
                    pipeline: name.clone(),
                });
            }
        };
        let repository_review_rules = match value.repository_review_rules.as_ref() {
            None => {
                return Err(Error::PipelineRepositoryReviewRulesMissing {
                    pipeline: name.clone(),
                });
            }
            Some(Some(raw)) if raw == "read" => RepositoryReviewRules::Read,
            Some(Some(raw)) if raw == "ignore" => RepositoryReviewRules::Ignore,
            Some(_) => {
                return Err(Error::PipelineRepositoryReviewRules {
                    pipeline: name.clone(),
                });
            }
        };
        let prompt = load_prompt(name, &value.prompt, read_prompt)?;
        let verifier = parse_verifier(name, value.verifier.as_ref(), reviewers, read_prompt)?;
        pipelines.insert(
            name.clone(),
            Pipeline {
                name: name.clone(),
                protocol: first_protocol,
                reviewers: selected,
                incremental_reviewers: incremental,
                prompt,
                checkout,
                project_sources: sources,
                verifier,
                intent_check,
                repository_review_rules,
            },
        );
    }
    Ok(pipelines)
}

/// Returns the reviewers a pipeline field names, in the order the field lists them.
fn select_reviewers(
    pipeline: &str,
    field: &'static str,
    ids: &[String],
    reviewers: &BTreeMap<String, Reviewer>,
) -> Result<Vec<Reviewer>, Error> {
    if ids.is_empty() || ids.len() > MAX_REVIEWERS_PER_PR {
        return Err(Error::ReviewerCount {
            pipeline: pipeline.to_owned(),
            field,
            max: MAX_REVIEWERS_PER_PR,
        });
    }
    let mut selected = Vec::new();
    for id in ids {
        let Some(reviewer) = reviewers.get(id) else {
            return Err(Error::ReviewerUnknown {
                pipeline: pipeline.to_owned(),
                field,
                id: id.clone(),
            });
        };
        if selected
            .iter()
            .any(|existing: &Reviewer| &existing.id == id)
        {
            return Err(Error::ReviewerUnknown {
                pipeline: pipeline.to_owned(),
                field,
                id: id.clone(),
            });
        }
        selected.push(reviewer.clone());
    }
    Ok(selected)
}

/// Validates the verifier section of a pipeline and loads its prompt.
fn parse_verifier(
    pipeline: &str,
    raw: Option<&FileVerifier>,
    reviewers: &BTreeMap<String, Reviewer>,
    read_prompt: ReadPrompt<'_>,
) -> Result<Option<Verifier>, Error> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let Some(reviewer) = reviewers.get(&raw.reviewer) else {
        return Err(Error::VerifierReviewer {
            pipeline: pipeline.to_owned(),
            reviewer: raw.reviewer.clone(),
        });
    };
    if reviewer.protocol != Protocol::ClaudeStructured {
        // Only the structured protocol enforces the verdict schema.
        return Err(Error::VerifierProtocol {
            pipeline: pipeline.to_owned(),
        });
    }
    let prompt = load_prompt(pipeline, &raw.prompt, read_prompt)?;
    if raw.escalate_severities.is_empty() || raw.escalate_count < 1 {
        return Err(Error::VerifierEscalation {
            pipeline: pipeline.to_owned(),
        });
    }
    let mut seen = Vec::new();
    for severity in &raw.escalate_severities {
        if !BLOCKING_SEVERITIES.contains(&severity.as_str()) || seen.contains(severity) {
            return Err(Error::VerifierSeverities {
                pipeline: pipeline.to_owned(),
            });
        }
        seen.push(severity.clone());
    }
    Ok(Some(Verifier {
        reviewer: reviewer.clone(),
        prompt,
        escalate_severities: raw.escalate_severities.clone(),
        escalate_count: raw.escalate_count,
    }))
}

/// Reads a prompt through read_prompt and returns its text without surrounding white space.
fn load_prompt(
    pipeline: &str,
    relative: &str,
    read_prompt: ReadPrompt<'_>,
) -> Result<String, Error> {
    if !is_relative_clean_path(relative) {
        return Err(Error::PromptPath {
            pipeline: pipeline.to_owned(),
        });
    }
    let bytes = read_prompt(relative).map_err(|source| Error::PromptRead {
        pipeline: pipeline.to_owned(),
        path: relative.to_owned(),
        source,
    })?;
    if bytes.len() > MAX_PROMPT_BYTES {
        return Err(Error::PromptContent {
            pipeline: pipeline.to_owned(),
            path: relative.to_owned(),
            max: MAX_PROMPT_BYTES,
        });
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| Error::PromptContent {
        pipeline: pipeline.to_owned(),
        path: relative.to_owned(),
        max: MAX_PROMPT_BYTES,
    })?;
    if text.contains('\0') || text.trim().is_empty() {
        return Err(Error::PromptContent {
            pipeline: pipeline.to_owned(),
            path: relative.to_owned(),
            max: MAX_PROMPT_BYTES,
        });
    }
    Ok(text.trim().to_owned())
}

/// Reports whether path is relative, uses no backslash and equals its `path.Clean` form.
///
/// A path is accepted when it is non-empty, equals path.Clean of itself, is not absolute,
/// is not .. and does not start with ../, and holds no backslash. For a non-empty path without
/// a leading slash, that is the same as: the path is ., or every slash-separated segment is
/// non-empty and neither . nor .. (path.Clean removes empty and . segments and resolves or keeps
/// .. segments, and a kept leading .. is rejected by the other checks).
fn is_relative_clean_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') {
        return false;
    }
    if path.starts_with('/') {
        return false;
    }
    if path == "." {
        return true;
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return false;
        }
    }
    true
}

/// Parses a rule trigger: review-requested, or label: followed by a valid label.
fn parse_trigger(raw: &str) -> Result<Trigger, Error> {
    if raw == TriggerKind::ReviewRequested.as_str() {
        return Ok(Trigger {
            kind: TriggerKind::ReviewRequested,
            label: String::new(),
        });
    }
    if let Some(rest) = raw.strip_prefix(LABEL_TRIGGER_PREFIX)
        && is_label(rest)
    {
        return Ok(Trigger {
            kind: TriggerKind::Label,
            label: rest.to_owned(),
        });
    }
    Err(Error::RuleTrigger {
        raw: raw.to_owned(),
    })
}

/// Validates the repository rules in file order and resolves their pipelines.
///
/// Returns the rules and the authors section of each rule, in the same order.
fn parse_rules(
    raw: &[FileRule],
    pipelines: &BTreeMap<String, Pipeline>,
) -> Result<(Vec<Rule>, Vec<Authors>), Error> {
    if raw.is_empty() || raw.len() > MAX_RULES {
        return Err(Error::RuleCount { max: MAX_RULES });
    }
    let mut rules = Vec::new();
    let mut authors = Vec::new();
    for (index, value) in raw.iter().enumerate() {
        let (rule, rule_authors) =
            parse_rule(value, &rules, pipelines).map_err(|source| Error::Rule {
                position: rule_position(index, value),
                source: Box::new(source),
            })?;
        rules.push(rule);
        authors.push(rule_authors);
    }
    Ok((rules, authors))
}

/// Validates the author limit of each rule, in the order of the rules.
///
/// # Errors
///
/// Returns the author limit error of the first rule whose limit is invalid, with its position.
fn parse_author_limits(raw: &[FileRule]) -> Result<Vec<Option<AuthorLimit>>, Error> {
    let mut limits = Vec::new();
    for (index, value) in raw.iter().enumerate() {
        let limit =
            parse_author_limit(value.author_limit.as_ref()).map_err(|source| Error::Rule {
                position: rule_position(index, value),
                source: Box::new(source),
            })?;
        limits.push(limit);
    }
    Ok(limits)
}

/// Returns the position of a rule in errors, as repositories[index] (match).
fn rule_position(index: usize, value: &FileRule) -> String {
    format!("repositories[{index}] ({})", value.match_glob)
}

/// Validates one repository rule against the rules before it and returns its authors section.
fn parse_rule(
    value: &FileRule,
    earlier_rules: &[Rule],
    pipelines: &BTreeMap<String, Pipeline>,
) -> Result<(Rule, Authors), Error> {
    if !valid_match(&value.match_glob) {
        return Err(Error::RuleMatch);
    }
    for earlier in earlier_rules {
        if matches(&earlier.match_glob, &value.match_glob) {
            // First match wins, so this rule could never apply.
            return Err(Error::RuleUnreachable {
                earlier: earlier.match_glob.clone(),
            });
        }
    }
    let trigger = parse_trigger(&value.trigger)?;
    let Some(pipeline) = pipelines.get(&value.pipeline) else {
        return Err(Error::RuleUnknownPipeline {
            name: value.pipeline.clone(),
        });
    };
    let on_findings = find_value(
        &[OnFindings::RequestChanges, OnFindings::Comment],
        &value.on_findings,
        OnFindings::as_str,
    );
    let Some(on_findings) = on_findings else {
        return Err(Error::RuleOnFindings);
    };
    let on_clean = find_value(
        &[OnClean::Approve, OnClean::Await, OnClean::Comment],
        &value.on_clean,
        OnClean::as_str,
    );
    let Some(on_clean) = on_clean else {
        return Err(Error::RuleOnClean);
    };
    if on_clean == OnClean::Approve
        && !same_reviewers(&pipeline.reviewers, &pipeline.incremental_reviewers)
    {
        // Nobody confirms an automatic approval, so a re-review must not rest on fewer reviewers
        // than the full review.
        return Err(Error::RuleApproveNeedsFullReReview);
    }
    let on_notes = find_value(&[OnNotes::Comment], &value.on_notes, OnNotes::as_str);
    let on_notes = if value.on_notes.is_empty() {
        OnNotes::Unset
    } else if let Some(value) = on_notes {
        value
    } else {
        return Err(Error::RuleOnNotes);
    };
    if on_notes == OnNotes::Comment
        && (on_clean != OnClean::Await || trigger.kind != TriggerKind::ReviewRequested)
    {
        // The author's renewed review request ends the hand-off, and only the user's approval may
        // follow it.
        return Err(Error::RuleOnNotesNeedsAwait);
    }
    let human_review = parse_human_review(value.human_review.as_ref(), on_clean.clone())?;
    let authors = parse_authors(value.authors.as_ref(), pipelines)?;
    let guard = parse_guard(value.guard.as_ref())?;
    let rule = Rule {
        match_glob: value.match_glob.clone(),
        trigger,
        pipeline: pipeline.clone(),
        on_findings,
        on_clean,
        on_notes,
        human_review,
        guard,
    };
    Ok((rule, authors))
}

/// Returns the reminder hours of notes handed to an author.
///
/// The section is required exactly when a rule hands notes off; without one the hours are zero.
fn parse_notes_handoff(raw: Option<&FileNotesHandoff>, rules: &[Rule]) -> Result<i64, Error> {
    let used = rules.iter().any(|rule| rule.on_notes == OnNotes::Comment);
    match (raw, used) {
        (None, false) => Ok(0),
        (None, true) => Err(Error::NotesHandoffMissing),
        (Some(_), false) => Err(Error::NotesHandoffUnused),
        (Some(value), true) => {
            if !(1..=MAX_APPROVAL_HOURS).contains(&value.reminder_hours) {
                return Err(Error::NotesHandoffHours {
                    max: MAX_APPROVAL_HOURS,
                });
            }
            Ok(value.reminder_hours)
        }
    }
}

/// Validates the notification level of every known event.
///
/// Every required event needs a level; an optional event is kept only when it is named. No
/// other event may appear. The flag is the weekly report, which is not an event of the map, so
/// it changes neither the review inputs nor the digest.
fn parse_notifications(
    raw: &BTreeMap<String, Option<String>>,
) -> Result<(BTreeMap<Event, Level>, bool), Error> {
    let optional = OPTIONAL_EVENTS.iter().map(|(event, _)| event);
    for key in raw.keys().filter(|key| *key != WEEKLY_REPORT) {
        if !EVENTS
            .iter()
            .chain(optional.clone())
            .any(|event| event.as_str() == key)
        {
            return Err(Error::UnknownEvent { event: key.clone() });
        }
    }
    let mut notifications = BTreeMap::new();
    for event in EVENTS.iter().chain(optional) {
        let Some(value) = raw.get(event.as_str()) else {
            if OPTIONAL_EVENTS.iter().any(|(known, _)| known == event) {
                continue;
            }
            return Err(Error::EventLevelMissing {
                event: event.as_str(),
            });
        };
        let level = match value.as_deref() {
            Some("action") => Level::Action,
            Some("digest") => Level::Digest,
            Some("log") => Level::Log,
            _ => {
                // A null level is the empty level, which no level matches.
                return Err(Error::EventLevel {
                    event: event.as_str(),
                });
            }
        };
        notifications.insert(event.clone(), level);
    }
    let weekly_report = match raw.get(WEEKLY_REPORT).map(Option::as_deref) {
        None | Some(Some("off")) => false,
        Some(Some("digest")) => true,
        Some(_) => return Err(Error::WeeklyReportLevel),
    };
    Ok((notifications, weekly_report))
}

/// Returns the value among values whose text is raw.
fn find_value<T: Clone>(values: &[T], raw: &str, text: fn(&T) -> &str) -> Option<T> {
    for value in values {
        if text(value) == raw {
            return Some(value.clone());
        }
    }
    None
}

/// Reports whether two reviewer lists name the same reviewers in the same order.
fn same_reviewers(left: &[Reviewer], right: &[Reviewer]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    for (a, b) in left.iter().zip(right.iter()) {
        if a.id != b.id {
            return false;
        }
    }
    true
}

/// Reports whether pattern is owner/repository or owner/* in lowercase.
///
/// The owner is a user or organization login, a managed user's `handle_shortcode` included.
fn valid_match(pattern: &str) -> bool {
    let Some((owner, name)) = pattern.split_once('/') else {
        return false;
    };
    if !user_login_valid(owner) {
        return false;
    }
    if name == "*" {
        return true;
    }
    is_repo_name(name)
}

/// Reports whether pattern covers target, where target is a repository or another pattern.
pub(crate) fn matches(pattern: &str, target: &str) -> bool {
    if pattern == target {
        return true;
    }
    let (owner, name) = cut(pattern);
    let (target_owner, _) = cut(target);
    name == "*" && owner == target_owner
}

/// Splits value at its first slash.
///
/// Without a slash it returns the whole value and an empty string.
pub(crate) fn cut(value: &str) -> (&str, &str) {
    if let Some((left, right)) = value.split_once('/') {
        (left, right)
    } else {
        (value, "")
    }
}

/// Reports whether value is a single non-blank line of at most maximum characters.
///
/// It must not hold a NUL byte.
fn valid_text(value: &str, maximum: usize) -> bool {
    !value.trim().is_empty()
        && value.chars().count() <= maximum
        && !value.contains(['\0', '\r', '\n'])
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::io;
    use std::time::Duration;

    use autoreview_guard::FieldKind;

    use super::{load, parse};
    use crate::Error;
    use crate::author_limit::{AuthorLimit, OverLimit};
    use crate::authors::{Authors, Permission, TrustedAuthors, Untrusted, UntrustedReview};
    use crate::guard::{GuardField, OnSuspect, RuleGuard};
    use crate::types::{
        Event, IntentCheck, Level, MAX_PROMPT_BYTES, OnClean, OnFindings, OnNotes, Policy,
        RepositoryReviewRules,
    };

    /// The authors section of the acme/special rule in the valid policy.
    const SPECIAL_AUTHORS: &str = "{match: acme/special, authors: {trusted: any},";

    const VALID_POLICY: &str = "version: 1
reviewers:
  opus: {protocol: claude-structured, agent_profile: claude-profile, label: Opus, finding_prefix: O}
  codex: {protocol: codex-envelope, agent_profile: codex-profile, label: Codex, finding_prefix: X}
pipelines:
  main: {reviewers: [opus], incremental_reviewers: [opus], prompt: prompts/main.md, checkout: base, verifier: {reviewer: opus, prompt: prompts/verifier.md, escalate_severities: [critical], escalate_count: 2}, project_sources: [manual], repository_review_rules: ignore}
  side: {reviewers: [codex], incremental_reviewers: [codex], prompt: prompts/side.md, checkout: head, project_sources: [manual, auto], repository_review_rules: ignore}
repositories:
  - {match: acme/special, authors: {trusted: any}, trigger: review-requested, pipeline: main, on_findings: request_changes, on_clean: await}
  - {match: acme/*, authors: {trusted: any}, trigger: review-requested, pipeline: main, on_findings: request_changes, on_clean: approve}
  - {match: solo/*, authors: {trusted: any}, trigger: \"label:ai:review\", pipeline: side, on_findings: comment, on_clean: comment}
unmatched: skip
approval: {timeout_hours: 24}
notifications:
  approval_requested: action
  findings_on_own_pr: action
  review_stopped: action
  cleanup_manual: action
  command_failed: action
  approved: digest
  changes_requested: digest
  commented: digest
  approval_expired: digest
  started: log
  retry_scheduled: log
  superseded: log
  handoff_reminder: action
";

    fn prompts(name: &str) -> io::Result<Vec<u8>> {
        match name {
            "prompts/main.md" | "prompts/side.md" | "prompts/verifier.md" => {
                Ok(b"Review the pull request.\n".to_vec())
            }
            _ => Err(io::Error::from(io::ErrorKind::NotFound)),
        }
    }

    /// Adds an `agy-structured` reviewer and makes it the reviewer of the `main` pipeline.
    fn with_agy(document: &str) -> String {
        document
            .replacen(
                "  codex: {protocol",
                "  agy: {protocol: agy-structured, agent_profile: agy-profile, label: Gemini, finding_prefix: G}\n  codex: {protocol",
                1,
            )
            .replacen(
                "main: {reviewers: [opus], incremental_reviewers: [opus]",
                "main: {reviewers: [agy], incremental_reviewers: [agy]",
                1,
            )
    }

    /// Sets on_notes comment on the acme/special rule.
    fn with_handoff(document: &str, hours: &str) -> String {
        let document =
            document.replacen("on_clean: await}", "on_clean: await, on_notes: comment}", 1);
        document.replacen(
            "approval: {timeout_hours: 24}\n",
            &format!(
                "approval: {{timeout_hours: 24}}\nnotes_handoff: {{reminder_hours: {hours}}}\n"
            ),
            1,
        )
    }

    /// Sets human_review on the approving acme/* rule.
    fn with_human_review(document: &str, value: &str) -> String {
        document.replacen(
            "on_findings: request_changes, on_clean: approve}",
            &format!("on_findings: request_changes, on_clean: approve, human_review: {value}}}"),
            1,
        )
    }

    /// Replaces the authors section of the acme/special rule with value.
    fn with_authors(document: &str, value: &str) -> String {
        document.replacen(
            SPECIAL_AUTHORS,
            &format!("{{match: acme/special, authors: {value},"),
            1,
        )
    }

    /// Returns the authors section of the rule that covers repository.
    fn authors_of<'a>(policy: &'a Policy, repository: &str) -> Option<&'a Authors> {
        policy
            .resolve_with_authors(repository)
            .map(|(_, authors)| authors)
    }

    /// Reports whether a cause in the chain of error is an I/O not-found error.
    fn is_not_found(error: &Error) -> bool {
        let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
        while let Some(cause) = current {
            if let Some(io_error) = cause.downcast_ref::<io::Error>()
                && io_error.kind() == io::ErrorKind::NotFound
            {
                return true;
            }
            current = cause.source();
        }
        false
    }

    #[test]
    fn valid_policy_parses() {
        let parsed = parse(VALID_POLICY.as_bytes(), prompts).expect("the valid policy parses");
        let special = parsed
            .resolve("acme/special")
            .map(|rule| rule.on_clean.clone());
        assert_eq!(
            special,
            Some(OnClean::Await),
            "exact rule must win over the later owner rule"
        );
        let other = parsed
            .resolve("acme/other")
            .map(|rule| rule.on_clean.clone());
        assert_eq!(
            other,
            Some(OnClean::Approve),
            "owner rule must cover other repositories"
        );
        let again = parse(VALID_POLICY.as_bytes(), prompts).expect("the valid policy parses");
        assert!(
            parsed.digest() == again.digest() && parsed.digest().len() == 64,
            "the policy digest must be stable for identical input"
        );
        // The optional events (#19): absent, they take their default level and stay out of the
        // digest; named, their level is used and changes the digest.
        let named = VALID_POLICY.replacen(
            "  superseded: log\n",
            "  superseded: log\n  credential_expiring: digest\n",
            1,
        );
        let named = parse(named.as_bytes(), prompts).expect("a named optional event parses");
        let level = |policy: &Policy, event| policy.level(event);
        assert!(
            level(&parsed, Event::CredentialExpiring) == Some(Level::Action)
                && level(&parsed, Event::CredentialInvalid) == Some(Level::Action)
                && !parsed
                    .notifications()
                    .contains_key(&Event::CredentialExpiring)
                && level(&named, Event::CredentialExpiring) == Some(Level::Digest)
                && level(&named, Event::CredentialInvalid) == Some(Level::Action)
                && named.digest() != parsed.digest(),
            "optional events: the default levels or the named one"
        );
        // The weekly report (#52): absent and `off` leave it out, `digest` sets it; it is not an
        // event of the map, so neither value changes the digest or the review inputs.
        for (value, want) in [("digest", true), ("off", false)] {
            let document = VALID_POLICY.replacen(
                "  superseded: log\n",
                &format!("  superseded: log\n  weekly_report: {value}\n"),
                1,
            );
            let weekly = parse(document.as_bytes(), prompts).expect("a weekly report parses");
            assert!(
                weekly.weekly_report() == want
                    && weekly.digest() == parsed.digest()
                    && weekly.notifications() == parsed.notifications(),
                "weekly_report: {value}"
            );
        }
        assert!(
            !parsed.weekly_report(),
            "no key leaves the weekly report out"
        );
    }

    #[test]
    fn on_notes_comment_parses_and_changes_the_digest() {
        let first = parse(VALID_POLICY.as_bytes(), prompts).expect("the valid policy parses");
        let second = parse(with_handoff(VALID_POLICY, "24").as_bytes(), prompts)
            .expect("the handoff policy parses");
        assert!(
            first.handoff_reminder() == Duration::ZERO
                && second.handoff_reminder() == Duration::from_hours(24),
            "handoff reminder = {:?} and {:?}",
            first.handoff_reminder(),
            second.handoff_reminder()
        );
        let third = parse(with_handoff(VALID_POLICY, "48").as_bytes(), prompts);
        assert!(
            third.is_ok_and(|third| third.digest() != second.digest()),
            "a reminder change must change the policy digest"
        );
        let special = second
            .resolve("acme/special")
            .map(|rule| rule.on_notes.clone());
        assert_eq!(special, Some(OnNotes::Comment), "on_notes");
        let other = second
            .resolve("acme/other")
            .map(|rule| rule.on_notes.clone());
        assert_eq!(
            other,
            Some(OnNotes::Unset),
            "a rule without on_notes must follow its clean outcome"
        );
        assert_ne!(
            first.digest(),
            second.digest(),
            "an on_notes change must change the policy digest"
        );
    }

    /// Sets author_limit on the approving acme/* rule.
    fn with_author_limit(document: &str, value: &str) -> String {
        document.replacen(
            "on_findings: request_changes, on_clean: approve}",
            &format!("on_findings: request_changes, on_clean: approve, author_limit: {value}}}"),
            1,
        )
    }

    #[test]
    fn author_limit_parses_and_changes_the_digest() {
        let first = parse(VALID_POLICY.as_bytes(), prompts).expect("the valid policy parses");
        // A policy without author_limit hashes no author limit bytes, so its digest is pinned.
        assert_eq!(
            first.digest(),
            "78ab635662e41adc871491ea70f495ce62d272870f22b730d69c694213c0433b",
            "a policy without author_limit must keep its digest"
        );
        assert_eq!(first.author_limit("acme/other"), None);
        assert_eq!(first.longest_author_window(), Duration::ZERO);
        let document =
            with_author_limit(VALID_POLICY, "{reviews: 3, window_hours: 24, over: wait}");
        let second = parse(document.as_bytes(), prompts).expect("the author limit parses");
        let wait = AuthorLimit {
            reviews: 3,
            window_hours: 24,
            over: OverLimit::Wait,
        };
        assert_eq!(second.author_limit("acme/other"), Some(&wait));
        assert_eq!(
            second.author_limit("acme/special"),
            None,
            "a rule without author_limit must not get one"
        );
        assert_eq!(second.longest_author_window(), Duration::from_hours(24));
        assert_ne!(
            first.digest(),
            second.digest(),
            "an author_limit must change the policy digest"
        );
        let document =
            with_author_limit(VALID_POLICY, "{reviews: 3, window_hours: 24, over: skip}");
        let third = parse(document.as_bytes(), prompts).expect("a skipping limit parses");
        assert_ne!(
            second.digest(),
            third.digest(),
            "the outcome over the limit must change the policy digest"
        );
    }

    /// Sets guard on the approving acme/* rule.
    fn with_guard(document: &str, value: &str) -> String {
        document.replacen(
            "on_findings: request_changes, on_clean: approve}",
            &format!("on_findings: request_changes, on_clean: approve, guard: {value}}}"),
            1,
        )
    }

    #[test]
    fn guard_parses_and_changes_the_digest() {
        let digest = |document: &str| {
            let policy = parse(document.as_bytes(), prompts).expect("the guard parses");
            policy.digest().to_owned()
        };
        let first = parse(VALID_POLICY.as_bytes(), prompts).expect("the valid policy parses");
        // A policy without guard hashes no guard bytes, so its digest is pinned.
        assert_eq!(
            first.digest(),
            "78ab635662e41adc871491ea70f495ce62d272870f22b730d69c694213c0433b",
            "a policy without guard must keep its digest"
        );
        assert_eq!(first.guarded_rule(), None);
        let set = "{fields: [patch, title], threshold: 100, on_suspect: await}";
        let second = parse(with_guard(VALID_POLICY, set).as_bytes(), prompts).expect("guard");
        let guard = RuleGuard {
            fields: BTreeSet::from([
                GuardField::Kind(FieldKind::Title),
                GuardField::Kind(FieldKind::Patch),
            ]),
            threshold: 100,
            on_suspect: OnSuspect::Await,
        };
        let rule = second
            .resolve("acme/other")
            .expect("acme/* covers acme/other");
        assert_eq!(rule.guard.as_ref(), Some(&guard));
        let special = second
            .resolve("acme/special")
            .and_then(|rule| rule.guard.as_ref());
        assert_eq!(special, None, "a rule without guard must not get one");
        assert_eq!(second.guarded_rule(), Some("acme/*"));
        let untrusted = UntrustedReview {
            pipeline: rule.pipeline.clone(),
            on_findings: OnFindings::Comment,
            on_clean: OnClean::Await,
        };
        let kept = untrusted.rule(rule).guard;
        assert_eq!(kept, Some(guard), "the untrusted rule must keep the guard");
        assert_ne!(
            first.digest(),
            second.digest(),
            "a guard must change the digest"
        );
        // The fields hash as `patch,title`, sorted by code, whatever the order of the variants.
        assert_eq!(
            second.digest(),
            "537b8fda4a21c720b1303710936fb852e45be8b2f19005dc224c91ae7ee91b5b",
            "the guard bytes must not change"
        );
        let reordered = "{fields: [title, patch], threshold: 100, on_suspect: await}";
        assert_eq!(
            digest(&with_guard(VALID_POLICY, reordered)),
            second.digest(),
            "the order of the fields must not change the digest"
        );
        for changed in [
            "{fields: [title], threshold: 100, on_suspect: await}",
            "{fields: [patch, title], threshold: 101, on_suspect: await}",
            "{fields: [patch, title], threshold: 100, on_suspect: log}",
        ] {
            let changed_digest = digest(&with_guard(VALID_POLICY, changed));
            assert_ne!(
                changed_digest,
                second.digest(),
                "{changed} must change the digest"
            );
        }
    }

    /// An absent or `off` intent check hashes nothing, so existing policies keep their digest.
    #[test]
    fn intent_check_parses_and_changes_the_digest_only_when_on() {
        const PINNED: &str = "78ab635662e41adc871491ea70f495ce62d272870f22b730d69c694213c0433b";
        let intent = |policy: &Policy, repository: &str| {
            policy
                .resolve(repository)
                .map(|rule| rule.pipeline.intent_check.clone())
        };
        let absent = parse(VALID_POLICY.as_bytes(), prompts).expect("the valid policy parses");
        assert_eq!(absent.digest(), PINNED);
        assert_eq!(intent(&absent, "acme/other"), Some(IntentCheck::Off));
        let document =
            VALID_POLICY.replacen("checkout: base,", "checkout: base, intent_check: off,", 1);
        let off = parse(document.as_bytes(), prompts).expect("intent_check off parses");
        assert_eq!(
            off.digest(),
            PINNED,
            "intent_check off must keep the digest"
        );
        assert_eq!(intent(&off, "acme/other"), Some(IntentCheck::Off));
        let document = VALID_POLICY.replacen(
            "checkout: base,",
            "checkout: base, intent_check: issues,",
            1,
        );
        let on = parse(document.as_bytes(), prompts).expect("intent_check issues parses");
        assert_ne!(
            on.digest(),
            PINNED,
            "intent_check issues must change the digest"
        );
        assert_eq!(intent(&on, "acme/other"), Some(IntentCheck::Issues));
        assert_eq!(
            intent(&on, "solo/app"),
            Some(IntentCheck::Off),
            "a pipeline without the key must stay off"
        );
    }

    /// `ignore` hashes nothing, so a policy that only adds the key keeps its digest.
    #[test]
    fn repository_review_rules_parse_and_change_the_digest_only_when_read() {
        let rules = |policy: &Policy, repository: &str| {
            policy
                .resolve(repository)
                .map(|rule| rule.pipeline.repository_review_rules.clone())
        };
        let ignored = parse(VALID_POLICY.as_bytes(), prompts).expect("the valid policy parses");
        assert_eq!(
            rules(&ignored, "acme/other"),
            Some(RepositoryReviewRules::Ignore)
        );
        let document = VALID_POLICY.replacen(
            "project_sources: [manual], repository_review_rules: ignore",
            "project_sources: [manual], repository_review_rules: read",
            1,
        );
        let read =
            parse(document.as_bytes(), prompts).expect("repository_review_rules read parses");
        assert_ne!(
            read.digest(),
            ignored.digest(),
            "read must change the digest"
        );
        assert_eq!(
            rules(&read, "acme/other"),
            Some(RepositoryReviewRules::Read)
        );
        assert_eq!(
            rules(&read, "solo/app"),
            Some(RepositoryReviewRules::Ignore),
            "a pipeline that says ignore must stay ignore"
        );
    }

    #[test]
    fn human_review_parses_and_changes_the_digest() {
        let first = parse(VALID_POLICY.as_bytes(), prompts).expect("the valid policy parses");
        let document = with_human_review(
            VALID_POLICY,
            r#"{labels: [needs-human], deleted_tests: ["tests/**"]}"#,
        );
        let second = parse(document.as_bytes(), prompts).expect("the human review policy parses");
        let human = second
            .resolve("acme/other")
            .and_then(|rule| rule.human_review.as_ref());
        assert!(
            human.is_some_and(|human| human.labels.join(",") == "needs-human"
                && human.deleted_tests.join(",") == "tests/**"),
            "human_review = {human:?}"
        );
        let special = second
            .resolve("acme/special")
            .and_then(|rule| rule.human_review.as_ref());
        assert!(
            special.is_none(),
            "a rule without human_review must not get one"
        );
        assert_ne!(
            first.digest(),
            second.digest(),
            "a human_review change must change the policy digest"
        );
        let every = with_human_review(
            VALID_POLICY,
            r#"{labels: [needs-human], deleted_tests: ["tests/**"], paths: ["db/**"], max_changed_lines: 400, max_changed_files: 20, max_notes: 3, authors: [trusted, octocat]}"#,
        );
        let third = parse(every.as_bytes(), prompts).expect("every human_review signal parses");
        let human = third
            .resolve("acme/other")
            .and_then(|rule| rule.human_review.as_ref());
        assert!(
            human.is_some_and(|human| human.paths.join(",") == "db/**"
                && human.max_changed_lines == Some(400)
                && human.max_changed_files == Some(20)
                && human.max_notes == Some(3)
                && human.authors.join(",") == "trusted,octocat"),
            "human_review = {human:?}"
        );
        assert_ne!(
            second.digest(),
            third.digest(),
            "the new human_review signals must change the policy digest"
        );
    }

    #[test]
    fn invalid_policy_is_rejected() {
        let valid = VALID_POLICY;
        let weaker_re_review = valid
            .replacen(
                "  main: {reviewers: [opus], incremental_reviewers: [opus],",
                "  main: {reviewers: [opus, extra], incremental_reviewers: [opus],",
                1,
            )
            .replacen(
                "  codex: {protocol: codex-envelope,",
                "  extra: {protocol: claude-structured, agent_profile: extra-profile, label: Extra, finding_prefix: E}\n  codex: {protocol: codex-envelope,",
                1,
            );
        let cases: Vec<(&str, String, &str)> = vec![
            ("unknown field", valid.replacen("unmatched: skip", "unmatched: skip\nauto_approve: true", 1), "field auto_approve not found"),
            ("version", valid.replacen("version: 1", "version: 2", 1), "version must be 1"),
            ("unmatched", valid.replacen("unmatched: skip", "unmatched: review", 1), "unmatched must be skip"),
            ("shadowed rule", valid.replacen("  - {match: acme/special,", "  - {match: acme/*, authors: {trusted: any}, trigger: review-requested, pipeline: main, on_findings: comment, on_clean: comment}\n  - {match: acme/special,", 1), "unreachable"),
            ("duplicate rule", valid.replacen("  - {match: solo/*,", "  - {match: acme/special, trigger: review-requested, pipeline: main, on_findings: comment, on_clean: comment}\n  - {match: solo/*,", 1), "unreachable"),
            ("uppercase match", valid.replacen("match: acme/special", "match: Acme/special", 1), "lowercase"),
            ("bad trigger", valid.replacen("trigger: \"label:ai:review\"", "trigger: assigned", 1), "trigger"),
            ("unknown pipeline", valid.replacen("pipeline: side", "pipeline: missing", 1), "unknown pipeline"),
            ("bad on_clean", valid.replacen("on_clean: await", "on_clean: merge", 1), "on_clean"),
            ("on_notes without notes_handoff", valid.replacen("on_clean: await}", "on_clean: await, on_notes: comment}", 1), "needs notes_handoff.reminder_hours"),
            ("notes_handoff without on_notes", valid.replacen("approval: {timeout_hours: 24}\n", "approval: {timeout_hours: 24}\nnotes_handoff: {reminder_hours: 24}\n", 1), "no rule sets on_notes"),
            ("notes_handoff reminder out of range", with_handoff(valid, "0"), "reminder_hours must be between"),
            ("human_review on an awaiting rule", valid.replacen("on_clean: await}", "on_clean: await, human_review: {labels: [needs-human]}}", 1), "human_review needs on_clean approve"),
            ("empty human_review", with_human_review(valid, "{}"), "must set at least one signal"),
            ("invalid human_review label", with_human_review(valid, "{labels: [\"needs human\"]}"), "human_review labels"),
            ("duplicate human_review label", with_human_review(valid, "{labels: [needs-human, Needs-Human]}"), "human_review labels"),
            ("absolute deleted_tests glob", with_human_review(valid, "{deleted_tests: [/tests/**]}"), "human_review deleted_tests"),
            ("partial double star", with_human_review(valid, "{deleted_tests: [tests/**.php]}"), "human_review deleted_tests"),
            ("parent segment", with_human_review(valid, "{deleted_tests: [../tests/*]}"), "human_review deleted_tests"),
            ("broken class", with_human_review(valid, "{deleted_tests: [\"tests/[a\"]}"), "human_review deleted_tests"),
            ("absolute paths glob", with_human_review(valid, "{paths: [/db/**]}"), "human_review paths"),
            ("duplicate paths glob", with_human_review(valid, "{paths: [db/**, db/**]}"), "human_review paths"),
            ("zero max_changed_lines", with_human_review(valid, "{max_changed_lines: 0}"), "human_review max_changed_lines must be a positive integer"),
            ("negative max_notes", with_human_review(valid, "{max_notes: -1}"), "human_review max_notes must be a positive integer"),
            ("zero max_changed_files", with_human_review(valid, "{max_changed_files: 0}"), "human_review max_changed_files must be a positive integer"),
            ("invalid author login", with_human_review(valid, "{authors: [\"not a login\"]}"), "human_review authors"),
            ("duplicate author", with_human_review(valid, "{authors: [octocat, OctoCat]}"), "human_review authors"),
            ("bad on_notes", valid.replacen("on_clean: await}", "on_clean: await, on_notes: approve}", 1), "on_notes must be comment"),
            ("on_notes without a manual approval", valid.replacen("on_clean: approve}", "on_clean: approve, on_notes: comment}", 1), "on_notes comment needs on_clean await"),
            ("on_notes on a label trigger", valid.replacen("on_clean: comment}", "on_clean: await, on_notes: comment}", 1), "on_notes comment needs on_clean await"),
            ("bad on_findings", valid.replacen("on_findings: comment", "on_findings: ignore", 1), "on_findings"),
            ("mixed protocols", valid.replacen("reviewers: [opus], incremental", "reviewers: [opus, codex], incremental", 1), "same protocol"),
            ("incremental outside reviewers", valid.replacen("incremental_reviewers: [opus]", "incremental_reviewers: [codex]", 1), "is not one of its reviewers"),
            ("unknown reviewer", valid.replacen("reviewers: [opus], incremental", "reviewers: [gpt], incremental", 1), "unknown or repeated reviewer"),
            ("shared prefix", valid.replacen("finding_prefix: X", "finding_prefix: O", 1), "share finding_prefix"),
            ("bad protocol", valid.replacen("protocol: codex-envelope", "protocol: plain", 1), "protocol must be"),
            ("agy on a head checkout", with_agy(valid).replacen("checkout: base, verifier", "checkout: head, verifier", 1), "agy-structured reviewers need checkout: base"),
            ("agy mixed with claude", with_agy(valid).replacen("reviewers: [agy], incremental_reviewers: [agy]", "reviewers: [agy, opus], incremental_reviewers: [agy]", 1), "same protocol"),
            ("agy as the verifier", with_agy(valid).replacen("verifier: {reviewer: opus,", "verifier: {reviewer: agy,", 1), "verifier must use protocol"),
            ("bad checkout", valid.replacen("checkout: head", "checkout: merge", 1), "checkout must be"),
            ("null intent_check", valid.replacen("checkout: head", "checkout: head, intent_check: null", 1), "pipeline side: intent_check must be off or issues"),
            ("unknown intent_check", valid.replacen("checkout: head", "checkout: head, intent_check: pr", 1), "pipeline side: intent_check must be off or issues"),
            ("missing repository_review_rules", valid.replacen("project_sources: [manual, auto], repository_review_rules: ignore", "project_sources: [manual, auto]", 1), "pipeline side: repository_review_rules is required"),
            ("null repository_review_rules", valid.replacen("repository_review_rules: ignore}\nrepositories", "repository_review_rules: null}\nrepositories", 1), "pipeline side: repository_review_rules must be read or ignore"),
            ("unknown repository_review_rules", valid.replacen("project_sources: [manual, auto], repository_review_rules: ignore", "project_sources: [manual, auto], repository_review_rules: head", 1), "pipeline side: repository_review_rules must be read or ignore"),
            ("prompt escapes directory", valid.replacen("prompt: prompts/side.md", "prompt: ../side.md", 1), "inside the policy directory"),
            ("missing prompt", valid.replacen("prompt: prompts/side.md", "prompt: prompts/none.md", 1), "prompts/none.md"),
            ("missing event", valid.replacen("  superseded: log\n", "", 1), "event superseded needs a level"),
            ("unknown event", valid.replacen("  superseded: log\n", "  superseded: log\n  merged: log\n", 1), "unknown event"),
            ("bad level", valid.replacen("superseded: log", "superseded: telegram", 1), "level must be"),
            ("bad optional level", valid.replacen("  superseded: log\n", "  superseded: log\n  credential_expiring: loud\n", 1), "event credential_expiring level must be"),
            ("weekly report at action", valid.replacen("  superseded: log\n", "  superseded: log\n  weekly_report: action\n", 1), "event weekly_report level must be digest or off"),
            ("weekly report at log", valid.replacen("  superseded: log\n", "  superseded: log\n  weekly_report: log\n", 1), "event weekly_report level must be digest or off"),
            ("null weekly report", valid.replacen("  superseded: log\n", "  superseded: log\n  weekly_report: null\n", 1), "event weekly_report level must be digest or off"),
            ("unknown weekly report level", valid.replacen("  superseded: log\n", "  superseded: log\n  weekly_report: weekly\n", 1), "event weekly_report level must be digest or off"),
            ("approval timeout", valid.replacen("timeout_hours: 24", "timeout_hours: 0", 1), "timeout_hours"),
            ("no source", valid.replacen("project_sources: [manual], repository", "project_sources: [], repository", 1), "project_sources"),
            ("second document", format!("{valid}---\nversion: 1\n"), "exactly one YAML document"),
            ("duplicate key", valid.replacen("unmatched: skip", "unmatched: skip\nunmatched: skip", 1), "mapping key \"unmatched\" already defined"),
            ("verifier of another protocol", valid.replacen("verifier: {reviewer: opus,", "verifier: {reviewer: codex,", 1), "verifier must use protocol"),
            ("unknown verifier", valid.replacen("verifier: {reviewer: opus,", "verifier: {reviewer: gpt,", 1), "verifier names unknown reviewer"),
            ("verifier escalating a note", valid.replacen("escalate_severities: [critical]", "escalate_severities: [medium]", 1), "critical or high once each"),
            ("verifier without escalation", valid.replacen("escalate_count: 2", "escalate_count: 0", 1), "escalate_count of at least 1"),
            ("missing verifier prompt", valid.replacen("prompt: prompts/verifier.md", "prompt: prompts/none.md", 1), "prompts/none.md"),
            ("reserved reviewer id", valid.replacen("  codex: {protocol", "  verifier: {protocol", 1), "invalid or reserved"),
            ("ready draft author with the app prefix", format!("{valid}ready_draft_authors: [app/devin-ai-integration]\n"), "ready_draft_authors"),
            ("repeated ready draft author", format!("{valid}ready_draft_authors: [devin, devin]\n"), "ready_draft_authors"),
            ("weaker re-review before automatic approval", weaker_re_review, "incremental_reviewers equal to reviewers"),
            ("null author_limit", with_author_limit(valid, "null"), "repositories[1] (acme/*): author_limit must be a mapping"),
            ("author_limit without reviews", with_author_limit(valid, "{window_hours: 24, over: wait}"), "author_limit.reviews must be between 1 and 1000"),
            ("author_limit without window_hours", with_author_limit(valid, "{reviews: 3, over: wait}"), "author_limit.window_hours must be between 1 and 720"),
            ("author_limit without over", with_author_limit(valid, "{reviews: 3, window_hours: 24}"), "author_limit.over must be wait or skip"),
            ("author_limit of no review", with_author_limit(valid, "{reviews: 0, window_hours: 24, over: wait}"), "author_limit.reviews must be between"),
            ("author_limit over 1000 reviews", with_author_limit(valid, "{reviews: 1001, window_hours: 24, over: wait}"), "author_limit.reviews must be between"),
            ("negative author_limit window", with_author_limit(valid, "{reviews: 3, window_hours: -24, over: wait}"), "author_limit.window_hours must be between"),
            ("author_limit window over 720 hours", with_author_limit(valid, "{reviews: 3, window_hours: 721, over: wait}"), "author_limit.window_hours must be between"),
            ("bad author_limit outcome", with_author_limit(valid, "{reviews: 3, window_hours: 24, over: drop}"), "author_limit.over must be wait or skip"),
            ("unknown author_limit key", with_author_limit(valid, "{reviews: 3, window_hours: 24, over: wait, per: class}"), "field per not found"),
            ("null guard", with_guard(valid, "null"), "repositories[1] (acme/*): guard must be a mapping with fields, threshold and on_suspect"),
            ("guard without fields", with_guard(valid, "{threshold: 100, on_suspect: await}"), "guard.fields must name at least one field"),
            ("guard with no field", with_guard(valid, "{fields: [], threshold: 100, on_suspect: await}"), "guard.fields must name at least one field"),
            ("unknown guard field", with_guard(valid, "{fields: [diff], threshold: 100, on_suspect: await}"), "guard.fields: \"diff\" is not one of title, body, commit_message, comment, review_thread, patch"),
            ("uppercase guard field", with_guard(valid, "{fields: [Title], threshold: 100, on_suspect: await}"), "guard.fields: \"Title\" is not one of"),
            ("repeated guard field", with_guard(valid, "{fields: [body, title, body], threshold: 100, on_suspect: await}"), "guard.fields: \"body\" is listed twice"),
            ("guard without threshold", with_guard(valid, "{fields: [body], on_suspect: await}"), "guard.threshold must be between 1 and 4294967295"),
            ("guard threshold of zero", with_guard(valid, "{fields: [body], threshold: 0, on_suspect: await}"), "guard.threshold must be between 1 and 4294967295"),
            ("negative guard threshold", with_guard(valid, "{fields: [body], threshold: -1, on_suspect: await}"), "guard.threshold must be between 1 and 4294967295"),
            ("guard threshold over u32", with_guard(valid, "{fields: [body], threshold: 4294967296, on_suspect: await}"), "guard.threshold must be between 1 and 4294967295"),
            ("guard without on_suspect", with_guard(valid, "{fields: [body], threshold: 100}"), "guard.on_suspect must be await, comment or log"),
            ("bad guard outcome", with_guard(valid, "{fields: [body], threshold: 100, on_suspect: skip}"), "guard.on_suspect must be await, comment or log"),
            ("unknown guard key", with_guard(valid, "{fields: [body], threshold: 100, on_suspect: await, mode: strict}"), "field mode not found"),
        ];
        for (name, document, want) in cases {
            assert_ne!(
                document, valid,
                "{name}: mutation did not change the policy"
            );
            match parse(document.as_bytes(), prompts) {
                Ok(_) => panic!("{name}: parse succeeded, want an error mentioning {want:?}"),
                Err(error) => assert!(
                    error.to_string().contains(want),
                    "{name}: error = {error}, want it to mention {want:?}"
                ),
            }
        }
    }

    #[test]
    fn agy_reviewer_on_a_base_checkout_parses() {
        let document = with_agy(VALID_POLICY);
        let policy = parse(document.as_bytes(), prompts).expect("the agy policy parses");
        let rule = policy.resolve("acme/other").expect("the rule resolves");
        assert_eq!(rule.pipeline.protocol, crate::Protocol::AgyStructured);
    }

    #[test]
    fn reserved_finding_prefix_is_rejected_naming_the_reviewer() {
        let document = VALID_POLICY.replacen("finding_prefix: X", "finding_prefix: P", 1);
        match parse(document.as_bytes(), prompts) {
            Ok(_) => panic!("finding_prefix P must be rejected"),
            Err(error) => assert_eq!(
                error.to_string(),
                "reviewer codex: finding_prefix P is reserved for republished findings"
            ),
        }
    }

    #[test]
    fn authors_section_is_validated() {
        let authors_cases = [
            ("~", "authors is required"),
            (
                "{untrusted: skip}",
                "authors.trusted must be any or a mapping",
            ),
            (
                "{trusted: ~, untrusted: skip}",
                "authors.trusted must be any",
            ),
            (
                "{trusted: everyone, untrusted: skip}",
                "authors.trusted must be any",
            ),
            (
                "{trusted: {}, untrusted: skip}",
                "authors.trusted must be any",
            ),
            (
                "{trusted: {logins: []}, untrusted: skip}",
                "authors.trusted must be any",
            ),
            (
                "{trusted: {teams: [core]}, untrusted: skip}",
                "field teams not found",
            ),
            (
                "{trusted: {logins: [app/devin]}, untrusted: skip}",
                "logins: \"app/devin\"",
            ),
            (
                "{trusted: {logins: [\"devin[bot][bot]\"]}, untrusted: skip}",
                "logins: \"devin[bot][bot]\"",
            ),
            (
                "{trusted: {logins: [Maintainer]}, untrusted: skip}",
                "logins: \"Maintainer\"",
            ),
            (
                "{trusted: {logins: [ab, ab]}, untrusted: skip}",
                "logins: \"ab\" must be",
            ),
            (
                "{trusted: {permission: read}, untrusted: skip}",
                "authors.trusted.permission",
            ),
            (
                "{trusted: any, untrusted: skip}",
                "not allowed with trusted any",
            ),
            (
                "{trusted: {permission: write}}",
                "authors.untrusted is required",
            ),
            ("{trusted: any, forks: trusted}", "field forks not found"),
        ];
        let untrusted_cases = [
            ("ignore", "authors.untrusted must be skip or a mapping"),
            (
                "{pipeline: light, on_findings: comment, on_clean: comment}",
                "unknown pipeline",
            ),
            (
                "{pipeline: side, on_findings: comment, on_clean: comment}",
                "checkout base",
            ),
            (
                "{pipeline: main, on_findings: comment, on_clean: approve}",
                "on_clean must be",
            ),
            (
                "{pipeline: main, on_findings: ignore, on_clean: comment}",
                "on_findings must be",
            ),
            (
                "{pipeline: main, on_findings: comment, on_clean: await, on_notes: comment}",
                "on_notes",
            ),
            (
                "{pipeline: main, on_findings: comment, on_clean: comment, prompt: x.md}",
                "field prompt",
            ),
        ];
        let mut cases = vec![(
            VALID_POLICY.replacen(SPECIAL_AUTHORS, "{match: acme/special,", 1),
            "no authors".to_owned(),
            "repositories[0] (acme/special): authors is required",
        )];
        for (value, want) in authors_cases {
            cases.push((with_authors(VALID_POLICY, value), value.to_owned(), want));
        }
        for (value, want) in untrusted_cases {
            let authors = format!("{{trusted: {{permission: write}}, untrusted: {value}}}");
            cases.push((with_authors(VALID_POLICY, &authors), authors, want));
        }
        for (document, name, want) in cases {
            assert_ne!(
                document, VALID_POLICY,
                "{name}: mutation did not change the policy"
            );
            match parse(document.as_bytes(), prompts) {
                Ok(_) => panic!("{name}: parse succeeded, want an error mentioning {want:?}"),
                Err(error) => assert!(
                    error.to_string().contains(want),
                    "{name}: error = {error}, want it to mention {want:?}"
                ),
            }
        }
    }

    #[test]
    fn restricted_authors_parse_into_their_sections() {
        let review = "{pipeline: main, on_findings: comment, on_clean: await}";
        let value = format!(
            "{{trusted: {{logins: [ab, \"cd[bot]\"], permission: admin}}, untrusted: {review}}}"
        );
        let document = with_authors(VALID_POLICY, &value);
        let parsed = parse(document.as_bytes(), prompts).expect("the restricted policy parses");
        let main = parsed
            .resolve("acme/special")
            .map(|rule| rule.pipeline.clone());
        let want = Authors::Restricted {
            trusted: TrustedAuthors {
                logins: vec!["ab".to_owned(), "cd[bot]".to_owned()],
                permission: Some(Permission::Admin),
            },
            untrusted: Untrusted::Review(Box::new(UntrustedReview {
                pipeline: main.expect("acme/special has a pipeline"),
                on_findings: OnFindings::Comment,
                on_clean: OnClean::Await,
            })),
        };
        assert_eq!(authors_of(&parsed, "acme/special"), Some(&want));
        assert_eq!(authors_of(&parsed, "acme/other"), Some(&Authors::Any));
        assert_eq!(authors_of(&parsed, "other/repository"), None);
        let skip = with_authors(VALID_POLICY, "{trusted: {logins: [ab]}, untrusted: skip}");
        let skipping = parse(skip.as_bytes(), prompts).expect("the skipping policy parses");
        assert!(
            matches!(
                authors_of(&skipping, "acme/special"),
                Some(Authors::Restricted { untrusted: Untrusted::Skip, trusted })
                    if trusted.permission.is_none()
            ),
            "authors = {:?}",
            authors_of(&skipping, "acme/special")
        );
    }

    #[test]
    fn trusted_logins_follow_the_github_login_grammar() {
        // A managed user is `handle_shortcode`; the whole login has at most 39 bytes.
        let longest = format!("{}_octo", "a".repeat(34));
        let too_long = format!("{}_octo", "a".repeat(35));
        let accepted = [
            "octocat",
            "a--b-",
            "coding-agent[bot]",
            "mona-cat_octo",
            "octo_admin",
            "2abvd19d_admin",
            longest.as_str(),
        ];
        let refused = [
            "_octo",
            "mona_",
            "mona__octo",
            "mona_cat_octo",
            "-mona_octo",
            "mona-_octo",
            "mona--cat_octo",
            "mona_oc-to",
            "mona_octo[bot]",
            "mona.cat_octo",
            "mona/cat_octo",
            "mona%2f_octo",
            "mona cat_octo",
            "mona_\u{f6}cto",
            ".",
            "..",
            "app/devin",
            too_long.as_str(),
            "Mona-Cat_octo",
        ];
        let document = |login: &str| {
            let value = format!("{{trusted: {{logins: [\"{login}\"]}}, untrusted: skip}}");
            with_authors(VALID_POLICY, &value)
        };
        for login in accepted {
            match parse(document(login).as_bytes(), prompts) {
                Ok(parsed) => assert!(
                    matches!(
                        authors_of(&parsed, "acme/special"),
                        Some(Authors::Restricted { trusted, .. }) if trusted.logins == [login]
                    ),
                    "{login}: authors = {:?}",
                    authors_of(&parsed, "acme/special")
                ),
                Err(error) => panic!("{login}: {error}"),
            }
        }
        for login in refused {
            let want = format!("authors.trusted.logins: {login:?} must be");
            match parse(document(login).as_bytes(), prompts) {
                Ok(_) => panic!("{login}: parse succeeded, want an error mentioning {want:?}"),
                Err(error) => assert!(
                    error.to_string().contains(&want),
                    "{login}: error = {error}, want it to mention {want:?}"
                ),
            }
        }
    }

    #[test]
    fn rule_match_owner_follows_the_github_login_grammar() {
        // The solo/* rule is the only one that publishes a comment on a clean review.
        let document = |pattern: &str| {
            VALID_POLICY.replacen("match: solo/*", &format!("match: \"{pattern}\""), 1)
        };
        let accepted = [
            ("mona-cat_octo/*", "mona-cat_octo/widget"),
            ("mona-cat_octo/widget", "mona-cat_octo/widget"),
            ("octo_admin/*", "octo_admin/tools"),
        ];
        let refused = [
            "_octo/*",
            "mona_/*",
            "mona__octo/*",
            "mona_cat_octo/*",
            "mona-_octo/widget",
            "Mona-Cat_octo/*",
            "mona-cat_octo[bot]/*",
        ];
        for (pattern, repository) in accepted {
            match parse(document(pattern).as_bytes(), prompts) {
                Ok(parsed) => assert_eq!(
                    parsed.resolve(repository).map(|rule| rule.on_clean.clone()),
                    Some(OnClean::Comment),
                    "{pattern}: {repository} must resolve to its rule"
                ),
                Err(error) => panic!("{pattern}: {error}"),
            }
        }
        for pattern in refused {
            let want = "match must be owner/repository or owner/* in lowercase";
            match parse(document(pattern).as_bytes(), prompts) {
                Ok(_) => panic!("{pattern}: parse succeeded, want an error mentioning {want:?}"),
                Err(error) => assert!(
                    error.to_string().contains(want),
                    "{pattern}: error = {error}, want it to mention {want:?}"
                ),
            }
        }
    }

    #[test]
    fn every_example_policy_parses() {
        let examples = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&examples).expect("the examples directory is readable") {
            let path = entry.expect("an examples entry").path().join("policy.yaml");
            if path.is_file() {
                names.push(path);
            }
        }
        names.sort();
        assert!(
            names.len() >= 8,
            "found only {} example policies",
            names.len()
        );
        for path in &names {
            let document = std::fs::read(path).expect("the example policy is readable");
            // Most examples ship no prompt files, so every prompt path reads as one line.
            if let Err(error) = parse(&document, |_| Ok(b"Review the pull request.".to_vec())) {
                panic!("{}: error = {error}", path.display());
            }
        }
    }

    #[test]
    fn load_rejects_oversized_prompt() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let root = directory.path();
        std::fs::create_dir_all(root.join("prompts")).expect("prompts directory");
        std::fs::write(
            root.join("prompts").join("main.md"),
            "a".repeat(MAX_PROMPT_BYTES + 1),
        )
        .expect("main prompt");
        std::fs::write(root.join("prompts").join("side.md"), "Review.").expect("side prompt");
        std::fs::write(root.join("policy.yaml"), VALID_POLICY).expect("policy file");
        match load(&root.join("policy.yaml")) {
            Ok(_) => panic!("an oversized prompt must be rejected"),
            Err(error) => assert!(error.to_string().contains("exceeds"), "error = {error}"),
        }
        match load(&root.join("missing.yaml")) {
            Ok(_) => panic!("a missing policy file must be rejected"),
            Err(error) => assert!(is_not_found(&error), "missing policy error = {error}"),
        }
    }
}
