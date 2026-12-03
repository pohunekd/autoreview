//! Parsing of the structured output of a finished agy (Antigravity CLI) session.

// Rust guideline compliant 2026-12-02

use autoreview_policy::Checkout;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::{BoxError, Error};
use crate::model::{PullRequest, ReviewerResult};
use crate::protocol::claude::{ClaudeArtifact, ClaudeWrapper, result_from_artifact};
use crate::protocol::reason::trailing_reason;
use crate::protocol::request::checkout_name;
use crate::protocol::validate::{
    review_adapter_outdated, review_diff_too_large, review_head_unavailable,
    review_project_config_refused,
};
use crate::protocol::{decode_go_base64, go_utf8_lossy, refuse_case_variant_keys};

/// Protocol name of the wrapper around a finished structured agy session.
pub(crate) const AGY_RESULT_PROTOCOL: &str = "autoreview-agy/v1";

/// Mode of a wrapper whose run enforced the request's schema; the only mode of the adapter.
const MODE_STRUCTURED: &str = "structured";

/// Refusal of the adapter when the pull request head is not in the review checkout.
const REFUSAL_HEAD_UNAVAILABLE: &str = "head_unavailable";

/// Refusal of the adapter when the review checkout holds project configuration that agy loads.
const REFUSAL_PROJECT_CONFIG: &str = "project_config";
const REFUSAL_VERSION_UNSUPPORTED: &str = "version_unsupported";

/// Refusal of the adapter when the diff of the change is over its size limit, so the reviewer
/// could not see all of it.
const REFUSAL_DIFF_TOO_LARGE: &str = "diff_too_large";

/// Exit code of the wrapper when the adapter refuses the run.
const EXIT_REFUSED: i64 = 64;

/// `status` of an agy output envelope whose run finished.
const STATUS_SUCCESS: &str = "SUCCESS";

/// Error code of an agy output envelope or wrapper content that the engine refuses.
const AGY_RESULT_INVALID: &str = "agy_result_invalid";

/// The output envelope that `agy --print --output-format json` writes.
///
/// Fields the engine does not read (`usage`, `duration_seconds`, `conversation_id`) are
/// ignored, because agy adds fields between releases; the artifact itself is read strictly.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct AgyEnvelope<T> {
    /// `SUCCESS` for a finished run.
    status: String,
    /// The structured output serialized as text.
    response: String,
    /// Schema-shaped output of the run; absent or `null` is refused.
    structured_output: Option<T>,
}

/// Parses the structured output of a finished agy session on `checkout` into a reviewer result.
///
/// # Errors
///
/// Returns `review_output_incomplete` for empty output, `review_wrapper_invalid` for a wrapper
/// that is not the adapter's or an agy run with an exit code other than 0, `agy_result_invalid`
/// for an envelope the engine refuses, `review_adapter_outdated` for a wrapper that did not
/// check the review checkout or for an unsupported agy version, `review_head_unavailable` for
/// the refusal `head_unavailable`, `review_project_config_refused` for `project_config`,
/// `review_diff_too_large` for `diff_too_large`, `review_result_invalid` for any other refusal, and
/// `review_output_invalid` with a reason for an artifact that names another pull request or
/// head, has no findings list or has a finding the engine refuses.
pub(crate) fn parse_agy_output(
    pr: &PullRequest,
    checkout: &Checkout,
    raw: &str,
) -> Result<ReviewerResult, Error> {
    let artifact: ClaudeArtifact = decode_structured(raw, checkout)?;
    result_from_artifact(pr, artifact)
}

