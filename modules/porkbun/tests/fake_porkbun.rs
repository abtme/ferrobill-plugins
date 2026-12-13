// SPDX-License-Identifier: Apache-2.0
//! The plugin against a fake Porkbun v3 API (the routes it uses, answering as Porkbun's spec
//! documents them): the listing in pages of 1000, domain details, renewal quotes (dry runs with
//! `cost: 0`) and renewals with their Idempotency-Key replay, price check and error codes.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ferrobill_plugin_sdk::Error;
use ferrobill_plugin_sdk::registrar::{
    DomainsRequest, InfoRequest, ListedDomain, Registrar, RenewRequest,
};
use ferrobill_porkbun::{Config, Porkbun};
use serde_json::{Value, json};

const KEY: &str = "pk1_good";
const SECRET: &str = "sk1_good";

#[derive(Default)]
struct Fake {
    /// domain -> expireDate (`YYYY-MM-DD HH:MM:SS`).
    domains: Mutex<BTreeMap<String, String>>,
    /// Renewal price in cents (same for every domain).
    price: Mutex<u64>,
    /// Registry minimum term in years.
    duration: Mutex<u64>,
    /// Account credit in cents.
    balance: Mutex<u64>,
    /// Answer a renewal without `expirationDate`.
    no_date: Mutex<bool>,
    /// Idempotency-Key -> the first answer (status, body).
    replays: Mutex<HashMap<String, (StatusCode, Value)>>,
    /// Real (charged) renewals: (domain, cost, idempotency key).
    renewals: Mutex<Vec<(String, u64, String)>>,
    /// Quotes asked for.
    quotes: Mutex<u32>,
    /// listAll bodies.
    lists: Mutex<Vec<Value>>,
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"status": "ERROR", "code": code, "message": message})),
    )
        .into_response()
}

fn authorized(h: &HeaderMap) -> Option<Response> {
    let get = |n: &str| h.get(n).and_then(|v| v.to_str().ok()).unwrap_or("");
    if get("x-api-key") == KEY && get("x-secret-api-key") == SECRET {
        None
    } else {
        Some(error(
            StatusCode::BAD_REQUEST,
            "INVALID_API_KEYS_001",
            "Invalid API key. (001)",
        ))
    }
}

fn item(name: &str, exp: &str) -> Value {
    json!({"domain": name, "status": "ACTIVE", "tld": name.rsplit('.').next().unwrap(),
           "createDate": "2020-01-01 00:00:00", "expireDate": exp, "autoRenew": 0,
           "apiAccess": 1, "notLocal": 0})
}

async fn list(State(f): State<Arc<Fake>>, h: HeaderMap, body: Bytes) -> Response {
    if let Some(r) = authorized(&h) {
        return r;
    }
    let b: Value = serde_json::from_slice(&body).unwrap();
    f.lists.lock().unwrap().push(b.clone());
    let start = b["start"].as_u64().unwrap_or(0) as usize;
    let d = f.domains.lock().unwrap();
    let items: Vec<Value> = d
        .iter()
        .skip(start)
        .take(1000)
        .map(|(n, e)| item(n, e))
        .collect();
    Json(json!({"status": "SUCCESS", "count": items.len(), "domains": items})).into_response()
}

async fn details(State(f): State<Arc<Fake>>, h: HeaderMap, Path(d): Path<String>) -> Response {
    if let Some(r) = authorized(&h) {
        return r;
    }
    match d.as_str() {
        "down.com" => return error(StatusCode::BAD_GATEWAY, "", "upstream"),
        "busy.com" => {
            return error(
                StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMIT_EXCEEDED",
                "slow down",
            );
        }
        _ => {}
    }
    match f.domains.lock().unwrap().get(&d) {
        Some(e) => Json(json!({"status": "SUCCESS", "domain": item(&d, e)})).into_response(),
        None => error(
            StatusCode::NOT_FOUND,
            "DOMAIN_NOT_FOUND",
            "Domain not found in your account.",
        ),
    }
}

