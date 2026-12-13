// SPDX-License-Identifier: Apache-2.0
//! Porkbun registrar plugin for ferrobill: the account's domains (`domains`), a domain's expiry
//! date (`info`) and renewals (`renew`) over Porkbun's v3 API
//! (<https://porkbun.com/api/json/v3/documentation>, spec at
//! <https://porkbun.com/api/json/v3/spec>). See README.md.

use std::time::Duration;

use ferrobill_plugin_sdk::Error;
use ferrobill_plugin_sdk::registrar::{
    DomainInfo, DomainsPage, DomainsRequest, InfoRequest, ListedDomain, Registrar, RenewAnswer,
    RenewRequest,
};
use reqwest::{RequestBuilder, StatusCode};
use serde_json::{Value, json};

/// Porkbun's v3 API: dual-stack, and IPv4 only.
pub const LIVE: &str = "https://api.porkbun.com/api/json/v3";
pub const IPV4: &str = "https://api-ipv4.porkbun.com/api/json/v3";

/// Domains per `listAll` answer (Porkbun's fixed page size).
pub const PAGE: usize = 1000;

/// Error codes worth asking again for: nothing was done and a later try can work.
const RETRY_CODES: &[&str] = &[
    "RATE_LIMIT_EXCEEDED",
    // The price moved between the quote and the renewal: quoted again on the retry.
    "COST_MISMATCH",
    "MPP_UNAVAILABLE",
    "CRYPTO_CHECKOUT_FAILED",
    "DNSSEC_INFO_UNAVAILABLE",
];

/// How the plugin reaches Porkbun.
#[derive(Clone)]
pub struct Config {
    /// The API base, ending in `/v3` ([`LIVE`] or [`IPV4`]).
    pub url: String,
    /// The API key (`pk1_...`) and secret key (`sk1_...`), sent as the `X-API-Key` and
    /// `X-Secret-API-Key` headers.
    pub api_key: String,
    pub secret_api_key: String,
    /// The most one renewal may cost, in US cents (none: no limit but Porkbun's own monthly API
    /// spend limit). A dearer renewal is refused before anything is charged.
    pub max_renewal_cents: Option<u64>,
}

impl Config {
    /// From the environment: PORKBUN_API_KEY, PORKBUN_SECRET_API_KEY; PORKBUN_URL (`live`, the
    /// default, `ipv4`, or an API base URL) and PORKBUN_MAX_RENEWAL_CENTS optional.
    pub fn from_env() -> anyhow::Result<Self> {
        let url = match std::env::var("PORKBUN_URL").unwrap_or_default().trim() {
            "" | "live" => LIVE.to_owned(),
            "ipv4" => IPV4.to_owned(),
            other => other.trim_end_matches('/').to_owned(),
        };
        let max_renewal_cents = match ferrobill_plugin_sdk::env("PORKBUN_MAX_RENEWAL_CENTS") {
            Ok(v) => Some(v.trim().parse().map_err(|_| {
                anyhow::anyhow!("PORKBUN_MAX_RENEWAL_CENTS: a whole number of US cents")
            })?),
            Err(_) => None,
        };
        Ok(Self {
            url,
            max_renewal_cents,
            ..Self::new(
                String::new(),
                ferrobill_plugin_sdk::env("PORKBUN_API_KEY")?,
                ferrobill_plugin_sdk::env("PORKBUN_SECRET_API_KEY")?,
            )
        })
    }

    pub fn new(
        url: impl Into<String>,
        api_key: impl Into<String>,
        secret_api_key: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            api_key: api_key.into(),
            secret_api_key: secret_api_key.into(),
            max_renewal_cents: None,
        }
    }
}

pub struct Porkbun {
    config: Config,
    http: reqwest::Client,
}

/// A renewal quote (`dryRun: true` with `cost: 0`).
#[derive(Debug, Clone, PartialEq)]
struct Quote {
    cost: u64,
    years: u32,
    would_succeed: bool,
    message: String,
}

impl Porkbun {
    pub fn new(config: Config) -> anyhow::Result<Self> {
        Ok(Self {
            config,
            http: ferrobill_plugin_sdk::http_client(Duration::from_secs(90))?,
        })
    }