/// Reads the structured output of a finished agy session on `checkout`.
///
/// A refusal of the adapter is `review_head_unavailable` for a missing head,
/// `review_project_config_refused` for project configuration in the checkout,
/// `review_adapter_outdated` for an unsupported agy version, `review_diff_too_large` for a
/// diff over the adapter's limit, and `review_result_invalid` otherwise. A wrapper whose `checked_checkout` is not the name of
/// `checkout` is `review_adapter_outdated`. A `review_wrapper_invalid` of a run whose exit code
/// is not 0 carries the end of its stderr; a non-empty stderr of a run with exit code 0 is
/// allowed, because agy writes the notice of a soft-denied tool call there.
fn decode_structured<T>(raw: &str, checkout: &Checkout) -> Result<T, Error>
where
    T: DeserializeOwned + PartialEq + Default,
{
    if raw.trim().is_empty() {
        return Err(Error::workflow("review_output_incomplete", false, None));
    }
    refuse_case_variant_keys(raw, "review_wrapper_invalid")?;
    let wrapper: ClaudeWrapper = serde_json::from_str(raw).map_err(|_| wrapper_invalid())?;
    if !wrapper.refusal.is_empty() {
        return Err(adapter_refusal(&wrapper));
    }
    if wrapper.protocol == AGY_RESULT_PROTOCOL
        && wrapper.checked_checkout != checkout_name(checkout)
    {
        return Err(review_adapter_outdated());
    }
    let stderr = decode_go_base64(&wrapper.stderr_base64);
    if stderr.is_none()
        || wrapper.protocol != AGY_RESULT_PROTOCOL
        || wrapper.mode != MODE_STRUCTURED
    {
        return Err(wrapper_invalid());
    }
    if wrapper.exit_code != 0 {
        return Err(wrapper_refused(wrapper.exit_code, stderr.as_deref()));
    }
    let stdout = decode_go_base64(&wrapper.stdout_base64).ok_or_else(wrapper_invalid)?;
    let text = go_utf8_lossy(&stdout);
    refuse_case_variant_keys(&text, AGY_RESULT_INVALID)?;
    if !text
        .trim_start_matches([' ', '\t', '\n', '\r'])
        .starts_with('{')
    {
        return Err(result_invalid());
    }
    let envelope: AgyEnvelope<T> = serde_json::from_str(&text).map_err(|_| result_invalid())?;
    if envelope.status != STATUS_SUCCESS {
        return Err(result_invalid());
    }
    let Some(structured) = envelope.structured_output else {
        return Err(result_invalid());
    };
    check_response_agreement(&envelope.response, &structured)?;
    Ok(structured)
}

/// Checks the `response` text against the structured output.
///
/// A response that is not JSON is not compared. A JSON response must read as the same
/// artifact, so a duplicate key, a null field or a type error in it is refused.
fn check_response_agreement<T>(response: &str, structured: &T) -> Result<(), Error>
where
    T: DeserializeOwned + PartialEq,
{
    let Ok(value) = serde_json::from_str::<Value>(response) else {
        return Ok(());
    };
    if !value.is_object() {
        return Err(result_invalid());
    }
    refuse_case_variant_keys(response, AGY_RESULT_INVALID)?;
    match serde_json::from_str::<T>(response) {
        Ok(parsed) if parsed == *structured => Ok(()),
        _ => Err(result_invalid()),
    }
}

/// The error of a wrapper with a refusal, which never carries a review.
///
/// Only the adapter's exact refusals of a missing head, of project configuration, of an
/// unsupported agy version and of a diff over the limit (`diff_too_large`) stop the review; any
/// other refusal is a run that a fresh session may repeat. Its cause is the end of
/// the decoded stderr, where the adapter writes its message. The stderr is untrusted, so it is
/// bounded and neutralized, and it only goes into the log line of the refused output.
fn adapter_refusal(wrapper: &ClaudeWrapper) -> Error {
    if wrapper.protocol == AGY_RESULT_PROTOCOL
        && wrapper.exit_code == EXIT_REFUSED
        && wrapper.stdout_base64.is_empty()
    {
        match wrapper.refusal.as_str() {
            REFUSAL_HEAD_UNAVAILABLE => return review_head_unavailable(),
            REFUSAL_PROJECT_CONFIG => return review_project_config_refused(),
            REFUSAL_VERSION_UNSUPPORTED => return review_adapter_outdated(),
            REFUSAL_DIFF_TOO_LARGE => return review_diff_too_large(),
            _ => {}
        }
    }
    let reason = decode_go_base64(&wrapper.stderr_base64)
        .map(|stderr| trailing_reason(&stderr))
        .unwrap_or_default();
    if reason.is_empty() {
        return Error::workflow("review_result_invalid", true, None);
    }
    Error::workflow(
        "review_result_invalid",
        true,
        Some(BoxError::from(format!(
            "agy adapter refused the run: {reason}"
        ))),
    )
}

