//! The JSON object that a failed command prints on stdout.

// Rust guideline compliant 2026-06-26

use std::error::Error as StdError;

use autoreview_engine::model::{HEAD_PREFIX_MIN_LEN, SHA_LEN};
use autoreview_engine::stats::{STATS_RANGE_INVALID, STATS_RANGE_MAX_DAYS, STATS_RANGE_TOO_LONG};
use autoreview_engine::{Error, error_code};
use serde::Serialize;

/// Error code of a command with unknown or malformed arguments.
pub(crate) const COMMAND_INVALID: &str = "command_invalid";

/// Error code of a malformed `HEAD_PREFIX` argument.
pub(crate) const HEAD_PREFIX_INVALID: &str = "head_prefix_invalid";

/// Error code of a malformed `HEAD_SHA` argument.
pub(crate) const HEAD_SHA_INVALID: &str = "head_sha_invalid";

/// Error code of a poll that found the discovery lock held.
const DISCOVERY_BUSY: &str = "discovery_busy";

/// Commands and arguments that the message of `command_invalid` lists.
const USAGE: &str = "usage: autoreview [--config PATH] [--env-file PATH] serve | mcp | \
validate [--check-credentials] | poll | retry|resolve|approve --repository OWNER/REPO NUMBER \
HEAD | review --repository OWNER/REPO NUMBER | review-detail WORKFLOW_ID | reviews [LIMIT] | stats [--since DATE \
[--until DATE]] [--json] | report --since DATE [--until DATE] [--repo OWNER/REPO] \
[--pipeline NAME] [--json] | findings list --repo OWNER/REPO --since DATE | candidates | \
awaiting | review-queue | backup-db PATH | \
prune-branches --git-binary PATH [--host HOST] [--older-than-days DAYS] [--yes]; \
autoreview init --dir DIR --login LOGIN --pohunek-host HOST --example NAME [--store-path PATH] \
[--gh-bin PATH] [--pohunek-bin PATH] [--pohunek-state-home PATH] [--pohunek-runtime-dir PATH] \
[--notifier none|matrix|webhook] [--webhook-format json|slack|discord] \
[--matrix-homeserver-url URL] [--matrix-room ROOM] [--matrix-mention-user USER]; \
autoreview profiles install --host HOST --agent claude|codex|agy --name NAME --model MODEL \
--effort EFFORT --agent-binary PATH --maximum-input-bytes BYTES [--maximum-result-bytes BYTES \
--maximum-retention-seconds SECONDS] --pohunek-timeout-seconds SECONDS [--replace]; \
autoreview guard scan --lexicon PATH --max-input-bytes BYTES --threshold SCORE --fields LIST \
CORPUS; autoreview eval validate --cases DIR; autoreview eval run --cases DIR --pipeline NAME \
--git-binary PATH [--repeat N] [--min-recall RATIO] [--max-false-blocking RATIO]; \
autoreview eval add --cases DIR --id ID (--from-pr OWNER/NAME#N --fix SHA | --from-finding \
OWNER/NAME#N:KEY --verdict wrong|right [--description TEXT]) [--store ABS_PATH] \
[--base-sha SHA] [--head-sha SHA] [--base-branch BRANCH] [--head-branch BRANCH] [--path PATH] \
[--lines PATH:FIRST-LAST]; autoreview eval prune --git-binary PATH [--host HOST] [--yes]";

/// The JSON a caller reads from a failed command. It carries stable codes, never raw causes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ErrorResponse {
    /// Stable error code.
    error: String,
    /// Message for a human; it names the code or the configuration key.
    message: String,
    /// Configuration key of a configuration error, or empty.
    #[serde(skip_serializing_if = "String::is_empty")]
    configuration: String,
    /// Whether repeating the same command shortly can succeed.
    retryable: bool,
    /// Whether the caller should wake its agent; no command sets it.
    #[serde(rename = "wakeAgent")]
    wake_agent: bool,
}

/// Returns the response for `error`; a configuration error in its chain decides the code.
pub(crate) fn error_response(error: &(dyn StdError + 'static)) -> ErrorResponse {
    let code = error_code(error);
    let mut response = ErrorResponse {
        error: code.to_owned(),
        message: format!("PR review command failed: {code}."),
        configuration: String::new(),
        retryable: false,
        wake_agent: false,
    };
    if code == COMMAND_INVALID {
        response.message = format!("PR review command arguments are invalid. {USAGE}");
    } else if code == DISCOVERY_BUSY {
        response.message =
            "Another discovery pass holds the lock. Repeat the command shortly.".to_owned();
        response.retryable = true;
    } else if code == HEAD_PREFIX_INVALID {
        response.message = format!(
            "HEAD_PREFIX must be {HEAD_PREFIX_MIN_LEN} to {SHA_LEN} lowercase hexadecimal \
characters of the pull request head, as the Review ID of a notification shows."
        );
    } else if code == HEAD_SHA_INVALID {
        response.message = format!(
            "HEAD_SHA must be the full pull request head, {SHA_LEN} lowercase hexadecimal \
characters; autoreview resolve prints it for a head prefix."
        );
    } else if code == STATS_RANGE_INVALID {
        response.message = "--since and --until must be UTC days as YYYY-MM-DD, neither after \
today (UTC); --until needs --since and must not come before it."
            .to_owned();
    } else if code == STATS_RANGE_TOO_LONG {
        response.message = format!(
            "The stats range covers at most {STATS_RANGE_MAX_DAYS} days; split it into shorter \
ranges."
        );
    }
    if let Some((config_code, name, message)) = first_config_error(error) {
        response.error = config_code.to_owned();
        response.configuration = name.to_owned();
        response.message = match message {
            Some(message) => message.to_owned(),
            None => format!("Configuration is invalid or missing: {name}."),
        };
    }
    response
}

/// Returns the code, key and message of the first configuration error in the chain.
fn first_config_error<'a>(
    error: &'a (dyn StdError + 'static),
) -> Option<(&'a str, &'a str, Option<&'a str>)> {
    std::iter::successors(Some(error), |&current| current.source()).find_map(
        |current| match current.downcast_ref::<Error>() {
            Some(Error::Config {
                code,
                name,
                message,
                ..
            }) => Some((code.as_str(), name.as_str(), message.as_deref())),
            _ => None,
        },
    )
}
