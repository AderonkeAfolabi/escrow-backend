//! Webhook subscription management for authenticated maintainers.

use crate::{
    error::{ApiError, ApiResult},
    extract::ApiJson,
    session::require_user,
    state::AppState,
};
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    routing::{delete as delete_handler, get as get_handler, post},
    Json, Router,
};
use escrow_db::webhooks::subscriptions::{self, WebhookSubscription};
use escrow_engine::webhook_guard;
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionView {
    pub id: String,
    pub url: String,
    pub events: Vec<String>,
    pub enabled: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl From<WebhookSubscription> for SubscriptionView {
    fn from(s: WebhookSubscription) -> Self {
        SubscriptionView {
            id: s.id,
            url: s.url,
            events: s.events,
            enabled: s.enabled,
            created_at: s.created_at,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionWithSecret {
    #[serde(flatten)]
    subscription: SubscriptionView,
    secret: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSubscriptionRequest {
    pub url: String,
    pub events: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSubscriptionRequest {
    pub events: Option<Vec<String>>,
    pub enabled: Option<bool>,
}

pub async fn create(
    State(s): State<AppState>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<CreateSubscriptionRequest>,
) -> ApiResult<Json<SubscriptionWithSecret>> {
    let user = require_user(&s, &headers, true).await?;

    webhook_guard::check_url(&req.url).map_err(|e| ApiError::bad_request(&e))?;

    if req.events.is_empty() {
        return Err(ApiError::bad_request("at least one event is required"));
    }

    let id = format!("sub_{}", escrow_core::security::random_hex::<16>());
    let secret = escrow_core::security::random_hex::<32>();

    let event_strs: Vec<&str> = req.events.iter().map(|e| e.as_str()).collect();
    let subscription = subscriptions::create(
        &s.db.pool,
        &id,
        &req.url,
        &secret,
        &event_strs,
        user.user.github_id,
    )
    .await
    .map_err(|_| ApiError::internal())?;

    Ok(Json(SubscriptionWithSecret {
        subscription: subscription.into(),
        secret,
    }))
}

pub async fn list(
    State(s): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<SubscriptionView>>> {
    let user = require_user(&s, &headers, false).await?;

    let subs = subscriptions::list_by_user(&s.db.pool, user.user.github_id)
        .await
        .map_err(|_| ApiError::internal())?;

    Ok(Json(subs.into_iter().map(|s| s.into()).collect()))
}

pub async fn get_subscription(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<SubscriptionView>> {
    let user = require_user(&s, &headers, false).await?;

    let sub = subscriptions::get(&s.db.pool, &id)
        .await
        .map_err(|_| ApiError::internal())?
        .ok_or_else(|| ApiError::not_found("subscription"))?;

    if sub.created_by != Some(user.user.github_id) {
        return Err(ApiError::forbidden("forbidden", "cannot access another user's subscription"));
    }

    Ok(Json(sub.into()))
}

pub async fn update(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    ApiJson(req): ApiJson<UpdateSubscriptionRequest>,
) -> ApiResult<Json<SubscriptionView>> {
    let user = require_user(&s, &headers, true).await?;

    let sub = subscriptions::get(&s.db.pool, &id)
        .await
        .map_err(|_| ApiError::internal())?
        .ok_or_else(|| ApiError::not_found("subscription"))?;

    if sub.created_by != Some(user.user.github_id) {
        return Err(ApiError::forbidden("forbidden", "cannot modify another user's subscription"));
    }

    if let Some(events) = req.events {
        if events.is_empty() {
            return Err(ApiError::bad_request("at least one event is required"));
        }
        let event_strs: Vec<&str> = events.iter().map(|e| e.as_str()).collect();
        subscriptions::update_events(&s.db.pool, &id, &event_strs, user.user.github_id)
            .await
            .map_err(|_| ApiError::internal())?;
    }

    if let Some(enabled) = req.enabled {
        subscriptions::toggle_enabled(&s.db.pool, &id, user.user.github_id, enabled)
            .await
            .map_err(|_| ApiError::internal())?;
    }

    let updated = subscriptions::get(&s.db.pool, &id)
        .await
        .map_err(|_| ApiError::internal())?
        .ok_or_else(|| ApiError::internal())?;

    Ok(Json(updated.into()))
}

pub async fn delete_subscription(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<()> {
    let user = require_user(&s, &headers, true).await?;

    let deleted = subscriptions::delete(&s.db.pool, &id, user.user.github_id)
        .await
        .map_err(|_| ApiError::internal())?;

    if !deleted {
        return Err(ApiError::not_found("subscription"));
    }

    Ok(())
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", post(create))
        .route("/", get_handler(list))
        .route("/:id", get_handler(get_subscription))
        .route("/:id", post(update))
        .route("/:id", delete_handler(delete_subscription))
}
