//! Bridge dsh's server→client requests onto the approval / question seams.
//!
//! dsh asks the host before a mutating tool runs (`approval/request`) and when a
//! tool needs a human answer (`user-question/ask`). Both are answered through
//! the seams the deployment already installed, so a harness turn is exactly as
//! strict as a native one:
//!
//! * no approval provider ⇒ `Unavailable` ⇒ we answer with a JSON-RPC error
//!   carrying the reason (ADR-0016 fail-closed), never an allow;
//! * no question provider ⇒ JSON-RPC error, so the tool fails closed instead of
//!   receiving an empty string that looks like an answer.
//!
//! Both wire shapes are dsh's, not ours:
//!
//! | request | params | answer |
//! |---|---|---|
//! | `approval/request` | `{sessionId, toolName, callId, reason}` | `{"outcome": "allowed-once" \| "rejected" \| "cancelled"}` |
//! | `user-question/ask` | `{requestId, sessionId, questions: [{id, question, options?}]}` | `{"answers": [{id, selected: [...], custom?}]}` |
//!
//! They are single-sourced here ([`approval_params`] / [`approval_result`] and
//! [`user_question_params`] / [`answer_questions`]) so the A2A bridge cannot
//! drift from the pooled one — the snake_case approval spelling we used to send
//! was silently ignored, and the question method was named after the tool
//! (`ask_user_question`) instead of the RPC (`user-question/ask`), which is how
//! a deployment ended up with "no approval channel" and "no question channel".

use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;

use agent_core::seams::{
    ApprovalBroker, ApprovalDecision, ApprovalRequest, PermissionPreset, SeamError, UserQuestions,
};

use crate::rpc::{ServerRequestHandler, CODE_METHOD_NOT_FOUND};

/// JSON-RPC "invalid params".
pub const CODE_INVALID_PARAMS: i64 = -32602;
/// JSON-RPC server error used when no approver could answer.
///
/// An error, not `rejected`: the model must see *why* nobody answered, and this
/// can never be mistaken for a grant.
pub const CODE_APPROVAL_UNAVAILABLE: i64 = -32001;
/// JSON-RPC server error used when no question provider could answer.
///
/// An error, not `{"answers": []}`: an empty batch is not an implicit approval,
/// and the model must see why nobody answered.
pub const CODE_QUESTION_UNAVAILABLE: i64 = -32002;

/// The fields dsh sends in `approval/request`.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalCall {
    pub tool: String,
    pub session: Option<String>,
    pub arguments: Value,
    pub reason: Option<String>,
}

/// Parse `approval/request` params.
///
/// `toolName` is the field dsh 0.2.x sends; `tool` stays accepted so an older
/// runtime does not turn every request into "invalid params".
pub fn approval_params(params: &Value) -> Result<ApprovalCall, (i64, String)> {
    let tool = params
        .get("toolName")
        .or_else(|| params.get("tool"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            (
                CODE_INVALID_PARAMS,
                "approval request without `toolName`".to_string(),
            )
        })?;
    Ok(ApprovalCall {
        tool: tool.to_string(),
        session: params
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string),
        arguments: params.get("arguments").cloned().unwrap_or(Value::Null),
        reason: params
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// The JSON-RPC result for a decision.
///
/// Only `Allow` grants, and only for this one call (`allowed-once`); `Deny`
/// becomes `rejected`. `Unavailable` is an error so the reason survives.
pub fn approval_result(decision: &ApprovalDecision) -> Result<Value, (i64, String)> {
    match decision {
        ApprovalDecision::Allow => Ok(json!({"outcome": "allowed-once"})),
        ApprovalDecision::Deny { .. } => Ok(json!({"outcome": "rejected"})),
        ApprovalDecision::Unavailable { reason } => Err((
            CODE_APPROVAL_UNAVAILABLE,
            format!("approval unavailable: {reason}"),
        )),
    }
}

/// One question inside a `user-question/ask` batch.
#[derive(Debug, Clone, PartialEq)]
pub struct UserQuestion {
    pub id: String,
    pub question: String,
    pub options: Vec<String>,
}

/// Parse the `questions` array of `user-question/ask`.
///
/// Mirrors dsh's own validation (`questions require id and question strings`):
/// a batch must be non-empty and every entry needs both fields, so a malformed
/// request is refused before a provider is asked anything.
pub fn user_question_params(params: &Value) -> Result<Vec<UserQuestion>, (i64, String)> {
    let items = params
        .get("questions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            (
                CODE_INVALID_PARAMS,
                "user-question/ask without a `questions` array".to_string(),
            )
        })?;
    if items.is_empty() {
        return Err((
            CODE_INVALID_PARAMS,
            "user-question/ask with an empty `questions` array".to_string(),
        ));
    }
    let mut questions = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let id = item.get("id").and_then(Value::as_str).ok_or_else(|| {
            (
                CODE_INVALID_PARAMS,
                format!("question {index} without an `id`"),
            )
        })?;
        let question = item
            .get("question")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                (
                    CODE_INVALID_PARAMS,
                    format!("question `{id}` without `question` text"),
                )
            })?;
        questions.push(UserQuestion {
            id: id.to_string(),
            question: question.to_string(),
            options: question_options(item.get("options")),
        });
    }
    Ok(questions)
}

