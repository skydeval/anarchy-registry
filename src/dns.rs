//! DNS records for handles with dots in them.
//!
//! A name like `one.of.the` can't be served over https: the free Cloudflare
//! certificate covers one level only. Bluesky accepts a TXT record instead,
//! so this module keeps one for each dotted handle. Single-level names never
//! need a record.
//!
//! The `handles` table says what should exist and `dns_records` says what
//! this service has made. One worker ([`Dns::run_forever`]) closes the gap, so
//! the rest of the code only changes handles and calls [`Dns::nudge`].
//!
//! The zone also holds records people made by hand. Those are never changed
//! or removed: a record is only deleted by its id, and only if a look at it
//! just before shows exactly what this service wrote.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::sync::{Mutex, Notify, OnceCell};
use tokio::time::Instant;

pub const CLOUDFLARE_API: &str = "https://api.cloudflare.com/client/v4";
/// Most dotted handles the site will hold. A free zone fits 200 records.
pub const MAX_DOTTED: i64 = 100;
const COMMENT: &str = concat!("managed by ", env!("CARGO_PKG_NAME"));
const PAGE: usize = 500;
/// Changes made per pass, so one pass can't use up the API allowance.
const PER_PASS: i64 = 5;

/// Waiting times. Tests shorten them.
#[derive(Clone, Copy)]
pub struct Pace {
    /// Least time between two passes.
    pub gap: Duration,
    /// How long to leave Cloudflare alone after it fails.
    pub quiet: Duration,
    /// How long a zone listing may be reused when checking a name.
    pub listing: Duration,
    /// How long to wait before retrying what is left over.
    pub retry: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            gap: Duration::from_secs(5),
            quiet: Duration::from_secs(60),
            listing: Duration::from_secs(60),
            retry: Duration::from_secs(60),
        }
    }
}

/// Why a name can't be claimed as far as DNS is concerned.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It, or a name it sits under, has a record this service didn't make.
    InUse,
    /// Its last holder's record is still being removed.
    BeingReleased,
    /// Dotted names are switched off, or all given out.
    NoDotted,
    /// Cloudflare isn't answering, so the name can't be checked.
    Busy,
}

#[derive(Debug)]
enum Failure {
    /// Cloudflare refused this one request.
    Refused(String),
    /// Cloudflare is unreachable, limiting us, or rejecting the token.
    Down(String),
    Db(sqlx::Error),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Refused(why) | Failure::Down(why) => f.write_str(why),
            Failure::Db(e) => write!(f, "database: {e}"),
        }
    }
}

impl From<sqlx::Error> for Failure {
    fn from(e: sqlx::Error) -> Self {
        Failure::Db(e)
    }
}

#[derive(Clone, Deserialize)]
struct Record {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    name: String,
    #[serde(default)]
    content: String,
    comment: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Row {
    name: String,
    did: String,
    record_id: Option<String>,
}

/// Cheap to clone. Without a token it does nothing and refuses dotted names.
#[derive(Clone)]
pub struct Dns(Option<Arc<Inner>>);

struct Inner {
    pool: SqlitePool,
    http: reqwest::Client,
    api: String,
    token: String,
    base_domain: String,
    pace: Pace,
    zone: OnceCell<String>,
    nudge: Notify,
    by_hand: Mutex<ByHand>,
    quiet_until: StdMutex<Option<Instant>>,
}

/// Names with hand-made records. The last good answer is kept, so the names
/// stay refused while Cloudflare can't be reached.
#[derive(Default)]
struct ByHand {
    names: Option<HashSet<String>>,
    fresh_until: Option<Instant>,
}

pub fn is_dotted(name: &str) -> bool {
    name.contains('.')
}

/// The names this one sits under: `one.of.the` gives `of.the`, then `the`.
pub fn parents(name: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(name.split_once('.').map(|(_, rest)| rest), |n| {
        n.split_once('.').map(|(_, rest)| rest)
    })
}

impl Dns {
    pub fn off() -> Self {
        Self(None)
    }

