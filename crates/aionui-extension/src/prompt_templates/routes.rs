#![allow(clippy::disallowed_types, reason = "This module is the HTTP boundary.")]

use super::{service::PromptError, state::PromptTemplateRouterState};
use aionui_api_types::{ApiResponse, prompt_templates::*};
use aionui_auth::CurrentUser;
use aionui_common::ApiError;
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::StatusCode,
    routing::{delete, get, post},
};

fn error(value: PromptError) -> ApiError {
    ApiError::coded(
        StatusCode::from_u16(value.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        value.code,
        value.code,
        value.details,
    )
}
fn body<T>(value: std::result::Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    value.map(|Json(value)| value).map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::coded(
                StatusCode::PAYLOAD_TOO_LARGE,
                "REQUEST_TOO_LARGE",
                "Request too large",
                None,
            )
        } else {
            ApiError::coded(
                StatusCode::BAD_REQUEST,
                "INVALID_PROMPT_TEMPLATE",
                "Invalid prompt request",
                None,
            )
        }
    })
}
pub fn prompt_template_routes(state: PromptTemplateRouterState) -> Router {
    Router::new()
        .route("/api/prompt-templates/public", get(public))
        .route("/api/prompt-templates/sync", post(sync))
        .route(
            "/api/prompt-templates/personal",
            get(list_personal).post(create_personal),
        )
        .route(
            "/api/prompt-templates/personal/{id}",
            get(get_personal).put(update_personal).delete(delete_personal),
        )
        .route("/api/prompt-templates/favorites", get(favorites).post(add_favorite))
        .route("/api/prompt-templates/favorites/{id}", delete(delete_favorite))
        .layer(DefaultBodyLimit::max(524_288))
        .with_state(state)
}
async fn public(
    State(state): State<PromptTemplateRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<PromptPublicState>>, ApiError> {
    Ok(Json(ApiResponse::ok(
        state.service.public(&user.id).await.map_err(error)?,
    )))
}
async fn sync(
    State(state): State<PromptTemplateRouterState>,
    Extension(user): Extension<CurrentUser>,
    request: Result<Json<PromptSyncRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<PromptPublicState>>, ApiError> {
    body(request)?;
    Ok(Json(ApiResponse::ok(
        state.service.sync(&user.id, false).await.map_err(error)?,
    )))
}
async fn list_personal(
    State(state): State<PromptTemplateRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<PromptPersonalList>>, ApiError> {
    Ok(Json(ApiResponse::ok(PromptPersonalList {
        templates: state.service.list_personal(&user.id).await.map_err(error)?,
    })))
}
async fn get_personal(
    State(state): State<PromptTemplateRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<PromptPersonalResponse>>, ApiError> {
    Ok(Json(ApiResponse::ok(PromptPersonalResponse {
        template: state.service.get_personal(&user.id, &id).await.map_err(error)?,
    })))
}
async fn create_personal(
    State(state): State<PromptTemplateRouterState>,
    Extension(user): Extension<CurrentUser>,
    request: Result<Json<PromptPersonalCreate>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<PromptPersonalResponse>>), ApiError> {
    let template = state
        .service
        .write_personal(&user.id, None, body(request)?.into())
        .await
        .map_err(error)?;
    Ok((
        StatusCode::CREATED,
        Json(ApiResponse::ok(PromptPersonalResponse { template })),
    ))
}
async fn update_personal(
    State(state): State<PromptTemplateRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    request: Result<Json<PromptPersonalUpdate>, JsonRejection>,
) -> Result<Json<ApiResponse<PromptPersonalResponse>>, ApiError> {
    let template = state
        .service
        .write_personal(&user.id, Some(&id), body(request)?.into())
        .await
        .map_err(error)?;
    Ok(Json(ApiResponse::ok(PromptPersonalResponse { template })))
}
async fn delete_personal(
    State(state): State<PromptTemplateRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    request: Result<Json<PromptRevisionRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    state
        .service
        .delete_personal(&user.id, &id, body(request)?.expected_revision)
        .await
        .map_err(error)?;
    Ok(Json(ApiResponse::success()))
}
async fn favorites(
    State(state): State<PromptTemplateRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<PromptFavoritesList>>, ApiError> {
    Ok(Json(ApiResponse::ok(PromptFavoritesList {
        favorites: state.service.favorites(&user.id).await.map_err(error)?,
    })))
}
async fn add_favorite(
    State(state): State<PromptTemplateRouterState>,
    Extension(user): Extension<CurrentUser>,
    request: Result<Json<PromptFavoriteRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<PromptFavoriteResponse>>, ApiError> {
    let favorite = state
        .service
        .add_favorite(&user.id, &body(request)?.template_id)
        .await
        .map_err(error)?;
    Ok(Json(ApiResponse::ok(PromptFavoriteResponse { favorite })))
}
async fn delete_favorite(
    State(state): State<PromptTemplateRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    state.service.delete_favorite(&user.id, &id).await.map_err(error)?;
    Ok(Json(ApiResponse::success()))
}