/// Labels from a question's `options`.
///
/// dsh forwards the tool's own option objects unchanged, so accept a bare
/// string or an object carrying the label under `label` / `value` / `text`; the
/// seam only speaks labels. Anything else contributes no option, which makes the
/// answer free text instead of dropping the question.
fn question_options(raw: Option<&Value>) -> Vec<String> {
    raw.and_then(Value::as_array)
        .map(|items| items.iter().filter_map(option_label).collect())
        .unwrap_or_default()
}

fn option_label(item: &Value) -> Option<String> {
    if let Some(label) = item.as_str() {
        return Some(label.to_string());
    }
    ["label", "value", "text"]
        .iter()
        .find_map(|key| item.get(*key).and_then(Value::as_str))
        .map(str::to_string)
}

/// The result item for one question.
///
/// An answer that names an offered option goes in `selected` (dsh requires the
/// field); anything else is free text and goes in `custom`. `selected` is always
/// present, so `{}` can never be read as an answer.
pub fn question_answer(question: &UserQuestion, answer: &str) -> Value {
    if question.options.iter().any(|option| option == answer) {
        json!({"id": question.id, "selected": [answer]})
    } else {
        json!({"id": question.id, "selected": [], "custom": answer})
    }
}

/// Answer a whole `user-question/ask` batch through `provider`.
///
/// The seam is single-question, so a batch becomes one call per question in
/// order. A failure anywhere becomes an error instead of a partial list: dsh
/// requires exactly one answer per original id, and a shorter list would leave
/// the turn with an unanswerable question.
pub async fn answer_questions(
    provider: &dyn UserQuestions,
    params: &Value,
) -> Result<Value, (i64, String)> {
    let questions = user_question_params(params)?;
    let mut answers = Vec::with_capacity(questions.len());
    for question in &questions {
        let answer = provider
            .ask(&question.question, &question.options)
            .await
            .map_err(|e| {
                // `SeamError::Unavailable` already renders its reason, so
                // prefixing the rendered error would read "user question
                // unavailable: capability unavailable: …".
                let message = match e {
                    SeamError::Unavailable(reason) => {
                        format!("user question unavailable: {reason}")
                    }
                    other => format!("user question failed: {other}"),
                };
                (CODE_QUESTION_UNAVAILABLE, message)
            })?;
        answers.push(question_answer(question, &answer));
    }
    Ok(json!({"answers": answers}))
}

/// Answers dsh's approval / question requests from the installed seams.
pub struct SeamApprovalBridge {
    approvals: Arc<dyn ApprovalBroker>,
    questions: Arc<dyn UserQuestions>,
    session: String,
    preset: PermissionPreset,
}

impl SeamApprovalBridge {
    pub fn new(
        approvals: Arc<dyn ApprovalBroker>,
        questions: Arc<dyn UserQuestions>,
        session: impl Into<String>,
        preset: PermissionPreset,
    ) -> Self {
        Self {
            approvals,
            questions,
            session: session.into(),
            preset,
        }
    }
}

#[async_trait]
impl ServerRequestHandler for SeamApprovalBridge {
    fn supports_user_questions(&self) -> bool {
        self.questions.supports_user_questions()
    }