/// Error of a refused wrapper, with the end of the stderr of a failed run.
///
/// The end of the decoded `stderr` of a run whose `exit_code` is not 0 is the cause. It quotes
/// agy's output, which is untrusted, so it is bounded and neutralized. It only goes into the
/// log line of the refused output: the recorded failure keeps only the code.
fn wrapper_refused(exit_code: i64, stderr: Option<&[u8]>) -> Error {
    let reason = stderr.map(trailing_reason).unwrap_or_default();
    if reason.is_empty() {
        return wrapper_invalid();
    }
    Error::workflow(
        "review_wrapper_invalid",
        true,
        Some(BoxError::from(format!(
            "agy exited with status {exit_code}: {reason}"
        ))),
    )
}

/// The wrapper of an agy session that the engine refuses.
fn wrapper_invalid() -> Error {
    Error::workflow("review_wrapper_invalid", true, None)
}

/// The output envelope of an agy session that the engine refuses.
fn result_invalid() -> Error {
    Error::workflow(AGY_RESULT_INVALID, true, None)
}

#[cfg(test)]
mod tests {
    use autoreview_policy::Checkout;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde_json::{Value, json};

    use crate::error::error_code;
    use crate::protocol::fixtures::{
        agy_output, agy_session, agy_session_raw, sha, test_pull_request,
    };
    use crate::protocol::validate::reviewer_output_retryable;

    use super::{AGY_RESULT_PROTOCOL, parse_agy_output};

    fn finding() -> Value {
        json!({
            "id": "C001", "severity": "high", "confidence": "high", "blocking": true,
            "path": "a.go", "line": 4, "side": "RIGHT", "title": "Bug", "body": "Details."
        })
    }

    fn structured(pr: &crate::model::PullRequest) -> Value {
        json!({
            "repository": pr.repository,
            "number": pr.number,
            "head_sha": pr.head_sha,
            "summary": "Reviewed the change thoroughly and found the listed issues.",
            "findings": []
        })
    }

    #[test]
    fn a_finished_run_parses_into_findings() {
        let pr = test_pull_request(3);
        let result = parse_agy_output(
            &pr,
            &Checkout::Base,
            &agy_output(&pr, json!([finding()]), None),
        )
        .expect("the output parses");

        assert_eq!(result.findings.len(), 1);
        assert_eq!(result.findings[0].source_id, "C001");
        assert!(!result.findings[0].non_blocking);
    }

    #[test]
    fn stderr_notices_of_a_successful_run_are_allowed() {
        let pr = test_pull_request(3);
        let envelope = json!({
            "status": "SUCCESS", "response": "", "structured_output": structured(&pr),
            "usage": {"input_tokens": 1}, "duration_seconds": 2.5
        });
        let wrapper = json!({
            "protocol": AGY_RESULT_PROTOCOL, "mode": "structured", "exit_code": 0,
            "stdout_base64": STANDARD.encode(envelope.to_string()),
            "stderr_base64": STANDARD.encode("tool call soft-denied\n"),
            "checked_checkout": "base"
        });

        parse_agy_output(&pr, &Checkout::Base, &format!("{wrapper}\n"))
            .expect("a notice on stderr and extra envelope fields are tolerated");
    }