    /// Send a request and read Porkbun's JSON answer. A `"status": "SUCCESS"` answer, or the
    /// error: retry for no answer, 408, 429, 5xx and the codes in [`RETRY_CODES`] (or a
    /// `next_action` of `retry` / `wait_and_retry`); refused, with Porkbun's message, for the rest.
    async fn call(&self, req: RequestBuilder, what: &str) -> Result<Value, Error> {
        let res = req
            .header("X-API-Key", self.config.api_key.trim())
            .header("X-Secret-API-Key", self.config.secret_api_key.trim())
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| Error::retry(format!("Porkbun ({what}): {e}")))?;
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        let v: Option<Value> = serde_json::from_str(&body).ok();
        let ok = status.is_success()
            && v.as_ref().is_some_and(|v| {
                v["status"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("SUCCESS"))
            });
        if ok {
            return Ok(v.unwrap());
        }
        let e = format!("Porkbun ({what}): HTTP {status}: {}", message(&body));
        let code = v.as_ref().and_then(|v| v["code"].as_str()).unwrap_or("");
        let next = v
            .as_ref()
            .and_then(|v| v["next_action"]["type"].as_str())
            .unwrap_or("");
        let retry = status.is_server_error()
            || status == StatusCode::TOO_MANY_REQUESTS
            || status == StatusCode::REQUEST_TIMEOUT
            || RETRY_CODES.contains(&code)
            || matches!(next, "retry" | "wait_and_retry")
            // A 2xx that isn't Porkbun's JSON: something in between answered.
            || (status.is_success() && v.is_none());
        Err(if retry {
            Error::retry(e)
        } else {
            Error::refused(e)
        })
    }

    /// The domain's expiry date at Porkbun (`domain.expireDate`), `YYYY-MM-DD`.
    async fn expiry(&self, name: &str) -> Result<String, Error> {
        let v = self
            .call(
                self.http
                    .get(format!("{}/domain/get/{name}", self.config.url)),
                name,
            )
            .await?;
        v["domain"]["expireDate"]
            .as_str()
            .and_then(day)
            .ok_or_else(|| {
                Error::refused(format!(
                    "Porkbun has no expiry date for {name} (domain.expireDate)"
                ))
            })
    }

    async fn quote(&self, name: &str) -> Result<Quote, Error> {
        let v = self
            .call(
                self.http
                    .post(format!("{}/domain/renew/{name}", self.config.url))
                    .json(&json!({"cost": 0, "dryRun": true})),
                &format!("renewal quote for {name}"),
            )
            .await?;
        let cost = number(&v["cost"]).ok_or_else(|| {
            Error::retry(format!(
                "Porkbun (renewal quote for {name}): no cost in the answer"
            ))
        })?;
        Ok(Quote {
            cost,
            years: number(&v["duration"]).map_or(1, |d| d as u32),
            would_succeed: v["wouldSucceed"].as_bool().unwrap_or(true),
            message: v["message"].as_str().unwrap_or("").to_owned(),
        })
    }
}

/// Porkbun's error message from an error body (`{"code": ..., "message": ...}` and maybe a
/// `next_action.hint`), else the body itself, shortened.
fn message(body: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        let b = body.trim();
        return if b.is_empty() {
            "(no message)".into()
        } else {
            b.chars().take(300).collect()
        };
    };
    let mut m = v["message"].as_str().unwrap_or("").trim().to_owned();
    if let Some(c) = v["code"].as_str().filter(|c| !c.is_empty()) {
        m = if m.is_empty() {
            c.to_owned()
        } else {
            format!("{c}: {m}")
        };
    }
    if let Some(h) = v["next_action"]["hint"].as_str().filter(|h| !h.is_empty()) {
        m = format!("{m} ({h})");
    }
    if m.is_empty() {
        v.to_string().chars().take(300).collect()
    } else {
        m
    }
}

