//! Small in-memory rate limiter. Enough for a single instance of the API.

use std::{
    collections::HashMap,
    convert::Infallible,
    net::SocketAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{StatusCode, request::Parts},
};

use crate::{
    AppState,
    error::{ApiError, ApiResult},
};

const WINDOW: Duration = Duration::from_secs(15 * 60);

/// (action, client) -> start of the window and attempts in it.
type Hits = HashMap<(&'static str, String), (Instant, u32)>;

#[derive(Default)]
pub struct Limiter(Mutex<Hits>);

impl Limiter {
    pub fn check(&self, action: &'static str, who: &str, max: u32) -> ApiResult<()> {
        let mut hits = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if hits.len() > 10_000 {
            hits.retain(|_, (since, _)| since.elapsed() < WINDOW);
        }
        let entry = hits.entry((action, who.to_owned())).or_insert((Instant::now(), 0));
        if entry.0.elapsed() >= WINDOW {
            *entry = (Instant::now(), 0);
        }
        entry.1 += 1;
        if entry.1 > max {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "Zbyt wiele prób. Odczekaj kwadrans i spróbuj ponownie.",
            ));
        }
        Ok(())
    }
}

pub struct ClientIp(pub String);

impl FromRequestParts<AppState> for ClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Infallible> {
        // The last entry is the one our own proxy added; earlier ones can be forged.
        let forwarded = state.cfg.trust_proxy.then(|| {
            let value = parts.headers.get_all("x-forwarded-for").iter().next_back()?.to_str().ok()?;
            Some(value.rsplit(',').next()?.trim().to_owned())
        });
        let ip = forwarded
            .flatten()
            .or_else(|| parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|info| info.0.ip().to_string()));
        Ok(Self(ip.unwrap_or_else(|| "unknown".into())))
    }
}