    // One row per envelope the engine refuses; each is retried with a fresh run except where
    // the code says otherwise.
    #[test]
    fn envelopes_that_are_not_a_finished_structured_run_are_refused() {
        let pr = test_pull_request(5);
        let valid = structured(&pr);
        let mut other = valid.clone();
        other["summary"] = json!("Another summary of the change.");
        let envelope = |status: &str, response: Value, output: Value| {
            json!({"status": status, "response": response, "structured_output": output}).to_string()
        };
        let duplicate = format!(
            r#"{{"status":"SUCCESS","response":"","structured_output":{{"repository":"acme/widget","number":5,"head_sha":"{}","summary":"Reviewed the change thoroughly.","findings":[],"findings":[]}}}}"#,
            sha("a")
        );
        let rows: Vec<(&str, String, Option<&str>)> = vec![
            (
                "success",
                envelope("SUCCESS", json!(valid.to_string()), valid.clone()),
                None,
            ),
            (
                "response that is not JSON",
                envelope("SUCCESS", json!("Prose."), valid.clone()),
                None,
            ),
            (
                "error status",
                envelope("ERROR", json!(valid.to_string()), valid.clone()),
                Some("agy_result_invalid"),
            ),
            (
                "waiting status",
                envelope("WAITING", json!(""), valid.clone()),
                Some("agy_result_invalid"),
            ),
            (
                "response differs",
                envelope("SUCCESS", json!(other.to_string()), valid.clone()),
                Some("agy_result_invalid"),
            ),
            (
                "response is another JSON value",
                envelope("SUCCESS", json!("null"), valid.clone()),
                Some("agy_result_invalid"),
            ),
            (
                "no structured output",
                json!({"status": "SUCCESS", "response": ""}).to_string(),
                Some("agy_result_invalid"),
            ),
            (
                "null structured output",
                envelope("SUCCESS", json!(""), Value::Null),
                Some("agy_result_invalid"),
            ),
            (
                "structured output of another type",
                envelope("SUCCESS", json!(""), json!(["x"])),
                Some("agy_result_invalid"),
            ),
            ("stdout null", "null".to_owned(), Some("agy_result_invalid")),
            (
                "stdout prose",
                "Review done.".to_owned(),
                Some("agy_result_invalid"),
            ),
            ("repeated key", duplicate, Some("agy_result_invalid")),
            (
                "case-variant key",
                r#"{"status":"SUCCESS","STATUS":"ERROR","structured_output":{}}"#.to_owned(),
                Some("agy_result_invalid"),
            ),
        ];
        for (name, stdout, expected) in rows {
            let outcome = parse_agy_output(&pr, &Checkout::Base, &agy_session_raw(&stdout));
            match expected {
                Some(code) => {
                    let err = outcome.expect_err(name);
                    assert_eq!(error_code(&err), code, "{name}");
                    assert!(reviewer_output_retryable(&err), "{name}");
                }
                None => {
                    outcome.expect(name);
                }
            }
        }
    }

    #[test]
    fn an_artifact_for_another_head_or_without_findings_is_refused() {
        let pr = test_pull_request(3);
        let mut other_head = structured(&pr);
        other_head["head_sha"] = json!(sha("e"));
        let mut no_findings = structured(&pr);
        no_findings
            .as_object_mut()
            .expect("an object")
            .remove("findings");
        for (name, artifact) in [("other head", other_head), ("no findings", no_findings)] {
            let err =
                parse_agy_output(&pr, &Checkout::Base, &agy_session(&artifact)).expect_err(name);
            assert_eq!(error_code(&err), "review_output_invalid", "{name}");
        }
    }

