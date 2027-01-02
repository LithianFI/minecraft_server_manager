//! Dashboard API for cloud backups.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::Json,
};

use crate::api::{ApiResult, NewServerQuery, err, run_to_completion};
use crate::cloud::{self, CloudGroup, Status};
use crate::restore_new::{self, NewServer};
use crate::state::AppState;

type SharedState = State<Arc<AppState>>;

fn refuse(message: String) -> (StatusCode, Json<crate::api::ApiError>) {
    err(StatusCode::BAD_REQUEST, message)
}

pub async fn status(State(state): SharedState) -> Json<Status> {
    Json(cloud::status(&state).await)
}

pub async fn login(State(state): SharedState) -> ApiResult<StatusCode> {
    cloud::start_login(&state).await.map(|_| StatusCode::NO_CONTENT).map_err(refuse)
}

pub async fn cancel_login(State(state): SharedState) -> StatusCode {
    cloud::cancel_login(&state).await;
    StatusCode::NO_CONTENT
}

pub async fn logout(State(state): SharedState) -> ApiResult<StatusCode> {
    run_to_completion(async move { cloud::logout(&state).await }).await.map(|_| StatusCode::NO_CONTENT).map_err(refuse)
}

pub async fn list_backups(State(state): SharedState) -> ApiResult<Json<Vec<CloudGroup>>> {
    cloud::list_remote(&state).await.map(Json).map_err(refuse)
}

pub async fn upload_backup(State(state): SharedState, Path((id, filename)): Path<(String, String)>) -> ApiResult<StatusCode> {
    cloud::request_upload(&state, &id, &filename).await.map(|_| StatusCode::ACCEPTED).map_err(refuse)
}

pub async fn create_backup(State(state): SharedState, Path(id): Path<String>) -> ApiResult<StatusCode> {
    cloud::start_backup(&state, id).await.map(|_| StatusCode::ACCEPTED).map_err(refuse)
}

pub async fn new_server(
    State(state): SharedState,
    Path((id, filename)): Path<(String, String)>,
    Json(req): Json<NewServerQuery>,
) -> ApiResult<Json<NewServer>> {
    restore_new::check_name(&state, &req.display_name).await.map_err(refuse)?;
    run_to_completion(async move {
        let archive = cloud::download(&state, &id, &filename).await?;
        restore_new::create(&state, archive.path(), &req.display_name).await
    })
    .await
    .map(Json)
    .map_err(refuse)
}
