# Porkbun registrar plugin (`ferrobill-porkbun`)

For domains at Porkbun: ferrobill imports the account's domains, reads each domain's expiry date
from Porkbun and renews the ones that are due (their renewal invoice paid, or renewed by hand in
ferrobill). ferrobill never renews a domain by itself, and not at all while its `domain_dry_run`
setting is on. Renewals are paid from the Porkbun account's credit.

Everything is Porkbun's v3 API ([documentation](https://porkbun.com/api/json/v3/documentation),
[spec](https://porkbun.com/api/json/v3/spec)), authenticated with the `X-API-Key` and
`X-Secret-API-Key` headers:

| ferrobill operation | Porkbun |
|---|---|
| `domains` | `POST /domain/listAll` with `start` (up to 1000 domains per call; the cursor is the next offset); each item's `domain` and `expireDate` |
| `info` | `GET /domain/get/{domain}`: `domain.expireDate` |
| `renew` | `GET /domain/get/{domain}`, then `POST /domain/renew/{domain}` with `{"cost": 0, "dryRun": true}` (a quote: nothing charged), then `POST /domain/renew/{domain}` with `{"cost": <quoted cents>}` and an `Idempotency-Key` header |

A renewal is **safe to repeat**: the expiry date is read first. If it is already later than the
date ferrobill asked about, the domain was renewed (a retry after a lost answer, or renewed
elsewhere) and that date is the answer; if it is earlier, the renewal is refused. Only when it is
the same is the price quoted and the renewal sent. The renewal carries
`Idempotency-Key: ferrobill-renew:<domain>:<expires_on>:<cents>`, so Porkbun answers a repeat
within 24 hours with its first answer instead of charging again, even if the plugin restarted in
between; after that the first check finds the new date.

Porkbun renews only for the registry minimum (usually 1 year): a renewal asking for more years
than the quote's `duration` is refused before anything is charged. So is one Porkbun's quote says
would fail (not enough credit, the monthly API spend limit) and, with
`PORKBUN_MAX_RENEWAL_CENTS` set, one that costs more than that.

Errors: no answer, 408, 429, 5xx and the codes `RATE_LIMIT_EXCEEDED`, `COST_MISMATCH` (the price
moved; quoted again on the retry) and a few other transient ones (or Porkbun's `next_action` of
`retry` / `wait_and_retry`) are "retry"; anything else (wrong keys, an unknown domain, API access
off for the domain, `INSUFFICIENT_FUNDS`, `RENEWAL_TOO_SOON`, `VERIFICATION_REQUIRED`) is refused
with Porkbun's code, message and hint.

Tested against a fake Porkbun API (paged listing, info, quotes, renewals, the Idempotency-Key
replay, refusals, error mapping) and **read-only against the live API** (listing, info and a
renewal quote: the ignored `live_read_only` test). A renewal has not been run against the live
API.

## Setting it up

1. At <https://porkbun.com/account/api>: create an API key pair, and switch on **API ACCESS**
   for each domain ferrobill should renew (or "Opt In All Domains"). The account's email address
   and phone number must be verified for renewals (`VERIFICATION_REQUIRED` otherwise), and there
   must be enough account credit (auto top-up is on the same page).
2. Run the image with:
   - `FERROBILL_PLUGIN_SECRET`: the secret ferrobill gave when the plugin was registered
   - `PORKBUN_API_KEY` (`pk1_...`) and `PORKBUN_SECRET_API_KEY` (`sk1_...`)
   - `PORKBUN_URL` (optional): `live` (default, `https://api.porkbun.com/api/json/v3`), `ipv4`
     (`https://api-ipv4.porkbun.com/api/json/v3`) or an API base URL
   - `PORKBUN_MAX_RENEWAL_CENTS` (optional): the most one renewal may cost, in US cents
   - `LISTEN` (default `0.0.0.0:8080`)
3. In ferrobill: register it (`POST /v1/plugins`), check it, then set it as the registrar plugin
   of your Porkbun domains, or import them all from it (`POST /v1/plugins/{id}/import-domains`).

Read-only check against your account (nothing renewed or charged):
`PORKBUN_API_KEY=... PORKBUN_SECRET_API_KEY=... cargo test -p ferrobill-porkbun live_read_only -- --ignored --nocapture`.