async fn renew(
    State(f): State<Arc<Fake>>,
    h: HeaderMap,
    Path(d): Path<String>,
    body: Bytes,
) -> Response {
    if let Some(r) = authorized(&h) {
        return r;
    }
    let key = h
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if let Some(k) = &key
        && let Some((s, v)) = f.replays.lock().unwrap().get(k)
    {
        return (*s, Json(v.clone())).into_response();
    }
    let b: Value = serde_json::from_slice(&body).unwrap();
    let price = *f.price.lock().unwrap();
    let duration = *f.duration.lock().unwrap();
    let balance = *f.balance.lock().unwrap();
    let (status, answer) = if !f.domains.lock().unwrap().contains_key(&d) {
        (
            StatusCode::BAD_REQUEST,
            json!({"status": "ERROR", "code": "DOMAIN_NOT_FOUND", "message": "Domain not found."}),
        )
    } else if d == "flaky.com" {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "ERROR", "message": "maintenance"}),
        )
    } else if b["dryRun"] == json!(true) {
        *f.quotes.lock().unwrap() += 1;
        let ok = balance >= price;
        (
            StatusCode::OK,
            json!({"status": "SUCCESS", "dryRun": true, "wouldSucceed": ok,
                   "operation": "renewal", "domain": d, "duration": duration, "cost": price,
                   "balance": balance, "sufficientFunds": ok,
                   "message": if ok { "Dry run: this renewal would succeed." }
                              else { "Insufficient funds: add credit." }}),
        )
    } else if b["cost"].as_u64() != Some(price) {
        (
            StatusCode::BAD_REQUEST,
            json!({"status": "ERROR", "code": "COST_MISMATCH",
                   "message": format!("The cost must be {price}.")}),
        )
    } else if balance < price {
        (
            StatusCode::BAD_REQUEST,
            json!({"status": "ERROR", "code": "INSUFFICIENT_FUNDS", "message": "Not enough credit.",
                   "next_action": {"type": "add_funds", "hint": "Top up"}}),
        )
    } else {
        *f.balance.lock().unwrap() -= price;
        let mut domains = f.domains.lock().unwrap();
        let e = domains.get_mut(&d).unwrap();
        let y: u64 = e[..4].parse().unwrap();
        *e = format!("{}{}", y + duration, &e[4..]);
        f.renewals
            .lock()
            .unwrap()
            .push((d.clone(), price, key.clone().unwrap_or_default()));
        let mut a = json!({"status": "SUCCESS", "domain": d, "cost": price, "orderId": 1234,
                           "balance": balance - price});
        if !*f.no_date.lock().unwrap() {
            a["expirationDate"] = json!(e[..10].to_owned());
        }
        (StatusCode::OK, a)
    };
    if let Some(k) = key {
        f.replays
            .lock()
            .unwrap()
            .insert(k, (status, answer.clone()));
    }
    (status, Json(answer)).into_response()
}