    pub fn new(
        pool: SqlitePool,
        base_domain: &str,
        token: &str,
        api: &str,
        pace: Pace,
    ) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            // The token must never follow a redirect to another host.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self(Some(Arc::new(Inner {
            pool,
            http,
            api: api.to_string(),
            token: token.to_string(),
            base_domain: base_domain.to_string(),
            pace,
            zone: OnceCell::new(),
            nudge: Notify::new(),
            by_hand: Mutex::new(ByHand::default()),
            quiet_until: StdMutex::new(None),
        }))))
    }

    /// Can `did` have `name`? A single-level name is allowed when Cloudflare
    /// can't be asked, because it works without a record.
    pub async fn check(&self, name: &str, did: &str) -> Result<Result<(), Refusal>, sqlx::Error> {
        let Some(inner) = &self.0 else {
            return Ok(if is_dotted(name) {
                Err(Refusal::NoDotted)
            } else {
                Ok(())
            });
        };
        if is_dotted(name) {
            let old: Option<(String,)> =
                sqlx::query_as("SELECT did FROM dns_records WHERE name = ?1")
                    .bind(name)
                    .fetch_optional(&inner.pool)
                    .await?;
            if old.is_some_and(|(owner,)| owner != did) {
                return Ok(Err(Refusal::BeingReleased));
            }
            let (dotted,): (i64,) =
                sqlx::query_as("SELECT COUNT(*) FROM handles WHERE instr(sub, '.') > 0")
                    .fetch_one(&inner.pool)
                    .await?;
            if dotted >= MAX_DOTTED {
                return Ok(Err(Refusal::NoDotted));
            }
        }
        // A single-level name doesn't depend on the answer, so it won't wait long.
        let limit = Duration::from_secs(if is_dotted(name) { 12 } else { 3 });
        let answer = tokio::time::timeout(limit, inner.made_by_hand(name))
            .await
            .unwrap_or_else(|_| Err(Failure::Down("too slow".into())));
        match answer {
            Ok(false) => Ok(Ok(())),
            Ok(true) => Ok(Err(Refusal::InUse)),
            Err(Failure::Db(e)) => Err(e),
            Err(_) if is_dotted(name) => Ok(Err(Refusal::Busy)),
            Err(_) => Ok(Ok(())),
        }
    }

    /// Handles changed: have the worker look now.
    pub fn nudge(&self) {
        if let Some(inner) = &self.0 {
            inner.nudge.notify_one();
        }
    }

    /// Is the record for this dotted handle in place?
    pub async fn is_ready(&self, name: &str) -> Result<bool, sqlx::Error> {
        let Some(inner) = &self.0 else {
            return Ok(false);
        };
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT 1 FROM dns_records r JOIN handles h ON h.sub = r.name AND h.did = r.did \
             WHERE r.name = ?1 AND r.record_id IS NOT NULL",
        )
        .bind(name)
        .fetch_optional(&inner.pool)
        .await?;
        Ok(row.is_some())
    }

    /// The one worker. Looks when nudged and retries what is left over,
    /// slowing down while nothing changes. Once at start and once a day it
    /// also checks that the records it made are still there. Otherwise it
    /// asks Cloudflare nothing when there is nothing to do.
    pub async fn run_forever(self) {
        let Some(inner) = self.0 else { return };
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        let slowest = inner.pace.retry * 10;
        let mut delay = inner.pace.retry;
        let mut audit_due = Instant::now();
        loop {
            let before = inner.waiting().await.unwrap_or(0);
            let audit = Instant::now() >= audit_due;
            if before > 0 || audit {
                match inner.work().await {
                    Ok(()) if audit => audit_due = Instant::now() + DAY,
                    Ok(()) => {}
                    Err(e) => tracing::warn!(error = %e, "dns: will try again later"),
                }
                inner.by_hand.lock().await.fresh_until = None;
                tokio::time::sleep(inner.pace.gap).await;
            }
            let after = inner.waiting().await.unwrap_or(0);
            if after > 0 && after < before {
                continue;
            }
            tokio::select! {
                () = inner.nudge.notified() => delay = inner.pace.retry,
                () = tokio::time::sleep(delay) => {
                    delay = if after == 0 { inner.pace.retry } else { (delay * 2).min(slowest) };
                }
            }
        }
    }
}

