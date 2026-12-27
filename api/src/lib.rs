pub mod admin;
pub mod bookings;
pub mod config;
pub mod error;
pub mod holidays;
pub mod limit;
pub mod notify;
pub mod slots;
pub mod store;

use std::{path::Path, sync::Arc};

use anyhow::Result;
use axum::{
    Router,
    http::{HeaderValue, StatusCode, header},
    routing::{delete, get, post},
};
use sqlx::PgPool;
use tower_http::{
    limit::RequestBodyLimitLayer,
    services::{ServeDir, ServeFile},
    set_header::SetResponseHeaderLayer,
};

use crate::{config::Config, limit::Limiter, notify::Notifier};

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub cfg: Arc<Config>,
    pub notifier: Arc<Notifier>,
    pub limiter: Arc<Limiter>,
}

impl AppState {
    pub fn new(pool: PgPool, cfg: Config) -> Result<Self> {
        let cfg = Arc::new(cfg);
        Ok(Self { pool, notifier: Arc::new(Notifier::new(cfg.clone())?), cfg, limiter: Arc::default() })
    }
}

/// Copies the price list from content/services.json; services missing there are switched off.
pub async fn sync_services(pool: &PgPool, cfg: &Config) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE services SET active = FALSE").execute(&mut *tx).await?;
    for s in &cfg.services {
        sqlx::query(
            "INSERT INTO services (slug, name, duration_min, price_pln, onsite, online) VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (slug) DO UPDATE SET name = $2, duration_min = $3, price_pln = $4, onsite = $5, online = $6,
                                              active = TRUE",
        )
        .bind(&s.slug)
        .bind(&s.name)
        .bind(s.duration_min)
        .bind(s.price_pln)
        .bind(s.onsite)
        .bind(s.online)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub fn api(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(|| async { "ok" }))
        .route("/api/availability", get(bookings::availability))
        .route("/api/bookings", post(bookings::create))
        .route("/api/visits/{token}", get(bookings::visit))
        .route("/api/visits/{token}/cancel", post(bookings::cancel))
        .route("/api/visits/{token}/reschedule", post(bookings::reschedule))
        .route("/api/visits/{token}/wizyta.ics", get(bookings::calendar_file))
        .route("/api/contact", post(bookings::contact))
        .route("/api/admin/login", post(admin::login))
        .route("/api/admin/logout", post(admin::logout))
        .route("/api/admin/bookings", get(admin::list_bookings).post(admin::create))
        .route("/api/admin/bookings/{id}/cancel", post(admin::cancel))
        .route("/api/admin/bookings/{id}/reschedule", post(admin::reschedule))
        .route("/api/admin/hours", get(admin::get_hours).put(admin::put_hours))
        .route("/api/admin/time-off", get(admin::list_time_off).post(admin::add_time_off))
        .route("/api/admin/time-off/{id}", delete(admin::delete_time_off))
        .route("/api/{*rest}", get(|| async { StatusCode::NOT_FOUND }))
        .layer(SetResponseHeaderLayer::overriding(header::CACHE_CONTROL, HeaderValue::from_static("no-store")))
        .layer(RequestBodyLimitLayer::new(32 * 1024))
        .with_state(state)
}

/// API plus the built website, with security headers on everything.
pub fn app(state: AppState, web_dir: &Path) -> Router {
    let site = ServeDir::new(web_dir).not_found_service(ServeFile::new(web_dir.join("404.html")));
    let fixed = |name, value| SetResponseHeaderLayer::overriding(name, HeaderValue::from_static(value));
    api(state)
        .fallback_service(site)
        .layer(fixed(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; object-src 'none'; \
             base-uri 'self'; form-action 'self'; frame-ancestors 'none'",
        ))
        .layer(fixed(header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .layer(fixed(header::REFERRER_POLICY, "strict-origin-when-cross-origin"))
}