/// A JSON number, or a string holding one (Porkbun sends both).
fn number(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// `2027-02-02 13:14:15` (Porkbun) as `2027-02-02`.
pub fn day(s: &str) -> Option<String> {
    let d = s.trim().get(..10)?;
    let ok = d.char_indices().all(|(i, c)| match i {
        4 | 7 => c == '-',
        _ => c.is_ascii_digit(),
    });
    ok.then(|| d.to_owned())
}

/// The name as Porkbun knows it (lower case, no trailing dot, ASCII: IDNs as `xn--`), or
/// refused: it goes into the URL path.
fn domain_name(name: &str) -> Result<String, Error> {
    let n = name.trim().trim_end_matches('.').to_ascii_lowercase();
    let ok = n.contains('.')
        && n.len() <= 253
        && n.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    if ok {
        Ok(n)
    } else {
        Err(Error::refused(format!(
            "{name:?} is not a domain name (IDNs in their xn-- form)"
        )))
    }
}

/// The Idempotency-Key of a renewal: Porkbun answers a repeat with the same key (for 24 hours)
/// with the first answer instead of renewing again. The price is part of it so a renewal
/// refused for a stale price can be sent again at the new one.
pub fn idempotency_key(name: &str, expires_on: &str, cost: u64) -> String {
    format!("ferrobill-renew:{name}:{expires_on}:{cost}")
}

impl Registrar for Porkbun {
    fn manifest(&self) -> Value {
        json!({"name": "porkbun", "version": env!("CARGO_PKG_VERSION"), "kinds": ["registrar"],
               "registrar_operations": ["domains", "info", "renew"]})
    }

    /// One answer of `POST /domain/listAll` (up to 1000 domains); the cursor is the offset of
    /// the next one.
    async fn domains(&self, r: DomainsRequest) -> Result<DomainsPage, Error> {
        let start: u64 = match r.cursor.as_deref() {
            None | Some("") => 0,
            Some(c) => c
                .parse()
                .map_err(|_| Error::refused(format!("cursor {c:?}: not an offset")))?,
        };
        let v = self
            .call(
                self.http
                    .post(format!("{}/domain/listAll", self.config.url))
                    .json(&json!({"start": start, "sortName": "domain", "sortDirection": "asc"})),
                "domain list",
            )
            .await?;
        let items = v["domains"].as_array().cloned().unwrap_or_default();
        let domains: Vec<ListedDomain> = items
            .iter()
            .filter_map(|d| {
                Some(ListedDomain {
                    name: d["domain"].as_str()?.trim().to_ascii_lowercase(),
                    expires_on: d["expireDate"].as_str().and_then(day),
                })
            })
            .collect();
        let more = items.len() >= PAGE;
        Ok(DomainsPage {
            domains,
            cursor: more.then(|| (start + items.len() as u64).to_string()),
            more,
        })
    }

    async fn info(&self, r: InfoRequest) -> Result<DomainInfo, Error> {
        let name = domain_name(&r.name)?;
        Ok(DomainInfo {
            expires_on: self.expiry(&name).await?,
            registrar: Some("Porkbun".into()),
        })
    }

    /// Safe to repeat: the expiry date is read first. Already later than the date asked about:
    /// it was renewed (a retry after a lost answer, or renewed elsewhere), so that date is the
    /// answer. Earlier: refused (ferrobill's date is wrong; check before renewing). The same:
    /// the price is quoted (a dry run, nothing charged), checked against `years` and
    /// `max_renewal_cents`, and the renewal sent with an Idempotency-Key made from the domain,
    /// date and price, so a repeat within 24 hours gets the first answer and is not charged
    /// again; after that the first check finds the new date.
    async fn renew(&self, r: RenewRequest) -> Result<RenewAnswer, Error> {
        let name = domain_name(&r.name)?;
        if r.years == 0 {
            return Err(Error::refused("years: at least 1"));
        }
        if day(&r.expires_on).as_deref() != Some(r.expires_on.as_str()) {
            return Err(Error::refused(format!(
                "expires_on {:?}: not YYYY-MM-DD",
                r.expires_on
            )));
        }
        let current = self.expiry(&name).await?;
        if current > r.expires_on {
            return Ok(RenewAnswer {
                expires_on: current,
            });
        }
        if current < r.expires_on {
            return Err(Error::refused(format!(
                "{name} expires on {current} at Porkbun, not {}: check the domain before renewing",
                r.expires_on
            )));
        }

        let q = self.quote(&name).await?;
        if q.years != r.years {
            return Err(Error::refused(format!(
                "Porkbun renews {name} for the registry minimum only ({} year(s)), not {}",
                q.years, r.years
            )));
        }
        if !q.would_succeed {
            return Err(Error::refused(format!(
                "Porkbun would refuse the renewal of {name}: {}",
                if q.message.is_empty() {
                    "no reason given"
                } else {
                    &q.message
                }
            )));
        }
        if let Some(max) = self.config.max_renewal_cents
            && q.cost > max
        {
            return Err(Error::refused(format!(
                "renewing {name} costs {} US cents, over PORKBUN_MAX_RENEWAL_CENTS ({max})",
                q.cost
            )));
        }

        let v = self
            .call(
                self.http
                    .post(format!("{}/domain/renew/{name}", self.config.url))
                    .header(
                        "Idempotency-Key",
                        idempotency_key(&name, &r.expires_on, q.cost),
                    )
                    .json(&json!({"cost": q.cost})),
                &format!("renew {name}"),
            )
            .await?;
        tracing::info!(domain = %name, years = q.years, cents = q.cost, from = %current,
            order = %v["orderId"], "renewed at Porkbun");

        if let Some(d) = v["expirationDate"].as_str().and_then(day)
            && d > r.expires_on
        {
            return Ok(RenewAnswer { expires_on: d });
        }
        // No new date in the answer: read it.
        let d = self.expiry(&name).await?;
        if d > r.expires_on {
            Ok(RenewAnswer { expires_on: d })
        } else {
            Err(Error::retry(format!(
                "Porkbun renewed {name} but still shows it expiring on {d}; ask again later \
                 (it won't be renewed twice)"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_names_numbers_and_messages() {
        assert_eq!(day("2027-02-02 13:14:15").as_deref(), Some("2027-02-02"));
        assert_eq!(day("2027-02-02").as_deref(), Some("2027-02-02"));
        assert_eq!(day("02-Feb-2027"), None);
        assert_eq!(domain_name("Example.COM.").unwrap(), "example.com");
        for bad in [
            "com",
            "a/b.com",
            "a..com",
            "-a.com",
            "a.com?x=1",
            "bücher.de",
        ] {
            assert!(matches!(domain_name(bad), Err(Error::Refused(_))), "{bad}");
        }
        assert_eq!(number(&json!(1099)), Some(1099));
        assert_eq!(number(&json!("1099")), Some(1099));
        assert_eq!(number(&json!(null)), None);
        assert_eq!(
            message(
                r#"{"status":"ERROR","code":"INSUFFICIENT_FUNDS","message":"Not enough credit","next_action":{"type":"add_funds","hint":"Top up"}}"#
            ),
            "INSUFFICIENT_FUNDS: Not enough credit (Top up)"
        );
        assert_eq!(message("  oops "), "oops");
        assert_eq!(message(""), "(no message)");
        assert_eq!(
            idempotency_key("a.com", "2027-02-02", 1099),
            "ferrobill-renew:a.com:2027-02-02:1099"
        );
    }

    #[test]
    fn manifest() {
        let p = Porkbun::new(Config::new(LIVE, "pk1_x", "sk1_y")).unwrap();
        assert_eq!(p.manifest()["name"], "porkbun");
        assert_eq!(p.manifest()["kinds"], json!(["registrar"]));
        assert_eq!(
            p.manifest()["registrar_operations"],
            json!(["domains", "info", "renew"])
        );
    }

    /// Read-only, against the live API (nothing is renewed or charged: the listing, domain
    /// details and a renewal quote, which is a dry run):
    /// `PORKBUN_API_KEY=... PORKBUN_SECRET_API_KEY=... cargo test -p ferrobill-porkbun
    /// live_read_only -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn live_read_only() {
        let p = Porkbun::new(Config::new(
            std::env::var("PORKBUN_URL").unwrap_or_else(|_| LIVE.into()),
            std::env::var("PORKBUN_API_KEY").expect("PORKBUN_API_KEY"),
            std::env::var("PORKBUN_SECRET_API_KEY").expect("PORKBUN_SECRET_API_KEY"),
        ))
        .unwrap();
        let page = p.domains(DomainsRequest::default()).await.unwrap();
        println!("{} domains, more: {}", page.domains.len(), page.more);
        for d in &page.domains {
            println!("  {} expires {:?}", d.name, d.expires_on);
        }
        if let Some(d) = page.domains.first() {
            let i = p
                .info(InfoRequest {
                    name: d.name.clone(),
                })
                .await
                .unwrap();
            println!("{}: expires {}", d.name, i.expires_on);
            if let Some(listed) = &d.expires_on {
                assert_eq!(&i.expires_on, listed);
            }
            match p.quote(&d.name).await {
                Ok(q) => println!("{}: renewal quote {q:?}", d.name),
                Err(e) => println!("{}: renewal quote refused: {e}", d.name),
            }
        }
        let e = p
            .info(InfoRequest {
                name: "ferrobill-not-a-domain-here-0.com".into(),
            })
            .await
            .unwrap_err();
        println!("unknown domain: {e}");
        assert!(matches!(e, Error::Refused(_)), "{e}");
    }
}
