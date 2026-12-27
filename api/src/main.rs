use std::{env, net::SocketAddr, path::PathBuf};

use anyhow::{Context, Result};
use talia_api::{AppState, app, config::Config, store::Store};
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

    let project = env::var("GCP_PROJECT_ID").context("GCP_PROJECT_ID is required")?;
    let store = Store::connect(&project).await.context("connecting to Firestore")?;

    let state = AppState::new(store.clone(), cfg)?;
    // On Cloud Run nothing runs between requests, so Cloud Scheduler asks for messages to be sent instead.
    if state.cfg.worker_token.is_none() {
        let notifier = state.notifier.clone();
        tokio::spawn(async move { notifier.run(store).await });
    }

    // Unset in development and on Cloud Run, where Astro and Firebase Hosting serve the site.
    let web_dir = env::var_os("WEB_DIR").map(PathBuf::from);
    let address = env::var("LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&address).await.with_context(|| format!("listening on {address}"))?;
    tracing::info!("listening on http://{address}");
    axum::serve(listener, app(state, web_dir.as_deref()).into_make_service_with_connect_info::<SocketAddr>())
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