    // The adapter's refusals: a missing head, project configuration, an unsupported version and
    // a diff over the limit (`diff_too_large` is `review_diff_too_large`) stop the review, since
    // a fresh run of the same checkout is refused the same way; any other refusal carries the
    // adapter's message as a retried `review_result_invalid`.
    #[test]
    fn adapter_refusals_map_to_their_codes() {
        let pr = test_pull_request(3);
        let refusal = |reason: &str, exit_code: i64, stdout: &str, protocol: &str| {
            format!(
                "{}\n",
                json!({
                    "protocol": protocol,
                    "mode": "structured",
                    "exit_code": exit_code,
                    "stdout_base64": stdout,
                    "stderr_base64": STANDARD.encode("agy-adapter: refused\n"),
                    "refusal": reason
                })
            )
        };
        let cases = [
            (
                "head unavailable",
                refusal("head_unavailable", 64, "", AGY_RESULT_PROTOCOL),
                "review_head_unavailable",
                false,
            ),
            (
                "project config",
                refusal("project_config", 64, "", AGY_RESULT_PROTOCOL),
                "review_project_config_refused",
                false,
            ),
            (
                "project config with exit status 0",
                refusal("project_config", 0, "", AGY_RESULT_PROTOCOL),
                "review_result_invalid",
                true,
            ),
            (
                "project config with output",
                refusal("project_config", 64, "e30=", AGY_RESULT_PROTOCOL),
                "review_result_invalid",
                true,
            ),
            (
                "checkout invalid",
                refusal("checkout_invalid", 64, "", AGY_RESULT_PROTOCOL),
                "review_result_invalid",
                true,
            ),
            (
                "diff too large",
                refusal("diff_too_large", 64, "", AGY_RESULT_PROTOCOL),
                "review_diff_too_large",
                false,
            ),
            (
                "version unsupported",
                refusal("version_unsupported", 64, "", AGY_RESULT_PROTOCOL),
                "review_adapter_outdated",
                false,
            ),
            (
                "refusal under another protocol",
                refusal("project_config", 64, "", "autoreview-claude/v1"),
                "review_result_invalid",
                true,
            ),
        ];
        for (name, raw, code, retryable) in cases {
            let err = parse_agy_output(&pr, &Checkout::Base, &raw).expect_err(name);
            assert_eq!(error_code(&err), code, "{name}");
            assert_eq!(reviewer_output_retryable(&err), retryable, "{name}");
        }
    }

    #[test]
    fn wrappers_that_are_not_an_agy_result_are_refused() {
        let pr = test_pull_request(3);
        let valid: Value =
            serde_json::from_str(&agy_output(&pr, json!([]), None)).expect("the fixture is JSON");
        let with = |field: &str, value: Value| {
            let mut wrapper = valid.clone();
            wrapper[field] = value;
            format!("{wrapper}\n")
        };
        let mut unchecked = valid.clone();
        unchecked
            .as_object_mut()
            .expect("an object")
            .remove("checked_checkout");
        let cases = [
            (
                "claude protocol",
                with("protocol", json!("autoreview-claude/v1")),
                "review_wrapper_invalid",
            ),
            (
                "text mode",
                with("mode", json!("text")),
                "review_wrapper_invalid",
            ),
            (
                "bad stderr",
                with("stderr_base64", json!("not base64!")),
                "review_wrapper_invalid",
            ),
            (
                "bad stdout",
                with("stdout_base64", json!("not base64!")),
                "review_wrapper_invalid",
            ),
            (
                "exit status 3",
                with("exit_code", json!(3)),
                "review_wrapper_invalid",
            ),
            (
                "head checkout",
                with("checked_checkout", json!("head")),
                "review_adapter_outdated",
            ),
            (
                "no checked checkout",
                format!("{unchecked}\n"),
                "review_adapter_outdated",
            ),
            ("not JSON", "AGY_ERROR".to_owned(), "review_wrapper_invalid"),
            ("empty", "\n".to_owned(), "review_output_incomplete"),
        ];
        for (name, raw, code) in cases {
            let err = parse_agy_output(&pr, &Checkout::Base, &raw).expect_err(name);
            assert_eq!(error_code(&err), code, "{name}");
        }
    }

    #[test]
    fn a_failed_run_carries_the_end_of_its_stderr() {
        let pr = test_pull_request(3);
        let wrapper = json!({
            "protocol": AGY_RESULT_PROTOCOL, "mode": "structured", "exit_code": 3,
            "stdout_base64": "", "stderr_base64": STANDARD.encode("AGY_ERROR: quota\n"),
            "checked_checkout": "base"
        });

        let err = parse_agy_output(&pr, &Checkout::Base, &format!("{wrapper}\n"))
            .expect_err("a run that exits with status 3 is refused");

        assert_eq!(error_code(&err), "review_wrapper_invalid");
        assert!(
            format!("{err:?}").contains("AGY_ERROR: quota"),
            "err = {err:?}"
        );
    }
}
