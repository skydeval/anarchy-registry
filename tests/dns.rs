//! DNS records for dotted handles, against a stand-in for Cloudflare.
//!
//! The stand-in starts with records "made by hand", and every test ends by
//! checking that those are exactly as they were.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use anarchy_registry::db;
use anarchy_registry::dns::{Dns, MAX_DOTTED, Pace, Refusal};

const BASE: &str = "example.test";

// --- handles, the way this project stores them -------------------------------

async fn pool() -> SqlitePool {
    db::connect("sqlite::memory:").await.unwrap()
}

async fn hold(pool: &SqlitePool, name: &str, did: &str) {
    sqlx::query("INSERT OR IGNORE INTO dids (did, secret_hash, created_at) VALUES (?1, ?1, '')")
        .bind(did)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO handles (sub, did, created_at) VALUES (?1, ?2, '')")
        .bind(name)
        .bind(did)
        .execute(pool)
        .await
        .unwrap();
}

async fn let_go(pool: &SqlitePool, name: &str) {
    sqlx::query("DELETE FROM handles WHERE sub = ?1")
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
}

// --- the stand-in ------------------------------------------------------------

#[derive(Default)]
struct Cloudflare {
    records: Vec<Value>,
    calls: Vec<String>,
    made: usize,
    /// Everything fails.
    down: bool,
    /// The next creation works, but the answer is lost.
    lose_answer: bool,
    /// Creating this name is refused.
    refuse: Option<String>,
    /// Lists claim one more record than they hold.
    short: bool,
    /// Runs when one record is looked at, before it is returned.
    edit_on_look: Option<(String, Value)>,
}

type Cf = Arc<Mutex<Cloudflare>>;

fn by_hand() -> Vec<Value> {
    let r = |id: &str, kind: &str, name: &str, content: &str| json!({ "id": id, "type": kind, "name": name, "content": content, "comment": null });
    vec![
        r("h1", "A", "*.example.test", "192.0.2.1"),
        r("h2", "A", "example.test", "192.0.2.1"),
        r("h3", "MX", "mail.example.test", "mx.example.net"),
        r(
            "h4",
            "TXT",
            "_atproto.jo.example.test",
            "\"did=did:plc:jo\"",
        ),
        r(
            "h5",
            "TXT",
            "_atproto.by.hand.example.test",
            "\"did=did:plc:other\"",
        ),
    ]
}

type Answer = (StatusCode, Json<Value>);

fn ok(result: Value) -> Answer {
    let body = json!({ "success": true, "errors": [], "result": result });
    (StatusCode::OK, Json(body))
}

fn no(status: u16) -> Answer {
    let body = json!({ "success": false, "errors": [{ "code": status }], "result": null });
    (StatusCode::from_u16(status).unwrap(), Json(body))
}

fn enter(cf: &Cf, call: String, headers: &axum::http::HeaderMap) -> Option<Answer> {
    let mut c = cf.lock().unwrap();
    c.calls.push(call);
    assert_eq!(headers["authorization"], "Bearer secret-token");
    c.down.then(|| no(500))
}

#[derive(serde::Deserialize)]
struct Page {
    page: usize,
    per_page: usize,
}

