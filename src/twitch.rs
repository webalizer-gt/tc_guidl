//! Access to the official Twitch Helix API (users, clips, games).

use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use reqwest::StatusCode;
use reqwest::blocking::Client;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::config::ConfigStore;

const HELIX_BASE: &str = "https://api.twitch.tv/helix";
const TOKEN_URL: &str = "https://id.twitch.tv/oauth2/token";
const EXPIRY_FORMAT: &str = "%Y-%m-%d %H:%M:%S";
/// Number of parallel requests while searching clips.
const SEARCH_WORKERS: usize = 4;

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Clip {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub broadcaster_name: String,
    #[serde(default)]
    pub creator_name: String,
    #[serde(default)]
    pub game_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub view_count: u64,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub thumbnail_url: String,
    #[serde(default)]
    pub duration: f64,
}

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<T>,
    #[serde(default)]
    pagination: Pagination,
}

#[derive(Deserialize, Default)]
struct Pagination {
    cursor: Option<String>,
}

#[derive(Deserialize)]
struct Game {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: i64,
}

pub struct Twitch {
    pub http: Client,
    pub store: Arc<ConfigStore>,
    games: Mutex<HashMap<String, String>>,
    helix_base: String,
    token_url: String,
}

impl Twitch {
    pub fn new(store: Arc<ConfigStore>) -> Result<Self> {
        let http = Client::builder()
            .user_agent(concat!("tc_guidl/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            http,
            store,
            games: Mutex::new(HashMap::new()),
            helix_base: HELIX_BASE.into(),
            token_url: TOKEN_URL.into(),
        })
    }

    /// Requests a new app access token (client credentials flow) and stores it.
    pub fn renew_token(&self, client_id: &str, client_secret: &str) -> Result<DateTime<Local>> {
        if client_id.is_empty() || client_secret.is_empty() {
            bail!("Client-ID or Client-Secret not provided.");
        }
        let resp = self
            .http
            .post(&self.token_url)
            .form(&[
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("grant_type", "client_credentials"),
            ])
            .send()
            .context("Failed to reach Twitch")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            bail!("Failed to generate token ({status}): {body}");
        }
        let token: TokenResponse = resp.json().context("Invalid token response from Twitch")?;
        let expires_at = Local::now() + chrono::Duration::seconds(token.expires_in);