    async fn handle(&self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        match method {
            crate::rpc::METHOD_APPROVAL_REQUEST => {
                let call = approval_params(params)?;
                if let Some(reason) = &call.reason {
                    tracing::debug!(tool = %call.tool, reason = %reason, "dsh approval request");
                }
                // A pooled runtime serves several sessions: prefer the session
                // dsh names in the request, fall back to the bridge default.
                let session = call.session.unwrap_or_else(|| self.session.clone());
                let request = ApprovalRequest::new(call.tool, session, call.arguments)
                    .with_preset(self.preset);
                approval_result(&self.approvals.decide(&request).await)
            }
            crate::rpc::METHOD_USER_QUESTION => {
                answer_questions(self.questions.as_ref(), params).await
            }
            other => Err((
                CODE_METHOD_NOT_FOUND,
                format!("unsupported dsh request: {other}"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::seams::{AutoAllow, DenyAll, NoQuestions};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn deny_all_is_reported_as_a_refusal_with_its_reason() {
        let bridge = SeamApprovalBridge::new(
            Arc::new(DenyAll),
            Arc::new(NoQuestions),
            "s1",
            PermissionPreset::WorkspaceWrite,
        );
        // The payload dsh 0.2.x actually sends: camelCase, no `arguments`.
        let err = bridge
            .handle(
                crate::rpc::METHOD_APPROVAL_REQUEST,
                &json!({
                    "callId": "call_1",
                    "reason": "escalate sandbox to danger-full-access",
                    "sessionId": "s1",
                    "toolName": "bash",
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.0, CODE_APPROVAL_UNAVAILABLE);
        assert!(err.1.contains("unavailable"), "{err:?}");
        assert!(err.1.contains("bash"), "{err:?}");
    }

    #[tokio::test]
    async fn a_denying_broker_is_a_rejection() {
        struct Refuse;
        #[async_trait]
        impl ApprovalBroker for Refuse {
            async fn decide(&self, _req: &ApprovalRequest) -> ApprovalDecision {
                ApprovalDecision::Deny {
                    reason: "not now".into(),
                }
            }
        }
        let bridge = SeamApprovalBridge::new(
            Arc::new(Refuse),
            Arc::new(NoQuestions),
            "s1",
            PermissionPreset::WorkspaceWrite,
        );
        let answer = bridge
            .handle(
                crate::rpc::METHOD_APPROVAL_REQUEST,
                &json!({"toolName": "bash"}),
            )
            .await
            .expect("handled");
        assert_eq!(answer, json!({"outcome": "rejected"}));
    }

    #[test]
    fn approval_params_accept_the_current_and_legacy_spellings() {
        let current = approval_params(&json!({
            "sessionId": "s9",
            "toolName": "bash",
            "reason": "why",
        }))
        .expect("parsed");
        assert_eq!(current.tool, "bash");
        assert_eq!(current.session.as_deref(), Some("s9"));
        assert_eq!(current.reason.as_deref(), Some("why"));
        assert_eq!(current.arguments, Value::Null);

        let legacy = approval_params(&json!({"tool": "fs_write"})).expect("parsed");
        assert_eq!(legacy.tool, "fs_write");
        assert_eq!(legacy.session, None);

        let err = approval_params(&json!({"callId": "c"})).unwrap_err();
        assert_eq!(err.0, CODE_INVALID_PARAMS);
        assert!(err.1.contains("toolName"), "{err:?}");
    }

    #[tokio::test]
    async fn an_installed_broker_can_allow() {
        let bridge = SeamApprovalBridge::new(
            Arc::new(AutoAllow),
            Arc::new(NoQuestions),
            "s1",
            PermissionPreset::FullAccess,
        );
        let answer = bridge
            .handle(
                crate::rpc::METHOD_APPROVAL_REQUEST,
                &json!({"tool": "fs_write"}),
            )
            .await
            .expect("handled");
        assert_eq!(answer, json!({"outcome": "allowed-once"}));
        assert!(bridge
            .handle(crate::rpc::METHOD_APPROVAL_REQUEST, &json!({}))
            .await
            .is_err());
    }

    struct Answering;

    #[async_trait]
    impl UserQuestions for Answering {
        async fn ask(
            &self,
            _question: &str,
            options: &[String],
        ) -> Result<String, agent_core::seams::SeamError> {
            Ok(options
                .first()
                .cloned()
                .unwrap_or_else(|| "free form".into()))
        }
    }

    fn question_bridge(questions: Arc<dyn UserQuestions>) -> SeamApprovalBridge {
        SeamApprovalBridge::new(
            Arc::new(AutoAllow),
            questions,
            "s1",
            PermissionPreset::WorkspaceWrite,
        )
    }

    #[test]
    fn a_bridge_advertises_questions_only_when_it_can_answer_them() {
        assert!(question_bridge(Arc::new(Answering)).supports_user_questions());
        assert!(!question_bridge(Arc::new(NoQuestions)).supports_user_questions());
    }

    #[tokio::test]
    async fn a_question_is_answered_as_an_option_label() {
        let bridge = question_bridge(Arc::new(Answering));
        let answer = bridge
            .handle(
                crate::rpc::METHOD_USER_QUESTION,
                &json!({
                    "requestId": "req_1",
                    "sessionId": "s1",
                    "questions": [
                        {"id": "env", "question": "which env?", "options": ["dev", "prod"]},
                    ],
                }),
            )
            .await
            .expect("handled");
        assert_eq!(
            answer,
            json!({"answers": [{"id": "env", "selected": ["dev"]}]})
        );
    }

    #[tokio::test]
    async fn a_batch_is_one_seam_call_per_question_and_free_text_is_custom() {
        let bridge = question_bridge(Arc::new(Answering));
        let answer = bridge
            .handle(
                crate::rpc::METHOD_USER_QUESTION,
                &json!({
                    "requestId": "req_2",
                    "questions": [
                        {
                            "id": "q1",
                            "question": "pick one",
                            "options": [
                                {"label": "prod", "description": "live"},
                                {"text": "dev"},
                                7,
                            ],
                        },
                        {"id": "q2", "question": "anything else?"},
                    ],
                }),
            )
            .await
            .expect("handled");
        assert_eq!(
            answer,
            json!({"answers": [
                {"id": "q1", "selected": ["prod"]},
                {"id": "q2", "selected": [], "custom": "free form"},
            ]})
        );
    }

    #[tokio::test]
    async fn a_headless_question_is_an_error_never_an_empty_answer() {
        let bridge = question_bridge(Arc::new(NoQuestions));
        let err = bridge
            .handle(
                crate::rpc::METHOD_USER_QUESTION,
                &json!({"requestId": "r", "questions": [{"id": "q", "question": "which?"}]}),
            )
            .await
            .unwrap_err();
        assert_eq!(err.0, CODE_QUESTION_UNAVAILABLE);
        // The seam's reason, prefixed once: `SeamError::Unavailable` renders as
        // "capability unavailable: …", so reusing its Display would say it twice.
        assert_eq!(
            err.1,
            "user question unavailable: no user-question provider is configured (headless run)"
        );

        // Unknown methods stay a plain "method not found".
        assert_eq!(
            bridge.handle("fs/read", &json!({})).await.unwrap_err().0,
            CODE_METHOD_NOT_FOUND
        );
    }

    #[tokio::test]
    async fn other_seam_errors_keep_their_own_wording() {
        struct Refuses;

        #[async_trait]
        impl UserQuestions for Refuses {
            async fn ask(
                &self,
                _question: &str,
                _options: &[String],
            ) -> Result<String, agent_core::seams::SeamError> {
                Err(agent_core::seams::SeamError::Denied(
                    "the task was cancelled".into(),
                ))
            }
        }

        let bridge = question_bridge(Arc::new(Refuses));
        let err = bridge
            .handle(
                crate::rpc::METHOD_USER_QUESTION,
                &json!({"questions": [{"id": "q", "question": "?"}]}),
            )
            .await
            .unwrap_err();
        assert_eq!(err.0, CODE_QUESTION_UNAVAILABLE);
        assert_eq!(
            err.1,
            "user question failed: denied: the task was cancelled"
        );
    }

    #[tokio::test]
    async fn a_failure_mid_batch_answers_nothing() {
        struct FailsOnSecond(AtomicUsize);

        #[async_trait]
        impl UserQuestions for FailsOnSecond {
            async fn ask(
                &self,
                _question: &str,
                _options: &[String],
            ) -> Result<String, agent_core::seams::SeamError> {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok("first".into())
                } else {
                    Err(agent_core::seams::SeamError::Unavailable("gone".into()))
                }
            }
        }

        let bridge = question_bridge(Arc::new(FailsOnSecond(AtomicUsize::new(0))));
        let err = bridge
            .handle(
                crate::rpc::METHOD_USER_QUESTION,
                &json!({"questions": [
                    {"id": "a", "question": "one"},
                    {"id": "b", "question": "two"},
                ]}),
            )
            .await
            .unwrap_err();
        assert_eq!(err.0, CODE_QUESTION_UNAVAILABLE);
        assert!(err.1.contains("gone"), "{err:?}");
    }

    #[test]
    fn malformed_question_batches_are_invalid_params() {
        assert_eq!(
            user_question_params(&json!({})).unwrap_err().0,
            CODE_INVALID_PARAMS
        );
        assert_eq!(
            user_question_params(&json!({"questions": []}))
                .unwrap_err()
                .0,
            CODE_INVALID_PARAMS
        );
        assert_eq!(
            user_question_params(&json!({"questions": [{"question": "no id"}]}))
                .unwrap_err()
                .0,
            CODE_INVALID_PARAMS
        );
        assert_eq!(
            user_question_params(&json!({"questions": [{"id": "q"}]}))
                .unwrap_err()
                .0,
            CODE_INVALID_PARAMS
        );

        // An unusable `options` value contributes no labels rather than failing,
        // which makes the answer free text instead of dropping the question.
        let parsed = user_question_params(&json!({
            "questions": [{"id": "q", "question": "?", "options": "not an array"}],
        }))
        .expect("parsed");
        assert!(parsed[0].options.is_empty());
    }
}