async fn fake(domains: &[(&str, &str)]) -> (Arc<Fake>, String) {
    let f = Arc::new(Fake::default());
    *f.price.lock().unwrap() = 1099;
    *f.duration.lock().unwrap() = 1;
    *f.balance.lock().unwrap() = 10_000;
    for (n, e) in domains {
        f.domains.lock().unwrap().insert((*n).into(), (*e).into());
    }
    let app = Router::new()
        .route("/api/json/v3/domain/listAll", post(list))
        .route("/api/json/v3/domain/get/{d}", get(details))
        .route("/api/json/v3/domain/renew/{d}", post(renew))
        .with_state(f.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/json/v3", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (f, url)
}

fn plugin(url: &str) -> Porkbun {
    Porkbun::new(Config::new(url, KEY, SECRET)).unwrap()
}

fn info(name: &str) -> InfoRequest {
    InfoRequest { name: name.into() }
}

fn renew_req(name: &str, from: &str, years: u32) -> RenewRequest {
    RenewRequest {
        name: name.into(),
        years,
        expires_on: from.into(),
    }
}

#[tokio::test]
async fn the_listing_is_paged() {
    let names: Vec<String> = (0..1500).map(|i| format!("d{i:04}.com")).collect();
    let list: Vec<(&str, &str)> = names
        .iter()
        .map(|n| (n.as_str(), "2027-03-04 05:06:07"))
        .collect();
    let (f, url) = fake(&list).await;
    let p = plugin(&url);
    let first = p.domains(DomainsRequest::default()).await.unwrap();
    assert_eq!(first.domains.len(), 1000);
    assert!(first.more);
    assert_eq!(first.cursor.as_deref(), Some("1000"));
    assert_eq!(
        first.domains[0],
        ListedDomain {
            name: "d0000.com".into(),
            expires_on: Some("2027-03-04".into())
        }
    );
    let second = p
        .domains(DomainsRequest {
            cursor: first.cursor.clone(),
        })
        .await
        .unwrap();
    assert_eq!(second.domains.len(), 500);
    assert!(!second.more && second.cursor.is_none());
    assert_eq!(f.lists.lock().unwrap()[1]["start"], 1000);
    assert!(matches!(
        p.domains(DomainsRequest {
            cursor: Some("x".into())
        })
        .await,
        Err(Error::Refused(_))
    ));
}

#[tokio::test]
async fn info_and_errors() {
    let (_f, url) = fake(&[("a.com", "2027-02-02 13:14:15")]).await;
    let p = plugin(&url);
    let i = p.info(info("A.com.")).await.unwrap();
    assert_eq!(i.expires_on, "2027-02-02");
    assert_eq!(i.registrar.as_deref(), Some("Porkbun"));

    let e = p.info(info("missing.com")).await.unwrap_err();
    assert!(matches!(e, Error::Refused(_)), "{e}");
    assert!(e.detail().contains("DOMAIN_NOT_FOUND"), "{e}");
    for name in ["down.com", "busy.com"] {
        let e = p.info(info(name)).await.unwrap_err();
        assert!(matches!(e, Error::Retry(_)), "{name}: {e}");
    }
    assert!(matches!(
        p.info(info("a.com/../x")).await,
        Err(Error::Refused(_))
    ));

    // Wrong keys: refused with Porkbun's message.
    let bad = Porkbun::new(Config::new(&url, KEY, "sk1_wrong")).unwrap();
    let e = bad.info(info("a.com")).await.unwrap_err();
    assert!(matches!(e, Error::Refused(_)), "{e}");
    assert!(e.detail().contains("INVALID_API_KEYS_001"), "{e}");

    // Nothing listening: retry.
    let gone = plugin("http://127.0.0.1:1/api/json/v3");
    assert!(matches!(
        gone.info(info("a.com")).await,
        Err(Error::Retry(_))
    ));
}

#[tokio::test]
async fn a_renewal_is_safe_to_repeat() {
    let (f, url) = fake(&[("a.com", "2027-02-02 13:14:15")]).await;
    let p = plugin(&url);
    let r = p.renew(renew_req("a.com", "2027-02-02", 1)).await.unwrap();
    assert_eq!(r.expires_on, "2028-02-02");
    {
        let renewals = f.renewals.lock().unwrap();
        assert_eq!(renewals.len(), 1);
        assert_eq!(
            renewals[0],
            (
                "a.com".into(),
                1099,
                "ferrobill-renew:a.com:2027-02-02:1099".into()
            )
        );
    }
    assert_eq!(*f.balance.lock().unwrap(), 10_000 - 1099);
    // Asked again (an answer that went missing): already renewed, not renewed or quoted again.
    let quotes = *f.quotes.lock().unwrap();
    let again = p.renew(renew_req("a.com", "2027-02-02", 1)).await.unwrap();
    assert_eq!(again, r);
    assert_eq!(f.renewals.lock().unwrap().len(), 1);
    assert_eq!(*f.quotes.lock().unwrap(), quotes);

    // A date later than Porkbun's: refused, nothing renewed.
    let e = p
        .renew(renew_req("a.com", "2030-02-02", 1))
        .await
        .unwrap_err();
    assert!(e.detail().contains("check the domain"), "{e}");
    // Malformed: refused before asking Porkbun.
    for r in [
        renew_req("a.com", "2028-02-02", 0),
        renew_req("a.com", "2028-2-2", 1),
    ] {
        assert!(matches!(p.renew(r).await, Err(Error::Refused(_))));
    }
    // More years than the registry minimum: refused after the quote, nothing charged.
    let e = p
        .renew(renew_req("a.com", "2028-02-02", 2))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Refused(_)), "{e}");
    assert!(e.detail().contains("registry minimum"), "{e}");
    assert_eq!(f.renewals.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn the_idempotency_key_stops_a_double_charge() {
    // The renewal's answer has no date and Porkbun still shows the old one (the fake's date is
    // read from its own map, so simulate by renewing, then putting the old date back).
    let (f, url) = fake(&[("a.com", "2027-02-02 00:00:00")]).await;
    *f.no_date.lock().unwrap() = true;
    let p = plugin(&url);
    let r = p.renew(renew_req("a.com", "2027-02-02", 1)).await.unwrap();
    assert_eq!(r.expires_on, "2028-02-02");
    f.domains
        .lock()
        .unwrap()
        .insert("a.com".into(), "2027-02-02 00:00:00".into());
    // Same domain, date and price: Porkbun replays the first answer, nothing charged again;
    // the date hasn't moved, so retry.
    let e = p
        .renew(renew_req("a.com", "2027-02-02", 1))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Retry(_)), "{e}");
    assert!(e.detail().contains("won't be renewed twice"), "{e}");
    assert_eq!(f.renewals.lock().unwrap().len(), 1);
    assert_eq!(*f.balance.lock().unwrap(), 10_000 - 1099);
}