const TO_REMOVE: &str = "SELECT r.name, r.did, r.record_id FROM dns_records r \
     LEFT JOIN handles h ON h.sub = r.name AND h.did = r.did \
     WHERE h.sub IS NULL";
/// Malformed names can only come from an import; they never reach DNS.
const TO_ADD: &str = "SELECT h.sub AS name, h.did, r.record_id FROM handles h \
     LEFT JOIN dns_records r ON r.name = h.sub \
     WHERE instr(h.sub, '.') > 0 \
     AND h.sub NOT GLOB '*[^a-z0-9.-]*' AND '.' || h.sub || '.' NOT LIKE '%..%' \
     AND ((r.name IS NULL AND (SELECT COUNT(*) FROM dns_records) < 100) \
          OR (r.did = h.did AND r.record_id IS NULL))";

impl Inner {
    async fn waiting(&self) -> Result<i64, sqlx::Error> {
        let sql = format!(
            "SELECT (SELECT COUNT(*) FROM ({TO_REMOVE})) + (SELECT COUNT(*) FROM ({TO_ADD}))"
        );
        let (n,): (i64,) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .fetch_one(&self.pool)
            .await?;
        Ok(n)
    }

    async fn some(&self, sql: &str) -> Result<Vec<Row>, sqlx::Error> {
        // Random order, so one name that keeps failing can't hold up the rest.
        let sql = format!("{sql} ORDER BY random() LIMIT {PER_PASS}");
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .fetch_all(&self.pool)
            .await
    }

