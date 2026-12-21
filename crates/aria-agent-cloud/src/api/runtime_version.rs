//! Admin-only runtime version discovery for orchestrators.
//!
//! Unlike the build-time CLI flag, these values describe what is actually
//! running on this instance: the compiled agent version and the installed dsh
//! harness version.

use axum::Json;
use serde::Serialize;

use crate::auth::Principal;
use crate::version::{dsh_version, AGENT_VERSION};
use crate::AppError;

#[derive(Debug, Serialize)]
pub struct RuntimeVersion {
    pub agent_version: &'static str,
    /// `null` when dsh is not installed or `--version` fails; the console
    /// hides the value instead of showing a misleading placeholder.
    pub dsh_version: Option<String>,
}

pub async fn runtime_version(principal: Principal) -> Result<Json<RuntimeVersion>, AppError> {
    if !principal.is_admin() {
        return Err(AppError::Forbidden(
            "admin scope required to read runtime versions".into(),
        ));
    }
    Ok(Json(RuntimeVersion {
        agent_version: AGENT_VERSION,
        dsh_version: dsh_version().await,
    }))
}