        self.store.update(|cfg| {
            cfg.auth.client_id = client_id.to_string();
            cfg.auth.client_secret = client_secret.to_string();
            cfg.auth.access_token = token.access_token;
            cfg.auth.expires_at = expires_at.format(EXPIRY_FORMAT).to_string();
        })?;
        Ok(expires_at)
    }

    /// Returns a valid access token, renewing it automatically when it is
    /// missing or about to expire.
    fn token(&self, force_renew: bool) -> Result<(String, String)> {
        let auth = self.store.get().auth;
        if auth.client_id.is_empty() {
            bail!("No Twitch Client-ID configured. Please open the settings.");
        }
        let expired = parse_expiry(&auth.expires_at)
            .is_none_or(|exp| exp <= Local::now() + chrono::Duration::minutes(5));
        if force_renew || auth.access_token.is_empty() || expired {
            self.renew_token(&auth.client_id, &auth.client_secret)?;
            let auth = self.store.get().auth;
            return Ok((auth.client_id, auth.access_token));
        }
        Ok((auth.client_id, auth.access_token))
    }

    fn get<T: DeserializeOwned>(&self, endpoint: &str, query: &[(&str, &str)]) -> Result<T> {
        let url = format!("{}/{endpoint}", self.helix_base);
        let mut force_renew = false;
        for attempt in 0..4 {
            let (client_id, token) = self.token(force_renew)?;
            let resp = self
                .http
                .get(&url)
                .header("Client-ID", client_id)
                .bearer_auth(token)
                .query(query)
                .timeout(Duration::from_secs(30))
                .send()
                .context("Request to Twitch failed")?;
            match resp.status() {
                s if s.is_success() => return resp.json().context("Invalid response from Twitch"),
                StatusCode::UNAUTHORIZED if !force_renew => force_renew = true,
                StatusCode::TOO_MANY_REQUESTS => std::thread::sleep(Duration::from_millis(1000 << attempt)),
                status => {
                    let body = resp.text().unwrap_or_default();
                    bail!("Twitch API error ({status}): {body}");
                }
            }
        }
        Err(anyhow!("Twitch API: too many retries"))
    }

    pub fn user(&self, login: &str) -> Result<Option<User>> {
        let page: Page<User> = self.get("users", &[("login", login)])?;
        Ok(page.data.into_iter().next())
    }

    /// Fetches all clips of a broadcaster between two local dates (both inclusive).
    ///
    /// Helix pagination is known to skip clips on long time ranges, so the range
    /// is split into single days which are fetched in parallel and deduplicated.
    pub fn clips(
        &self,
        broadcaster_id: &str,
        from: chrono::NaiveDate,
        to: chrono::NaiveDate,
        progress: &(dyn Fn(usize, usize) + Sync),
    ) -> Result<Vec<Clip>> {
        let days: Vec<_> = from.iter_days().take_while(|d| *d <= to).collect();
        let next = AtomicUsize::new(0);
        let done = AtomicUsize::new(0);
        let results: Mutex<Vec<Clip>> = Mutex::new(Vec::new());
        let error: Mutex<Option<anyhow::Error>> = Mutex::new(None);

        std::thread::scope(|scope| {
            for _ in 0..SEARCH_WORKERS.min(days.len()) {
                scope.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        if i >= days.len() || error.lock().unwrap().is_some() {
                            break;
                        }
                        let start = local_midnight(days[i]);
                        let end = local_midnight(days[i].succ_opt().unwrap_or(days[i]));
                        match self.clips_between(broadcaster_id, start, end) {
                            Ok(clips) => results.lock().unwrap().extend(clips),
                            Err(e) => {
                                error.lock().unwrap().get_or_insert(e);
                            }
                        }
                        progress(done.fetch_add(1, Ordering::SeqCst) + 1, days.len());
                    }
                });
            }
        });

        if let Some(e) = error.into_inner().unwrap() {
            return Err(e);
        }
        let mut seen = HashSet::new();
        let mut clips: Vec<Clip> = results
            .into_inner()
            .unwrap()
            .into_iter()
            .filter(|c| seen.insert(c.id.clone()))
            .collect();
        clips.sort_by_key(|c| c.created_at);
        Ok(clips)
    }

    fn clips_between(&self, broadcaster_id: &str, start: DateTime<Utc>, end: DateTime<Utc>) -> Result<Vec<Clip>> {
        let started_at = start.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let ended_at = end.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let mut clips = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut query = vec![
                ("broadcaster_id", broadcaster_id),
                ("first", "100"),
                ("started_at", started_at.as_str()),
                ("ended_at", ended_at.as_str()),
            ];
            if let Some(c) = &cursor {
                query.push(("after", c.as_str()));
            }
            let page: Page<Clip> = self.get("clips", &query)?;
            let empty = page.data.is_empty();
            clips.extend(page.data);
            match page.pagination.cursor {
                Some(c) if !c.is_empty() && !empty => cursor = Some(c),
                _ => break,
            }
        }
        Ok(clips)
    }

    /// Resolves game ids to names (100 per request, cached for the session).
    pub fn game_names(&self, ids: &[String]) -> Result<HashMap<String, String>> {
        let missing: Vec<&String> = {
            let cache = self.games.lock().unwrap();
            let unique: HashSet<&String> = ids.iter().filter(|id| !id.is_empty()).collect();
            unique.into_iter().filter(|id| !cache.contains_key(*id)).collect()
        };
        for chunk in missing.chunks(100) {
            let query: Vec<(&str, &str)> = chunk.iter().map(|id| ("id", id.as_str())).collect();
            let page: Page<Game> = self.get("games", &query)?;
            let mut cache = self.games.lock().unwrap();
            for game in page.data {
                cache.insert(game.id, game.name);
            }
        }
        Ok(self.games.lock().unwrap().clone())
    }
}

