# Convex admin

The operator screens for a running `convex-server`. It is a separate build from the
public `demo/frontend`. Only the server publishes it, from its `admin_ui_dir`
setting; no Pages workflow does.

| Screen | Reads | Writes |
|---|---|---|
| Runtime | `/api/v1/runtime`, `/api/v1/dependencies`, `/api/v1/runtime/results` | none |
| Reference | `/api/v1/bonds`, `/api/v1/reference/masters/:kind` | `POST /api/v1/reference/transactions`; `PUT /api/v1/reference/calendars` for a calendar |
| Calendars | `/api/v1/reference/masters/calendar`, `.../calendars/holidays`, `.../calendars/proposals` | `PUT /api/v1/reference/calendars`, approve and withdraw |
| Import | none | `POST /api/v1/reference/import` |
| Curves | `/api/v1/curves` | none |
| Overrides | `/api/v1/reference/masters/market_data_set`, `/api/v1/market/overrides?set_id=` | approve and withdraw |
| Sets | `/api/v1/market/sets`, `/api/v1/market/sets/curves` on demand | none |
| Approvals | `/api/v1/approval-policies`, `.../calendars/proposals`, each set's `/api/v1/market/overrides` | approve and withdraw |
| History | `/api/v1/reference/masters/:kind`, `.../masters/versions` | none |
| Books | `/api/v1/books`, its versions and history | none |
| Configuration | history, versions, version diff | validate, stage, activate, rollback |

- **Pending restart:** the runtime and configuration screens compare the
  configuration's active revision with the revision the runtime accepted. A
  restart-required activation commits at once but applies only at the next start,
  and the server never restarts itself.
- **Edits:** an edit opens the current record as a complete reference transaction,
  with its expected version and a fresh idempotency key filled in. The server's
  strict decoder is the only validator, and the page adds no defaults.
- **Calendars and proposals:** a calendar is revised whole through its own route, which
  commits it or proposes it under its rule. A proposal is approved or withdrawn through its
  own kind's route, at its version. The page holds one token: approving under a
  controller's policy takes the controller's token.
- **History:** two versions of one resource diff in the page. Numbers compare as written,
  and a calendar's holidays diff as dates added and removed.
- **Access:** the page calls only its own origin. In required access mode, paste a
  bearer token into the header bar. It stays in page memory: never in storage, the
  URL or a cookie. Reloading the tab forgets it.
- **Showcase:** the public showcase does not ship this app. Its demo profile runs
  without authentication.

## Build and serve

The app is one package of the repository's npm workspace, beside the desk app and
`api-client`, the API client and session both use. From the repository root:

```sh
npm ci
npm run lint -w admin && npm test -w admin && npm run build -w admin   # writes admin/dist
```

Then configure the server and open `http://<host>:<port>/admin/`:

```toml
admin_ui_dir = "<repo>/admin/dist"         # or CONVEX_ADMIN_UI_DIR

[access]
cors_origins = ["http://127.0.0.1:8080"]   # the origin the page is opened from
```

Browsers send the page's origin with its module script and with every write, even
to its own server, and the server admits listed origins only. Startup refuses
`admin_ui_dir` when the directory has no `index.html` or no origin is listed.

## Develop

`npm run dev -w admin` serves on port 3100 and proxies `/api` to `CONVEX_API_URL`, which
defaults to `http://127.0.0.1:8080`. The proxy forwards the page's origin, so list
`http://localhost:3100` in the server's `cors_origins` while developing.
