//! Admin-only maintenance trigger for dsh sandbox reclaim.
//!
//! The actual work lives in `dsh_reclaim::DshReclaimer`; scheduling lives in
//! agenthub. This route is called for every agent instance because only that
//! process knows which local sessions still have a turn in flight.

use axum::extract::State;
use axum::Json;

use crate::app::AppState;
use crate::auth::Principal;
use crate::dsh_reclaim::ReclaimReport;
use crate::AppError;

pub async fn reclaim(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<ReclaimReport>, AppError> {
    if !principal.is_admin() {
        return Err(AppError::Forbidden(
            "admin scope required to reclaim dsh sandboxes".into(),
        ));
    }
    let reclaimer = state.dsh_reclaimer.clone().ok_or_else(|| {
        AppError::Unavailable("dsh sandbox reclaim is not configured on this instance".into())
    })?;
    Ok(Json(reclaimer.reclaim().await))
}