    async fn work(&self) -> Result<(), Failure> {
        let zone = self.list().await?;
        self.audit(&zone).await?;

        for row in self.some(TO_REMOVE).await? {
            let id = row.record_id.clone().or_else(|| {
                let mine = zone.iter().find(|r| self.is_ours(r, &row.name, &row.did));
                mine.map(|r| r.id.clone())
            });
            if let Some(id) = id {
                // Look again right before removing: it may have been edited.
                match self.get(&id).await? {
                    Some(r) if self.is_ours(&r, &row.name, &row.did) => {
                        match self.delete(&id).await {
                            Ok(()) => tracing::info!(name = row.name, "dns: record removed"),
                            Err(Failure::Refused(why)) => {
                                tracing::warn!(name = row.name, why, "dns: record not removed");
                                continue;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    Some(_) => tracing::warn!(name = row.name, "dns: edited by hand, left alone"),
                    None => {}
                }
            }
            sqlx::query("DELETE FROM dns_records WHERE name = ?1 AND did = ?2")
                .bind(&row.name)
                .bind(&row.did)
                .execute(&self.pool)
                .await?;
        }

        for row in self.some(TO_ADD).await? {
            let full = self.record_name(&row.name);
            // Written down before asking, and only while the handle still
            // stands: a crash halfway is then found again by comment.
            let noted = sqlx::query(
                "INSERT INTO dns_records (name, did) \
                 SELECT sub, did FROM handles WHERE sub = ?1 AND did = ?2 \
                 AND ((SELECT COUNT(*) FROM dns_records) < ?3 \
                      OR EXISTS (SELECT 1 FROM dns_records WHERE name = ?1)) \
                 ON CONFLICT (name) DO UPDATE SET did = did WHERE did = excluded.did",
            )
            .bind(&row.name)
            .bind(&row.did)
            .bind(MAX_DOTTED)
            .execute(&self.pool)
            .await?;
            if noted.rows_affected() == 0 {
                continue;
            }
            let mine = zone.iter().find(|r| self.is_ours(r, &row.name, &row.did));
            let id = if let Some(record) = mine {
                record.id.clone()
            } else if zone.iter().any(|r| r.name.eq_ignore_ascii_case(&full)) {
                tracing::warn!(
                    name = row.name,
                    "dns: a hand-made record is there, left alone"
                );
                continue;
            } else {
                match self.create(&full, &row.did).await {
                    Ok(id) => id,
                    Err(Failure::Refused(why)) => {
                        tracing::warn!(name = row.name, why, "dns: record not made");
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            };
            sqlx::query("UPDATE dns_records SET record_id = ?3 WHERE name = ?1 AND did = ?2")
                .bind(&row.name)
                .bind(&row.did)
                .bind(&id)
                .execute(&self.pool)
                .await?;
            tracing::info!(name = row.name, "dns: record in place");
        }
        Ok(())
    }

    /// Forget the ids of records that are gone or were edited, so they are
    /// looked at again. Point out records nothing accounts for, such as after
    /// an old backup is restored; a person has to decide about those.
    async fn audit(&self, zone: &[Record]) -> Result<(), Failure> {
        let rows = self.rows().await?;
        for row in &rows {
            let Some(id) = &row.record_id else { continue };
            let found = zone.iter().find(|r| r.id == *id);
            if !found.is_some_and(|r| self.is_ours(r, &row.name, &row.did)) {
                let sql = "UPDATE dns_records SET record_id = NULL WHERE name = ?1 AND did = ?2 \
                     AND EXISTS (SELECT 1 FROM handles WHERE sub = ?1 AND did = ?2)";
                sqlx::query(sql)
                    .bind(&row.name)
                    .bind(&row.did)
                    .execute(&self.pool)
                    .await?;
            }
        }
        for r in zone
            .iter()
            .filter(|r| r.comment.as_deref() == Some(COMMENT))
        {
            if !rows.iter().any(|m| self.is_ours(r, &m.name, &m.did)) {
                tracing::warn!(record = r.name, "dns: made by this site but not on file");
            }
        }
        Ok(())
    }

    async fn rows(&self) -> Result<Vec<Row>, sqlx::Error> {
        sqlx::query_as("SELECT name, did, record_id FROM dns_records")
            .fetch_all(&self.pool)
            .await
    }

    fn record_name(&self, name: &str) -> String {
        format!("_atproto.{name}.{}", self.base_domain)
    }

    /// Still exactly what this service would have written.
    fn is_ours(&self, r: &Record, name: &str, did: &str) -> bool {
        r.kind == "TXT"
            && r.comment.as_deref() == Some(COMMENT)
            && r.name.eq_ignore_ascii_case(&self.record_name(name))
            && r.content.trim_matches('"') == format!("did={did}")
    }

    async fn made_by_hand(&self, name: &str) -> Result<bool, Failure> {
        let mut cached = self.by_hand.lock().await;
        if cached.fresh_until.is_none_or(|t| Instant::now() >= t) {
            match self.read_by_hand().await {
                Ok(names) => {
                    cached.names = Some(names);
                    cached.fresh_until = Some(Instant::now() + self.pace.listing);
                }
                Err(e) if cached.names.is_none() => return Err(e),
                Err(_) => {}
            }
        }
        let names = cached.names.as_ref().expect("filled above");
        Ok(names.contains(name) || parents(name).any(|p| names.contains(p)))
    }

    async fn read_by_hand(&self) -> Result<HashSet<String>, Failure> {
        let zone = self.list().await?;
        // Read after the listing, so a record made meanwhile counts as ours.
        let made = self.rows().await?;
        let suffix = format!(".{}", self.base_domain);
        let mut names = HashSet::new();
        for r in zone {
            if made.iter().any(|m| self.is_ours(&r, &m.name, &m.did)) {
                continue;
            }
            let full = r.name.to_ascii_lowercase();
            if let Some(sub) = full.strip_suffix(&suffix) {
                names.insert(sub.strip_prefix("_atproto.").unwrap_or(sub).to_string());
            }
        }
        Ok(names)
    }

    // --- Cloudflare ----------------------------------------------------------

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value), Failure> {
        if let Some(until) = *self.quiet_until.lock().expect("lock")
            && Instant::now() < until
        {
            return Err(Failure::Down("resting after an earlier failure".into()));
        }
        let answer = self.send(method, path, body).await;
        if let Err(Failure::Down(_)) = &answer {
            *self.quiet_until.lock().expect("lock") = Some(Instant::now() + self.pace.quiet);
        }
        answer
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value), Failure> {
        let down = |e: reqwest::Error| Failure::Down(e.without_url().to_string());
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.api))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let resp = req.send().await.map_err(down)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(down)?;
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let ok = (200..300).contains(&status) && body["success"] == true;
        if ok || status == 404 {
            return Ok((status, body));
        }
        let why = format!("{status} {}", body["errors"]);
        match status {
            401 | 403 | 429 => Err(Failure::Down(why)),
            400..=499 => Err(Failure::Refused(why)),
            _ => Err(Failure::Down(why)),
        }
    }

    /// Looked up by name, so a site can't be pointed at another site's zone.
    async fn zone(&self) -> Result<&str, Failure> {
        let id = self
            .zone
            .get_or_try_init(|| async {
                let path = format!("/zones?name={}", self.base_domain);
                let (_, body) = self.call(reqwest::Method::GET, &path, None).await?;
                body["result"]
                    .as_array()
                    .and_then(|zones| zones.iter().find(|z| z["name"] == *self.base_domain))
                    .and_then(|z| z["id"].as_str())
                    .map(str::to_string)
                    .ok_or_else(|| Failure::Down("the token can't see this domain".into()))
            })
            .await?;
        Ok(id)
    }

    /// Every record in the zone, or an error. Never a partial list: a record
    /// missing from it would be taken for one that is gone.
    async fn list(&self) -> Result<Vec<Record>, Failure> {
        let zone = self.zone().await?;
        let mut all: Vec<Record> = Vec::new();
        for page in 1.. {
            let path = format!("/zones/{zone}/dns_records?per_page={PAGE}&page={page}");
            let (status, mut body) = self.call(reqwest::Method::GET, &path, None).await?;
            let total = body["result_info"]["total_count"].as_u64();
            let got: Option<Vec<Record>> = serde_json::from_value(body["result"].take()).ok();
            let (200, Some(total), Some(got)) = (status, total, got) else {
                return Err(Failure::Down("unexpected record list".into()));
            };
            let last = got.is_empty();
            all.extend(got);
            if all.len() as u64 == total {
                return Ok(all);
            }
            if last || all.len() as u64 > total {
                break;
            }
        }
        Err(Failure::Down("record list was incomplete".into()))
    }

    async fn create(&self, full: &str, did: &str) -> Result<String, Failure> {
        let path = format!("/zones/{}/dns_records", self.zone().await?);
        let body = json!({
            "type": "TXT", "name": full, "content": format!("\"did={did}\""),
            "ttl": 300, "comment": COMMENT,
        });
        let (_, body) = self.call(reqwest::Method::POST, &path, Some(body)).await?;
        body["result"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| Failure::Down("no id for the new record".into()))
    }

    async fn get(&self, id: &str) -> Result<Option<Record>, Failure> {
        let path = format!("/zones/{}/dns_records/{id}", self.zone().await?);
        let (status, mut body) = self.call(reqwest::Method::GET, &path, None).await?;
        if status == 404 {
            return Ok(None);
        }
        serde_json::from_value(body["result"].take())
            .map(Some)
            .map_err(|_| Failure::Down("unexpected record".into()))
    }

    async fn delete(&self, id: &str) -> Result<(), Failure> {
        let path = format!("/zones/{}/dns_records/{id}", self.zone().await?);
        // 404 means it is already gone, which is the aim.
        self.call(reqwest::Method::DELETE, &path, None).await?;
        Ok(())
    }
}