async fn cloudflare() -> (Cf, String) {
    let cf: Cf = Arc::new(Mutex::new(Cloudflare {
        records: by_hand(),
        ..Default::default()
    }));
    let zones = |State(cf): State<Cf>, h: axum::http::HeaderMap| async move {
        enter(&cf, "zones".into(), &h)
            .unwrap_or_else(|| ok(json!([{ "id": "z1", "name": "example.test" }])))
    };
    let list = |State(cf): State<Cf>, Query(p): Query<Page>, h: axum::http::HeaderMap| async move {
        if let Some(a) = enter(&cf, "list".into(), &h) {
            return a;
        }
        let c = cf.lock().unwrap();
        // Small pages, so the paging is used.
        let size = p.per_page.min(3);
        let got: Vec<_> = c
            .records
            .iter()
            .skip((p.page - 1) * size)
            .take(size)
            .collect();
        let total = c.records.len() + usize::from(c.short);
        let mut a = ok(json!(got));
        a.1.0["result_info"] = json!({ "total_count": total });
        a
    };
    let create = |State(cf): State<Cf>, h: axum::http::HeaderMap, Json(mut r): Json<Value>| async move {
        if let Some(a) = enter(&cf, "create".into(), &h) {
            return a;
        }
        let mut c = cf.lock().unwrap();
        if c.refuse.as_deref() == r["name"].as_str() {
            return no(400);
        }
        c.made += 1;
        r["id"] = json!(format!("m{}", c.made));
        c.records.push(r.clone());
        if std::mem::take(&mut c.lose_answer) {
            return no(502);
        }
        ok(r)
    };
    let look = |State(cf): State<Cf>, Path(id): Path<String>, h: axum::http::HeaderMap| async move {
        if let Some(a) = enter(&cf, format!("get {id}"), &h) {
            return a;
        }
        let mut c = cf.lock().unwrap();
        if let Some((key, value)) = c.edit_on_look.take()
            && let Some(r) = c.records.iter_mut().find(|r| r["id"] == *id)
        {
            r[key] = value;
        }
        let found = c.records.iter().find(|r| r["id"] == *id).cloned();
        found.map_or_else(|| no(404), ok)
    };
    let remove = |State(cf): State<Cf>, Path(id): Path<String>, h: axum::http::HeaderMap| async move {
        if let Some(a) = enter(&cf, format!("delete {id}"), &h) {
            return a;
        }
        let mut c = cf.lock().unwrap();
        let before = c.records.len();
        c.records.retain(|r| r["id"] != *id);
        if c.records.len() == before {
            no(404)
        } else {
            ok(json!({ "id": id }))
        }
    };
    let app = Router::new()
        .route("/zones", get(zones))
        .route("/zones/z1/dns_records", get(list).post(create))
        .route("/zones/z1/dns_records/{id}", get(look).delete(remove))
        .with_state(cf.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (cf, url)
}

// --- harness -----------------------------------------------------------------

struct Site {
    pool: SqlitePool,
    dns: Dns,
    cf: Cf,
    url: String,
    worker: tokio::task::JoinHandle<()>,
}

fn quick() -> Pace {
    Pace {
        gap: Duration::from_millis(5),
        quiet: Duration::from_millis(30),
        listing: Duration::ZERO,
        retry: Duration::from_millis(40),
    }
}

impl Site {
    async fn new() -> Self {
        let (cf, url) = cloudflare().await;
        let pool = pool().await;
        let dns = Dns::new(pool.clone(), BASE, "secret-token", &url, quick()).unwrap();
        let worker = tokio::spawn(dns.clone().run_forever());
        Self {
            pool,
            dns,
            cf,
            url,
            worker,
        }
    }

    async fn claim(&self, name: &str, did: &str) {
        hold(&self.pool, name, did).await;
        self.dns.nudge();
    }

    async fn release(&self, name: &str) {
        let_go(&self.pool, name).await;
        self.dns.nudge();
    }

    /// Accounts named by `_atproto.<name>`.
    fn seen(&self, name: &str) -> Vec<String> {
        let full = format!("_atproto.{name}.{BASE}");
        let c = self.cf.lock().unwrap();
        let hits = c.records.iter().filter(|r| r["name"] == *full);
        hits.map(|r| r["content"].as_str().unwrap().trim_matches('"').to_string())
            .collect()
    }

    async fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..600 {
            if done(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!(
            "never happened: {what}; have {:?}",
            self.cf.lock().unwrap().records
        );
    }

    async fn until_ready(&self, name: &str) {
        for _ in 0..600 {
            if self.dns.is_ready(name).await.unwrap() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("{name} was never ready");
    }

    async fn rows(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM dns_records")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn check(&self, name: &str, did: &str) -> Result<(), Refusal> {
        self.dns.check(name, did).await.unwrap()
    }

    fn set(&self, change: impl FnOnce(&mut Cloudflare)) {
        change(&mut self.cf.lock().unwrap());
    }

    async fn pause(&self) {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    /// Every test ends here.
    fn hand_made_untouched(&self) {
        let c = self.cf.lock().unwrap();
        for r in by_hand() {
            assert!(c.records.contains(&r), "changed or removed: {r}");
        }
        assert!(!c.calls.iter().any(|c| c.starts_with("delete h")));
    }
}

// --- tests -------------------------------------------------------------------

#[tokio::test]
async fn a_dotted_handle_gets_a_record_and_loses_it_again() {
    let s = Site::new().await;
    s.claim("one.of.the", "did:plc:a").await;
    s.until_ready("one.of.the").await;
    assert_eq!(s.seen("one.of.the"), ["did=did:plc:a"]);

    s.release("one.of.the").await;
    s.until("removed", |s| s.seen("one.of.the").is_empty())
        .await;
    s.pause().await;
    assert_eq!(s.rows().await, 0);
    assert!(!s.dns.is_ready("one.of.the").await.unwrap());
    s.hand_made_untouched();
}

#[tokio::test]
async fn handles_that_already_exist_are_picked_up_at_start() {
    let (cf, url) = cloudflare().await;
    let pool = pool().await;
    hold(&pool, "one.of.the", "did:plc:a").await;
    hold(&pool, "plain", "did:plc:b").await;
    let dns = Dns::new(pool.clone(), BASE, "secret-token", &url, quick()).unwrap();
    let worker = tokio::spawn(dns.clone().run_forever());
    let s = Site {
        pool,
        dns,
        cf,
        url,
        worker,
    };
    s.until_ready("one.of.the").await;
    s.pause().await;
    assert_eq!(s.cf.lock().unwrap().made, 1, "single-level names need none");
    s.hand_made_untouched();
}

#[tokio::test]
async fn nothing_to_do_asks_nothing() {
    let s = Site::new().await;
    s.until("first look", |s| !s.cf.lock().unwrap().calls.is_empty())
        .await;
    s.pause().await;
    let before = s.cf.lock().unwrap().calls.len();
    s.claim("plain", "did:plc:a").await;
    s.release("plain").await;
    s.pause().await;
    assert_eq!(s.cf.lock().unwrap().calls.len(), before);
}

#[tokio::test]
async fn many_at_once_all_get_done() {
    let s = Site::new().await;
    for i in 0..17 {
        hold(&s.pool, &format!("n{i}.many"), &format!("did:plc:{i}")).await;
    }
    s.dns.nudge();
    for i in 0..17 {
        s.until_ready(&format!("n{i}.many")).await;
    }
    for i in 0..17 {
        let_go(&s.pool, &format!("n{i}.many")).await;
    }
    s.dns.nudge();
    let plain = by_hand().len();
    s.until("all removed", |s| {
        s.cf.lock().unwrap().records.len() == plain
    })
    .await;
    s.hand_made_untouched();
}

#[tokio::test]
async fn names_with_a_hand_made_record_are_refused() {
    let s = Site::new().await;
    for name in ["mail", "x.mail", "jo", "real.jo", "by.hand", "or.by.hand"] {
        assert_eq!(
            s.check(name, "did:plc:a").await,
            Err(Refusal::InUse),
            "{name}"
        );
    }
    for name in ["fine", "one.of.the", "mail.fine", "hand"] {
        assert_eq!(s.check(name, "did:plc:a").await, Ok(()), "{name}");
    }
}

#[tokio::test]
async fn a_hand_made_record_in_the_way_is_left_alone() {
    let s = Site::new().await;
    s.claim("by.hand", "did:plc:a").await;
    s.pause().await;
    assert_eq!(s.seen("by.hand"), ["did=did:plc:other"]);
    assert!(!s.dns.is_ready("by.hand").await.unwrap());
    // A blocked one doesn't hold up others.
    s.claim("one.of.the", "did:plc:b").await;
    s.until_ready("one.of.the").await;
    s.release("by.hand").await;
    s.pause().await;
    assert_eq!(s.rows().await, 1);
    s.hand_made_untouched();
}

#[tokio::test]
async fn a_record_edited_by_hand_is_no_longer_ours_to_remove() {
    for (key, value) in [
        ("content", json!("\"did=did:plc:changed\"")),
        ("comment", json!("mine now")),
        ("name", json!("_atproto.elsewhere.example.test")),
    ] {
        let s = Site::new().await;
        s.claim("one.of.the", "did:plc:a").await;
        s.until_ready("one.of.the").await;
        // Edited at the last moment, after the zone was listed.
        s.set(|c| c.edit_on_look = Some((key.into(), value)));
        s.release("one.of.the").await;
        s.pause().await;
        {
            let c = s.cf.lock().unwrap();
            assert!(c.records.iter().any(|r| r["id"] == "m1"), "{key}: removed");
            assert!(!c.calls.iter().any(|c| c == "delete m1"), "{key}");
        }
        assert_eq!(s.rows().await, 0);
        if key != "name" {
            let refused = s.check("one.of.the", "did:plc:b").await;
            assert_eq!(refused, Err(Refusal::InUse), "{key}");
        }
        s.hand_made_untouched();
    }
}

#[tokio::test]
async fn a_released_name_waits_for_its_old_record() {
    let s = Site::new().await;
    s.claim("one.of.the", "did:plc:a").await;
    s.until_ready("one.of.the").await;
    s.set(|c| c.down = true);
    s.release("one.of.the").await;
    s.pause().await;
    let other = s.check("one.of.the", "did:plc:b").await;
    assert_eq!(other, Err(Refusal::BeingReleased));

    s.set(|c| c.down = false);
    s.until("removed", |s| s.seen("one.of.the").is_empty())
        .await;
    s.pause().await;
    assert_eq!(s.check("one.of.the", "did:plc:b").await, Ok(()));
    s.claim("one.of.the", "did:plc:b").await;
    s.until_ready("one.of.the").await;
    assert_eq!(s.seen("one.of.the"), ["did=did:plc:b"]);
    s.hand_made_untouched();
}

#[tokio::test]
async fn a_name_that_changes_hands_ends_up_right() {
    // What an import can do: the account changes with no release in between.
    let s = Site::new().await;
    s.claim("one.of.the", "did:plc:a").await;
    s.until_ready("one.of.the").await;
    let_go(&s.pool, "one.of.the").await;
    s.claim("one.of.the", "did:plc:b").await;
    s.until("new account", |s| s.seen("one.of.the") == ["did=did:plc:b"])
        .await;
    s.until_ready("one.of.the").await;
    s.hand_made_untouched();
}

#[tokio::test]
async fn cloudflare_down_when_claiming() {
    let s = Site::new().await;
    s.set(|c| c.down = true);
    // Never asked successfully yet: only names that need DNS are refused.
    assert_eq!(s.check("one.of.the", "did:plc:a").await, Err(Refusal::Busy));
    assert_eq!(s.check("plain", "did:plc:a").await, Ok(()));
    s.claim("one.of.the", "did:plc:a").await;
    s.pause().await;
    assert!(!s.dns.is_ready("one.of.the").await.unwrap());
    s.set(|c| c.down = false);
    s.until_ready("one.of.the").await;
    // Down again: what was read before still protects hand-made names.
    assert_eq!(s.check("jo", "did:plc:a").await, Err(Refusal::InUse));
    s.set(|c| c.down = true);
    assert_eq!(s.check("jo", "did:plc:a").await, Err(Refusal::InUse));
    s.hand_made_untouched();
}

#[tokio::test]
async fn a_lost_answer_does_not_make_a_second_record() {
    let s = Site::new().await;
    s.set(|c| c.lose_answer = true);
    s.claim("one.of.the", "did:plc:a").await;
    s.until_ready("one.of.the").await;
    assert_eq!(s.seen("one.of.the").len(), 1);
    assert_eq!(s.cf.lock().unwrap().made, 1);
}

#[tokio::test]
async fn a_lost_answer_then_a_release_leaves_nothing_behind() {
    let s = Site::new().await;
    s.set(|c| c.lose_answer = true);
    s.claim("one.of.the", "did:plc:a").await;
    s.until("made", |s| s.cf.lock().unwrap().made == 1).await;
    s.release("one.of.the").await;
    s.until("removed", |s| s.seen("one.of.the").is_empty())
        .await;
    s.pause().await;
    assert_eq!(s.rows().await, 0);
    s.hand_made_untouched();
}

#[tokio::test]
async fn a_restart_finishes_what_was_left() {
    let s = Site::new().await;
    s.claim("one.of.the", "did:plc:a").await;
    s.claim("two.of.the", "did:plc:b").await;
    s.until_ready("one.of.the").await;
    s.until_ready("two.of.the").await;
    s.worker.abort();
    let_go(&s.pool, "one.of.the").await;
    // Someone removed this one in the dashboard meanwhile.
    s.set(|c| {
        c.records
            .retain(|r| r["name"] != "_atproto.two.of.the.example.test")
    });
    let again = Dns::new(s.pool.clone(), BASE, "secret-token", &s.url, quick()).unwrap();
    tokio::spawn(again.run_forever());
    s.until("tidied", |s| s.seen("one.of.the").is_empty()).await;
    s.until("put back", |s| s.seen("two.of.the") == ["did=did:plc:b"])
        .await;
    s.hand_made_untouched();
}

#[tokio::test]
async fn a_short_list_changes_nothing() {
    let s = Site::new().await;
    s.claim("one.of.the", "did:plc:a").await;
    s.until_ready("one.of.the").await;
    s.set(|c| c.short = true);
    s.release("one.of.the").await;
    s.claim("two.of.the", "did:plc:b").await;
    s.pause().await;
    assert_eq!(s.seen("one.of.the").len(), 1);
    assert_eq!(s.seen("two.of.the").len(), 0);
    s.set(|c| c.short = false);
    s.until("settled", |s| s.seen("one.of.the").is_empty())
        .await;
    s.until_ready("two.of.the").await;
    s.hand_made_untouched();
}

#[tokio::test]
async fn one_refused_name_does_not_hold_up_the_rest() {
    let s = Site::new().await;
    s.set(|c| c.refuse = Some("_atproto.bad.name.example.test".into()));
    s.claim("bad.name", "did:plc:a").await;
    s.pause().await;
    s.claim("good.name", "did:plc:b").await;
    s.until_ready("good.name").await;
    assert!(!s.dns.is_ready("bad.name").await.unwrap());
}

#[tokio::test]
async fn there_is_a_limit_and_bad_names_never_reach_dns() {
    let s = Site::new().await;
    for (i, name) in ["Bad.Name", "a..b", ".ab", "ab.", "a b.c"]
        .iter()
        .enumerate()
    {
        hold(&s.pool, name, &format!("did:plc:bad{i}")).await;
    }
    s.dns.nudge();
    s.pause().await;
    assert_eq!(s.cf.lock().unwrap().made, 0);
    assert_eq!(s.check("one.of.the", "did:plc:a").await, Ok(()));
    for i in 0..=MAX_DOTTED {
        hold(&s.pool, &format!("n{i}.many"), &format!("did:plc:{i}")).await;
    }
    let refused = s.check("one.of.the", "did:plc:a").await;
    assert_eq!(refused, Err(Refusal::NoDotted));
    assert_eq!(s.check("plain", "did:plc:a").await, Ok(()));
    s.dns.nudge();
    let max = MAX_DOTTED as usize;
    s.until("filled", |s| s.cf.lock().unwrap().made == max)
        .await;
    s.pause().await;
    assert_eq!(s.cf.lock().unwrap().made, max);
    s.hand_made_untouched();
}

#[tokio::test]
async fn off_means_single_level_only() {
    let dns = Dns::off();
    assert_eq!(dns.check("plain", "did:plc:a").await.unwrap(), Ok(()));
    let dotted = dns.check("one.of.the", "did:plc:a").await.unwrap();
    assert_eq!(dotted, Err(Refusal::NoDotted));
    dns.nudge();
    dns.run_forever().await;
}

#[tokio::test]
async fn a_token_for_another_domain_changes_nothing() {
    let (cf, url) = cloudflare().await;
    let pool = pool().await;
    hold(&pool, "one.of.the", "did:plc:a").await;
    let dns = Dns::new(pool, "other.test", "secret-token", &url, quick()).unwrap();
    tokio::spawn(dns.run_forever());
    tokio::time::sleep(Duration::from_millis(250)).await;
    let c = cf.lock().unwrap();
    assert_eq!(c.records, by_hand());
    assert!(!c.calls.iter().any(|c| c == "create"));
}
