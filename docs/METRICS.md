# Backend Metrics

The backend exposes Prometheus metrics at `GET /metrics` (text exposition format, `src/metrics.ts`).

## Access control

`/metrics` is **disabled (404) unless `METRICS_TOKEN` is set**. When it is set, scrapers must send it as a bearer credential:

```
Authorization: Bearer <METRICS_TOKEN>
```

HTTP Basic auth with the token as the password also works. The token must be at least 24 bytes; the server refuses to start with a shorter one. Query-string tokens are rejected unless `METRICS_ALLOW_QUERY_TOKEN=true` (they can end up in proxy access logs). The token is compared in constant time. Generate one with `openssl rand -hex 32`.

## Metrics

| Metric | Type | Labels | Notes |
| :--- | :--- | :--- | :--- |
| `http_request_duration_seconds` | histogram | `method`, `route`, `status` | `route` is the Express route template (e.g. `/api/players/:playerId`); unmatched paths use `route="unmatched"`, so account ids and scanner URLs never become label values. Health endpoints and `/metrics` itself are not measured. |
| `auth_challenges_issued_total` | counter | – | SEP-10 challenges built by `GET /auth`. |
| `auth_verifications_total` | counter | `result` | `POST /auth`: `ok` or the stable `classifyAuthError` code (`challenge_expired`, `challenge_replayed`, `account_mismatch`, `bad_signature`, `invalid_challenge`, …). |
| `auth_refresh_total` | counter | `result` | `POST /auth/refresh`: `ok`, `invalid_refresh_token` or `error` (unexpected failure). |
| `tokens_revoked_total` | counter | – | Successful `POST /api/admin/tokens/revoke`. |
| `db_query_duration_seconds` | histogram | `model`, `action` | Prisma middleware in `src/db.ts`; raw queries (`$queryRaw`) use `model="raw"`. |
| `process_*`, `nodejs_*` | various | – | `prom-client` default metrics (CPU, memory, GC, event-loop lag). |

## Scrape config

```yaml
scrape_configs:
  - job_name: scoutchain-backend
    metrics_path: /metrics
    scheme: https
    authorization:
      type: Bearer
      credentials_file: /etc/prometheus/secrets/scoutchain-metrics-token
    static_configs:
      - targets: ["api.scoutchain.example:443"]
```

## Suggested alerts

```yaml
groups:
  - name: scoutchain-backend
    rules:
      - alert: AuthVerificationFailureRateHigh
        # More than 20% of SEP-10 verifications failing for 10m: often a broken
        # signing key, wrong network passphrase or clock skew.
        expr: |
          sum(rate(auth_verifications_total{result!="ok"}[5m]))
            / clamp_min(sum(rate(auth_verifications_total[5m])), 1e-9) > 0.2
        for: 10m
        labels: { severity: page }

      - alert: AuthBadSignatureSpike
        expr: sum(rate(auth_verifications_total{result="bad_signature"}[5m])) > 1
        for: 10m
        labels: { severity: warn }

      - alert: RefreshErrors
        expr: sum(rate(auth_refresh_total{result="error"}[5m])) > 0
        for: 5m
        labels: { severity: page }

      - alert: Http5xxRateHigh
        expr: |
          sum(rate(http_request_duration_seconds_count{status=~"5.."}[5m]))
            / clamp_min(sum(rate(http_request_duration_seconds_count[5m])), 1e-9) > 0.05
        for: 5m
        labels: { severity: page }

      - alert: HttpLatencyP95High
        expr: |
          histogram_quantile(0.95,
            sum by (le, route) (rate(http_request_duration_seconds_bucket{route!="unmatched"}[5m]))) > 1
        for: 10m
        labels: { severity: warn }

      - alert: DbLatencyP95High
        # Postgres saturation or connection-pool exhaustion.
        expr: |
          histogram_quantile(0.95,
            sum by (le) (rate(db_query_duration_seconds_bucket[5m]))) > 0.25
        for: 10m
        labels: { severity: page }

      - alert: EventLoopLagHigh
        expr: nodejs_eventloop_lag_seconds > 0.2
        for: 5m
        labels: { severity: warn }
```

Liveness and readiness are served separately at `/healthz` and `/readyz`.
