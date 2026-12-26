# Backend Wallet Login (SEP-10)

This guide describes the backend endpoints that implement wallet-based authentication using [SEP-10](https://github.com/stellar/stellar-protocol/blob/master/ecosystem/sep-0010.md). It is aimed at frontend developers integrating Freighter, Albedo, or Lobstr.

The flow is:

1. Request a challenge transaction for the user's Stellar account.
2. Sign the challenge with the wallet.
3. Submit the signed challenge to receive an access token and a refresh token.
4. Use the access token on authenticated requests, and refresh it before it expires.

---

## Sequence Diagram

```mermaid
sequenceDiagram
    autonumber
    participant FE as Frontend (Freighter / Albedo / Lobstr)
    participant BE as Backend (src/app.ts)
    participant SEP as SEP-10 Service (src/services/sep10.ts)

    FE->>BE: GET /auth?account=G...
    BE->>SEP: buildChallenge(account)
    SEP-->>BE: challenge XDR (unsigned)
    BE-->>FE: 200 { transaction, networkPassphrase }

    Note over FE: Sign the challenge transaction<br/>with the wallet (signTransaction)

    FE->>BE: POST /auth { transaction, account }
    BE->>SEP: verifyChallenge(transaction, account)
    alt valid signature & account match
        SEP-->>BE: verified
        BE-->>FE: 200 { token, refreshToken, expiresIn }
    else invalid / expired / replayed
        BE-->>FE: 401 { error: "challenge_expired" | ... }
    end

    Note over FE: Use token in Authorization: Bearer <token>

    FE->>BE: POST /auth/refresh { refreshToken }
    alt refresh token valid
        BE-->>FE: 200 { token, refreshToken, expiresIn }
    else invalid / expired
        BE-->>FE: 401 { error: "invalid_refresh_token" }
    end
```

---

## Endpoints

### 1. `GET /auth?account=<G...>`

Issues a SEP-10 challenge transaction for the given Stellar account. The transaction is unsigned; the client must sign it with the wallet.

**Request**

```bash
curl -s "https://api.example.com/auth?account=GABCD...XYZ"
```

**Response `200 OK`**

```json
{
  "transaction": "AAAAAgAAAAB...base64-xdr...",
  "networkPassphrase": "Test SDF Network ; September 2015"
}
```

**Validation errors (`400 Bad Request`)**

| Error | Meaning |
| --- | --- |
| `missing_account` | The `account` query parameter is absent. |
| `invalid_account` | The `account` value is not a valid Stellar public key. |

---

### 2. `POST /auth`

Verifies the signed challenge and, on success, returns an access token and a refresh token.

**Request**

```bash
curl -s -X POST "https://api.example.com/auth" \
  -H "Content-Type: application/json" \
  -d '{
    "transaction": "AAAAAgAAAAB...signed-base64-xdr...",
    "account": "GABCD...XYZ"
  }'
```

**Response `200 OK`**

```json
{
  "token": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9...",
  "refreshToken": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9...",
  "expiresIn": 900
}
```

`expiresIn` is the access token lifetime in seconds (see [Token Lifetimes](#token-lifetimes)).

**Validation errors (`400 Bad Request`)**

| Error | Meaning |
| --- | --- |
| `missing_transaction` | The `transaction` field is absent. |
| `missing_account` | The `account` field is absent. |
| `invalid_account` | The `account` value is not a valid Stellar public key. |

**Authentication errors (`401 Unauthorized`)**

| Error | Meaning |
| --- | --- |
| `invalid_challenge` | The transaction is malformed or is not a valid SEP-10 challenge. |
| `challenge_expired` | The challenge's time bounds have passed; request a new one. |
| `challenge_replayed` | The challenge has already been used; request a new one. |
| `account_mismatch` | The challenge's source account does not match the submitted `account`. |
| `bad_signature` | The transaction signature could not be verified against the account. |

---

### 3. `POST /auth/refresh`

Exchanges a valid refresh token for a new access token (and a new refresh token).

**Request**

```bash
curl -s -X POST "https://api.example.com/auth/refresh" \
  -H "Content-Type: application/json" \
  -d '{
    "refreshToken": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9..."
  }'
```

**Response `200 OK`**

```json
{
  "token": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9...",
  "refreshToken": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9...",
  "expiresIn": 900
}
```

**Validation errors (`400 Bad Request`)**

| Error | Meaning |
| --- | --- |
| `missing_refresh_token` | The `refreshToken` field is absent. |

**Authentication errors (`401 Unauthorized`)**

| Error | Meaning |
| --- | --- |
| `invalid_refresh_token` | The refresh token is malformed, expired, or otherwise invalid. |

---

## Refresh-token transport: body vs cookie

`REFRESH_TOKEN_TRANSPORT` chooses how the refresh token travels between the
backend and its clients. The access token is always returned in the JSON body
and sent as `Authorization: Bearer <token>`.

### Body mode (default, `REFRESH_TOKEN_TRANSPORT=body`)

The behaviour described above: `POST /auth` and `POST /auth/refresh` return
`refreshToken` in the JSON body, and the client sends it back as
`{ "refreshToken": "..." }`. Use this for wallets, native apps and
server-to-server clients, which can keep the token in OS-protected storage.

**Trade-off:** a browser app has to keep the token in JavaScript-reachable
storage (`localStorage` / `sessionStorage` / memory), so any XSS on the
frontend can steal a credential that is valid for up to 7 days.

### Cookie mode (`REFRESH_TOKEN_TRANSPORT=cookie`)

For browser frontends. On `POST /auth` and `POST /auth/refresh` the server
sends:

```
Set-Cookie: sc_rt=<token>; HttpOnly; Secure; SameSite=Strict; Path=/auth; Max-Age=<refreshExpiresIn>
Cache-Control: no-store
```

and **omits `refreshToken` from the JSON body** (`token`, `expiresIn` and
`refreshExpiresIn` are still returned).

- `POST /auth/refresh` reads the `sc_rt` cookie when present. Without a cookie
  it falls back to a body `refreshToken`, so non-browser clients keep working
  (they receive their next token in the cookie, not the body).
- `POST /auth/logout` revokes the presented refresh token (cookie or body) and
  clears the cookie (`Max-Age=0`). It always answers `204`, even for an unknown
  or already-revoked token.
- Requests authenticated by the cookie (`/auth/refresh`, `/auth/logout`) must
  pass CSRF checks, or they get `403`:
  - header `X-Requested-With: scoutchain`, else `csrf_header_required`;
  - an `Origin` header listed in `CORS_ORIGINS`, else `origin_not_allowed`.
- CORS responses to allowed origins carry
  `Access-Control-Allow-Credentials: true`, and preflights allow the
  `X-Requested-With` header by default.
- `CORS_ORIGINS` is required in this mode (startup fails without it), because
  every cookie-authenticated refresh needs an allowed `Origin`.

Browser usage (the cookie is invisible to JavaScript; the browser attaches it):

```js
const res = await fetch("https://api.example.com/auth/refresh", {
  method: "POST",
  credentials: "include",
  headers: { "X-Requested-With": "scoutchain" },
});
const { token, expiresIn } = await res.json();
```

`POST /auth` also needs `credentials: "include"` so the browser stores the
cookie.

**Trade-offs:**

- *XSS:* script cannot read the refresh token, so it cannot be stolen and used
  elsewhere. Injected script can still call `/auth/refresh` from the page while
  it is open, so XSS remains serious, but the damage ends when the tab closes
  or the user logs out.
- *CSRF:* a browser credential sent automatically opens CSRF. `SameSite=Strict`
  keeps the cookie off cross-site requests; the custom header forces a CORS
  preflight that only `CORS_ORIGINS` can pass; the `Origin` check rejects
  anything else. A request that fails these checks is not processed.
- *Deployment:* `Secure` cookies need HTTPS (browsers make an exception for
  `localhost`). `SameSite=Strict` treats the API and frontend as one site only
  when they share a registrable domain (e.g. `app.example.com` and
  `api.example.com`); an API on a different site never receives the cookie.
  `Path=/auth` keeps the cookie off every other API route.
- *Logging:* `Cookie` and `Set-Cookie` headers are redacted from logs.

---

## Error Code Summary

| Error code | HTTP status | Endpoint | Meaning |
| --- | --- | --- | --- |
| `missing_account` | 400 | `GET /auth`, `POST /auth` | Required `account` is missing. |
| `invalid_account` | 400 | `GET /auth`, `POST /auth` | `account` is not a valid Stellar public key. |
| `missing_transaction` | 400 | `POST /auth` | Required `transaction` is missing. |
| `missing_refresh_token` | 400 | `POST /auth/refresh` | Required `refreshToken` is missing. |
| `invalid_challenge` | 401 | `POST /auth` | Transaction is malformed or not a valid SEP-10 challenge. |
| `challenge_expired` | 401 | `POST /auth` | Challenge time bounds have passed. |
| `challenge_replayed` | 401 | `POST /auth` | Challenge has already been consumed. |
| `account_mismatch` | 401 | `POST /auth` | Challenge source account does not match `account`. |
| `bad_signature` | 401 | `POST /auth` | Signature verification failed. |
| `invalid_refresh_token` | 401 | `POST /auth/refresh` | Refresh token is malformed or expired. In cookie mode the cookie is also cleared. |
| `csrf_header_required` | 403 | `POST /auth/refresh`, `POST /auth/logout` | Cookie mode: cookie sent without `X-Requested-With: scoutchain`. |
| `origin_not_allowed` | 403 | any (CORS); `POST /auth/refresh`, `POST /auth/logout` | `Origin` not in `CORS_ORIGINS`, or, in cookie mode, missing on a cookie-authenticated request. |

---

## Token Lifetimes

- **Access token** — short-lived, capped at **15 minutes** (900 seconds). Controlled by `ACCESS_TOKEN_TTL_SECONDS`; values above 900 are clamped to 900. The lifetime is returned to the client as `expiresIn`.
- **Refresh token** — defaults to **7 days**. Used only against `POST /auth/refresh`.

Clients should refresh proactively before `expiresIn` elapses.

### Environment Variables

| Variable | Purpose |
| --- | --- |
| `JWT_SECRET` | Secret used to sign and verify access and refresh tokens. |
| `SEP10_SIGNING_SECRET` | Server keypair secret used to build and sign SEP-10 challenge transactions. |
| `HOME_DOMAIN` | The home domain embedded in the challenge's manage-data operation. |
| `WEB_AUTH_DOMAIN` | The `web_auth_domain` client domain attribute in the challenge. |
| `WEB_AUTH_ENDPOINT` | URL published as `WEB_AUTH_ENDPOINT` in `stellar.toml` (default `https://<WEB_AUTH_DOMAIN>/auth`). See [stellar.toml](DEPLOYMENT.md#stellartoml-sep-1). |
| `STELLAR_NETWORK` | Target network (`testnet` / `pubnet`); determines the network passphrase. |
| `ACCESS_TOKEN_TTL_SECONDS` | Access token lifetime in seconds (capped at 900). |
| `SEP10_CHALLENGE_TTL_SECONDS` | SEP-10 challenge lifetime in seconds, used for both the challenge time bounds and the stored expiry. Integer, 60–900, default 300. Raise it for hardware wallets or mobile deep-link flows. |
| `ADMIN_ADDRESS` | Stellar account granted the `admin` role. |
| `REFRESH_TOKEN_TRANSPORT` | `body` (default) or `cookie`. See [Refresh-token transport](#refresh-token-transport-body-vs-cookie). |
| `CORS_ORIGINS` | Comma-separated browser origins allowed to call the API. Required in cookie mode. |

---

## Role Derivation

The authenticated account's role is derived on each request, in priority order (highest wins):

1. **admin** — the account equals `ADMIN_ADDRESS`.
2. **validator** — the account is a registered validator.
3. **scout** — the account is a registered scout.
4. **player** — the account is a registered player.
5. **unknown** — the account is authenticated but has no assigned role.

---

## Notes

- Always request a fresh challenge for each login attempt; challenges are single-use (`challenge_replayed`).
- Treat `challenge_expired` and `challenge_replayed` as signals to restart the flow from `GET /auth`.
- Treat `invalid_refresh_token` as a signal to log the user out and restart from `GET /auth`.
- Send the access token as `Authorization: Bearer <token>` on authenticated requests.