//! Bridge dsh's server→client requests onto the approval / question seams.
//!
//! dsh asks the host before a mutating tool runs (`approval/request`) and when a
//! tool needs a human answer (`ask_user_question`). Both are answered through
//! the seams the deployment already installed, so a harness turn is exactly as
//! strict as a native one:
//!
//! * no approval provider ⇒ `Unavailable` ⇒ we answer with a JSON-RPC error
//!   carrying the reason (ADR-0016 fail-closed), never an allow;
//! * no question provider ⇒ JSON-RPC error, so the tool fails closed instead of
//!   receiving an empty string that looks like an answer.
//!
//! The wire shape is dsh's, not ours: `approval/request` carries
//! `{sessionId, toolName, callId, reason}` and the answer is
//! `{"outcome": "allowed-once" | "rejected" | "cancelled"}`. Both are
//! single-sourced here ([`approval_params`] / [`approval_result`]) so the A2A
//! bridge cannot drift from the pooled one — the snake_case spelling we used to
//! send was silently ignored, which is how a deployment ended up with
//! "no approval channel".

use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;

use agent_core::seams::{
    ApprovalBroker, ApprovalDecision, ApprovalRequest, PermissionPreset, UserQuestions,
};

use crate::rpc::{ServerRequestHandler, CODE_METHOD_NOT_FOUND};

/// JSON-RPC "invalid params".
pub const CODE_INVALID_PARAMS: i64 = -32602;
/// JSON-RPC server error used when no approver could answer.
///
/// An error, not `rejected`: the model must see *why* nobody answered, and this
/// can never be mistaken for a grant.
pub const CODE_APPROVAL_UNAVAILABLE: i64 = -32001;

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
                let question = params
                    .get("question")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        (
                            CODE_INVALID_PARAMS,
                            "question request without `question`".into(),
                        )
                    })?;
                let options: Vec<String> = params
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                match self.questions.ask(question, &options).await {
                    Ok(answer) => Ok(json!({"answer": answer})),
                    Err(e) => Err((CODE_METHOD_NOT_FOUND, e.to_string())),
                }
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

    #[tokio::test]
    async fn questions_use_the_installed_provider_and_fail_closed_without_one() {
        let answering = SeamApprovalBridge::new(
            Arc::new(AutoAllow),
            Arc::new(Answering),
            "s1",
            PermissionPreset::WorkspaceWrite,
        );
        let answer = answering
            .handle(
                crate::rpc::METHOD_USER_QUESTION,
                &json!({"question": "which env?", "options": ["dev", "prod"]}),
            )
            .await
            .expect("handled");
        assert_eq!(answer["answer"], "dev");

        // No options: the provider still gets a chance to answer freely.
        let free = answering
            .handle(
                crate::rpc::METHOD_USER_QUESTION,
                &json!({"question": "anything else?"}),
            )
            .await
            .expect("handled");
        assert_eq!(free["answer"], "free form");

        let headless = SeamApprovalBridge::new(
            Arc::new(AutoAllow),
            Arc::new(NoQuestions),
            "s1",
            PermissionPreset::WorkspaceWrite,
        );
        let err = headless
            .handle(
                crate::rpc::METHOD_USER_QUESTION,
                &json!({"question": "which env?"}),
            )
            .await
            .unwrap_err();
        assert_eq!(err.0, CODE_METHOD_NOT_FOUND);
        assert!(err.1.contains("unavailable"), "{err:?}");

        // Malformed requests and unknown methods are refused.
        assert_eq!(
            headless
                .handle(crate::rpc::METHOD_USER_QUESTION, &json!({}))
                .await
                .unwrap_err()
                .0,
            CODE_INVALID_PARAMS
        );
        assert_eq!(
            headless.handle("fs/read", &json!({})).await.unwrap_err().0,
            CODE_METHOD_NOT_FOUND
        );
    }
}