pub fn parse_expiry(s: &str) -> Option<DateTime<Local>> {
    let naive = NaiveDateTime::parse_from_str(s, EXPIRY_FORMAT).ok()?;
    Local.from_local_datetime(&naive).earliest()
}

fn local_midnight(day: chrono::NaiveDate) -> DateTime<Utc> {
    let naive = day.and_hms_opt(0, 0, 0).unwrap();
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&naive))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    /// Minimal fake of the Twitch token and Helix endpoints.
    /// Helix only accepts `Bearer fresh`; the token endpoint hands out `fresh`.
    fn fake_twitch() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let renewals = Arc::new(AtomicUsize::new(0));
        let counter = renewals.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                let (mut auth, mut length) = (String::new(), 0usize);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let lower = line.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("authorization:") {
                        auth = v.trim().to_string();
                    }
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                std::io::Read::read_exact(&mut reader, &mut body).unwrap();

                let (status, json) = if request_line.starts_with("POST /token") {
                    counter.fetch_add(1, Ordering::SeqCst);
                    ("200 OK", r#"{"access_token":"fresh","expires_in":5000000,"token_type":"bearer"}"#)
                } else if auth == "bearer fresh" {
                    ("200 OK", r#"{"data":[{"id":"42","login":"streamer","display_name":"Streamer"}]}"#)
                } else {
                    ("401 Unauthorized", r#"{"error":"Unauthorized","status":401,"message":"Invalid OAuth token"}"#)
                };
                let mut stream = stream;
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
            }
        });
        (base, renewals)
    }

    fn twitch_with(token: &str, expires_at: &str) -> (Twitch, Arc<AtomicUsize>, PathBuf) {
        let (base, renewals) = fake_twitch();
        let path = std::env::temp_dir().join(format!("tc_guidl_token_test_{}_{token}.json", std::process::id()));
        let mut cfg = Config::default();
        cfg.auth.client_id = "id".into();
        cfg.auth.client_secret = "secret".into();
        cfg.auth.access_token = token.into();
        cfg.auth.expires_at = expires_at.into();
        let mut twitch = Twitch::new(Arc::new(ConfigStore::new(path.clone(), cfg))).unwrap();
        twitch.helix_base = base.clone();
        twitch.token_url = format!("{base}/token");
        (twitch, renewals, path)
    }

    #[test]
    fn expired_token_is_renewed_before_the_request() {
        let (twitch, renewals, path) = twitch_with("old", "2020-01-01 00:00:00");
        let user = twitch.user("streamer").unwrap().unwrap();
        assert_eq!(user.id, "42");
        assert_eq!(renewals.load(Ordering::SeqCst), 1);
        let saved = twitch.store.get().auth;
        assert_eq!(saved.access_token, "fresh");
        assert!(parse_expiry(&saved.expires_at).unwrap() > Local::now());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn revoked_token_is_renewed_after_401() {
        // Not expired according to the config, but Twitch rejects it.
        let (twitch, renewals, path) = twitch_with("revoked", "2099-01-01 00:00:00");
        let user = twitch.user("streamer").unwrap().unwrap();
        assert_eq!(user.id, "42");
        assert_eq!(renewals.load(Ordering::SeqCst), 1);
        assert_eq!(twitch.store.get().auth.access_token, "fresh");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn valid_token_is_not_renewed() {
        let (twitch, renewals, path) = twitch_with("fresh", "2099-01-01 00:00:00");
        twitch.user("streamer").unwrap().unwrap();
        assert_eq!(renewals.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_file(path);
    }
}
