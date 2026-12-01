//! `GET /reports/v1/sign-in`.

use std::sync::Arc;

use axum::Extension;
use toolkit::api::canonical_prelude::Json;

use super::dto::SignInDto;
use crate::config::SignInSettings;

/// Answers 200 with the settings the page signs users in with. The route is
/// anonymous: the page reads it before any user signed in.
pub async fn get_sign_in(Extension(settings): Extension<Arc<SignInSettings>>) -> Json<SignInDto> {
    Json(SignInDto::from(settings.as_ref()))
}
