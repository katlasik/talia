use std::{env, net::SocketAddr, path::PathBuf};

use anyhow::{Context, Result};
use sqlx::postgres::PgPoolOptions;
use talia_api::{AppState, app, config::Config, sync_services};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let cfg = Config::from_env()?;
    if cfg.smtp.is_none() {
        tracing::warn!("SMTP_URL is not set: e-mails will be skipped");
    }
    if cfg.sms.is_none() {
        tracing::warn!("SMSAPI_TOKEN is not set: text messages will be skipped");
    }
    if cfg.practice_email.is_none() {
        tracing::warn!("PRACTICE_EMAIL is not set: the practice will not be notified and the contact form is off");
    }

    let pool = PgPoolOptions::new()
        .max_connections(10)
        .connect(&env::var("DATABASE_URL").context("DATABASE_URL is required")?)
        .await
        .context("connecting to Postgres")?;
    sqlx::migrate!().run(&pool).await?;
    sync_services(&pool, &cfg).await?;

    let state = AppState::new(pool.clone(), cfg)?;
    let notifier = state.notifier.clone();
    tokio::spawn(async move { notifier.run(pool).await });

    let web_dir = PathBuf::from(env::var("WEB_DIR").unwrap_or_else(|_| "../web/dist".into()));
    let address = env::var("LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&address).await.with_context(|| format!("listening on {address}"))?;
    tracing::info!("listening on http://{address}");
    axum::serve(listener, app(state, &web_dir).into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

async fn shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate()).expect("signal handler");
    tokio::select! {
        _ = terminate.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}