#[tokio::test]
async fn renewal_refusals_and_retries() {
    let (f, url) = fake(&[
        ("a.com", "2027-02-02 00:00:00"),
        ("flaky.com", "2027-02-02 00:00:00"),
    ])
    .await;
    let p = plugin(&url);

    // Not enough credit: the quote says it would fail; refused, nothing charged.
    *f.balance.lock().unwrap() = 100;
    let e = p
        .renew(renew_req("a.com", "2027-02-02", 1))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Refused(_)), "{e}");
    assert!(e.detail().contains("Insufficient funds"), "{e}");
    *f.balance.lock().unwrap() = 10_000;

    // Over the plugin's own limit: refused before anything is charged.
    let mut c = Config::new(&url, KEY, SECRET);
    c.max_renewal_cents = Some(1000);
    let capped = Porkbun::new(c).unwrap();
    let e = capped
        .renew(renew_req("a.com", "2027-02-02", 1))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Refused(_)), "{e}");
    assert!(e.detail().contains("PORKBUN_MAX_RENEWAL_CENTS"), "{e}");
    assert!(f.renewals.lock().unwrap().is_empty());

    // Porkbun down: retry, and nothing charged.
    let e = p
        .renew(renew_req("flaky.com", "2027-02-02", 1))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Retry(_)), "{e}");
    let e = p
        .renew(renew_req("missing.com", "2027-02-02", 1))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Refused(_)), "{e}");
    assert!(f.renewals.lock().unwrap().is_empty());
}

/// Called the way ferrobill calls it: signed, over HTTP; refused is 422, retry 503.
#[tokio::test]
async fn through_the_signed_router() {
    use ferrobill_plugin_sdk::signature;
    let (_f, url) = fake(&[("a.com", "2027-02-02 00:00:00")]).await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let router = ferrobill_plugin_sdk::registrar::router(plugin(&url), "s3cret");
    tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let http = ferrobill_plugin_sdk::http_client(Duration::from_secs(5)).unwrap();
    let post = |path: &str, body: Value| {
        let b = body.to_string();
        let sig = signature::sign("s3cret", signature::now(), b.as_bytes());
        http.post(format!("{base}{path}"))
            .header(signature::HEADER, sig)
            .header("content-type", "application/json")
            .body(b)
            .send()
    };
    let r = post("/info", json!({"name": "a.com"})).await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.json::<Value>().await.unwrap()["expires_on"], "2027-02-02");
    let r = post("/info", json!({"name": "nope.com"})).await.unwrap();
    assert_eq!(r.status(), 422);
    let r = post("/info", json!({"name": "down.com"})).await.unwrap();
    assert_eq!(r.status(), 503);
    let r = post(
        "/renew",
        json!({"name": "a.com", "years": 1, "expires_on": "2027-02-02"}),
    )
    .await
    .unwrap();
    assert_eq!(r.json::<Value>().await.unwrap()["expires_on"], "2028-02-02");
    let r = post("/domains", json!({"cursor": null})).await.unwrap();
    let page: Value = r.json().await.unwrap();
    assert_eq!(page["domains"][0]["name"], "a.com");
    assert_eq!(page["more"], false);
}
