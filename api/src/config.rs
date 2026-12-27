use std::{env, str::FromStr};

use anyhow::{Context, Result, ensure};
use chrono::Duration;
use chrono_tz::Tz;
use serde::Deserialize;

/// Practice details shared with the frontend, so both always say the same thing.
#[derive(Debug, Clone, Deserialize)]
pub struct Site {
    pub practice: String,
    pub city: String,
    pub street: String,
    pub postcode: String,
    pub phone: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Service {
    pub slug: String,
    pub name: String,
    pub duration_min: i32,
    pub price_pln: i32,
    pub onsite: bool,
    pub online: bool,
}

#[derive(Clone)]
pub struct Smtp {
    pub url: String,
    pub from: String,
}

#[derive(Clone)]
pub struct Sms {
    pub url: String,
    pub token: String,
    pub sender: Option<String>,
}

#[derive(Clone)]
pub struct Config {
    pub site: Site,
    pub services: Vec<Service>,
    pub public_url: String,
    pub tz: Tz,
    pub buffer: Duration,
    pub min_notice: Duration,
    /// Clients can move or cancel online until this long before the visit.
    pub change_limit: Duration,
    pub horizon_days: i64,
    pub meeting_base_url: String,
    pub admin_password: String,
    pub practice_email: Option<String>,
    pub smtp: Option<Smtp>,
    pub sms: Option<Sms>,
    pub trust_proxy: bool,
    /// Secret of the scheduler that calls /api/internal/send-due. Without it the API sends messages by itself.
    pub worker_token: Option<String>,
}

fn opt(name: &str) -> Option<String> {
    env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn parsed<T: FromStr>(name: &str, default: T) -> Result<T>
where
    T::Err: std::fmt::Display,
{
    match opt(name) {
        Some(value) => value.parse().map_err(|e| anyhow::anyhow!("{name}: {e}")),
        None => Ok(default),
    }
}

impl Config {
    pub fn content() -> Result<(Site, Vec<Service>)> {
        Ok((
            serde_json::from_str(include_str!("../../content/site.json")).context("content/site.json")?,
            serde_json::from_str(include_str!("../../content/services.json")).context("content/services.json")?,
        ))
    }

    pub fn from_env() -> Result<Self> {
        let (site, services) = Self::content()?;
        let admin_password = opt("ADMIN_PASSWORD").context("ADMIN_PASSWORD is required")?;
        ensure!(admin_password.chars().count() >= 12, "ADMIN_PASSWORD must have at least 12 characters");

        let worker_token = opt("WORKER_TOKEN");
        ensure!(
            worker_token.as_ref().is_none_or(|t| t.chars().count() >= 32),
            "WORKER_TOKEN must have at least 32 characters"
        );

        let smtp = match opt("SMTP_URL") {
            Some(url) => Some(Smtp { url, from: opt("MAIL_FROM").context("MAIL_FROM is required with SMTP_URL")? }),
            None => None,
        };
        let sms = opt("SMSAPI_TOKEN").map(|token| Sms {
            url: opt("SMSAPI_URL").unwrap_or_else(|| "https://api.smsapi.pl/sms.do".into()),
            token,
            sender: opt("SMSAPI_SENDER"),
        });

        Ok(Self {
            site,
            services,
            public_url: opt("PUBLIC_URL")
                .unwrap_or_else(|| "http://localhost:8080".into())
                .trim_end_matches('/')
                .to_owned(),
            tz: chrono_tz::Europe::Warsaw,
            buffer: Duration::minutes(parsed("BUFFER_MINUTES", 10)?),
            min_notice: Duration::hours(parsed("MIN_NOTICE_HOURS", 12)?),
            change_limit: Duration::hours(parsed("CHANGE_LIMIT_HOURS", 24)?),
            horizon_days: parsed("HORIZON_DAYS", 60)?,
            meeting_base_url: opt("MEETING_BASE_URL").unwrap_or_else(|| "https://meet.jit.si/".into()),
            admin_password,
            practice_email: opt("PRACTICE_EMAIL"),
            smtp,
            sms,
            trust_proxy: parsed("TRUST_PROXY", false)?,
            worker_token,
        })
    }
}
