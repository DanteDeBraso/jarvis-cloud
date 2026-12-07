# Jarvis Cloud

[![CI](https://github.com/DanteDeBraso/jarvis-cloud/actions/workflows/ci.yml/badge.svg)](https://github.com/DanteDeBraso/jarvis-cloud/actions/workflows/ci.yml)

Jarvis Cloud is the self-hosted server behind the Jarvis voice assistant. It provides:

- **Accounts.** Email and password, optional Google sign-in, and open, invite-only or closed registration.
- **An end-to-end encrypted settings vault.** Clients encrypt their settings before upload. The server stores one opaque, versioned blob per account and cannot read it.
- **A tool gateway for the voice assistant.** The assistant can use the tools of your [T3 Code](https://github.com/pingdotgg/t3code) machines and of public MCP servers. Reads run at once. Changes wait for the owner's confirmation.
- **Private network access.** An optional NetBird sidecar connects the service to machines that are not reachable from the internet.
- **An opt-in conversation journal** for studying voice conversations afterwards.

It is one Rust binary ([axum](https://github.com/tokio-rs/axum)) with one SQLite file. It needs no separate database, Redis or queue.

## Contents

- [Architecture](#architecture)
- [Security model](#security-model)
- [Self-hosting](#self-hosting)
- [Configuration](#configuration)
- [API overview](#api-overview)
- [Tool gateway](#tool-gateway)
- [Conversation journal](#conversation-journal)
- [Development](#development)
- [Clients](#clients)
- [License](#license)

## Architecture

```text
 Jarvis Web, Android app
          │ HTTPS
          ▼
 reverse proxy (TLS) ──▶ jarvis-cloud :8080 ──▶ SQLite (/data/jarvis.sqlite3)
                              │
                              ├── HTTPS ──▶ OpenAI Decisions API (tool search, with the user's key)
                              ├── HTTPS ──▶ Google certificates (ID token verification)
                              ├── HTTPS ──▶ public MCP servers
                              └── NetBird tunnel ──▶ T3 Code machines (MCP and orchestration API)
```

- **Process.** A single-threaded Tokio runtime with at most two blocking threads. The service accepts up to 16 requests at once and answers `503 server_busy` beyond that.
- **Storage.** One SQLite connection in WAL mode with `synchronous = FULL`. It holds accounts, session token hashes, vault blobs, Google links, the administrator, the T3 origins the administrator added, and journals. Only one Argon2id verification runs at a time.
- **Memory only.** Tool catalogs, per-conversation references, pending confirmations, Google sign-in nonces and rate-limit counters live in process memory. They are rebuilt or expire after a restart. Run a single replica.
- **TLS.** The binary speaks plain HTTP. Put it behind a reverse proxy that terminates TLS.
- **NetBird sidecar.** The same binary, started with `--netbird-bridge` inside the official NetBird image, runs the NetBird daemon. It shares the service's network namespace and offers a small HTTP API on a Unix socket in a shared volume (`/run/jarvis-netbird/bridge.sock`, mode `0600`, owned by UID 10001). The service container itself needs no extra capabilities.
- **Connection page.** With `JARVIS_PUBLIC_ORIGIN` set, `/` serves a page with the server address and a QR code for the mobile app.

| Path | Purpose |
|---|---|
| `src/main.rs` | Reads the environment, starts the server or the NetBird bridge |
| `src/lib.rs` | Router, accounts, sessions, vault, rate limits |
| `src/cors.rs` | Optional CORS for browser clients |
| `src/google.rs` | Google sign-in and account linking |
| `src/admin.rs` | Administrator claim, T3 origin allow-list, NetBird enrollment |
| `src/netbird.rs` | NetBird bridge and its client |
| `src/t3.rs` | T3 Code orchestration API: pairing, threads, sending messages |
| `src/tools.rs` | Tool gateway (`/v1/tools`) |
| `src/catalog.rs` | Tool definitions and confirmation tiers |
| `src/decide.rs` | Tool search through the OpenAI Decisions API |
| `src/mcp.rs` | Minimal MCP client for Streamable HTTP |
| `src/shape.rs` | Shrinks tool results for a voice model |
| `src/journal.rs` | Conversation journal |
| `src/web.rs`, `src/web/` | Connection page and QR code |
| `tools/journal.py` | Reads journals from the database |

## Security model

This section describes what the code does today.

### Keys are derived on the client

The server never receives the password. The Android app (`VaultCrypto.java`) derives every key on the device, and any other client must do the same to work with existing accounts:

1. `root = PBKDF2-HMAC-SHA256(password, salt = "jarvis-password-v1:" + email, 600000 iterations, 32 bytes)`. The email is trimmed and lowercased first.
2. `proof = HMAC-SHA256(root, "jarvis-login-proof-v1:" + credential_origin)`, sent base64url-encoded without padding. `credential_origin` is the `credential_origin` from `GET /v1/connection`, or the server's own origin when that is `null`. The Android app writes it with a trailing slash, for example `https://jarvis.example.com/`.
3. `vault_key = HMAC-SHA256(root, "jarvis-vault-key-v1")`.
4. The vault blob is `base64url(0x01 || nonce || ciphertext || tag)`. It uses AES-256-GCM with `vault_key`, a random 12-byte nonce, a 16-byte tag and the associated data `"jarvis-vault-v1:" + account_id`.

The proof depends on the credential origin, so the same password gives a different proof for every server. The vault key does not depend on the origin.

### What the server stores and checks

- **Login proofs.** The server accepts only 32-byte proofs. It stores each proof as an Argon2id hash in PHC format with the `argon2` crate defaults (19 MiB memory, 2 iterations, 1 lane) and a random 16-byte salt. Sign-ins with an unknown email are checked against a dummy hash, so they take about as long as real ones.
- **Rate limits.** At most 8 sign-in attempts per email and 120 overall per minute (`429 try_again_later`). One Argon2id operation at a time (`503 auth_busy`).
- **Sessions.** A session token is 32 random bytes, sent as a bearer token. The server stores only its SHA-256 hash. A session lasts 30 days or until `POST /v1/auth/logout` deletes it.
- **Vault.** The server checks only the envelope: version byte `1`, at least 29 bytes decoded, at most 256 KiB encoded. A `revision` counter rejects writes from a client with a stale copy (`409`). The server cannot decrypt the blob.
- **Secrets in the configuration.** The invite code is compared through SHA-256 in constant time. The administrator setup code is kept in memory only as a SHA-256 hash and compared in constant time.
- **Google sign-in.** ID tokens must be RS256-signed by Google's published keys, issued for `JARVIS_GOOGLE_CLIENT_ID` and carry a verified email and a single-use nonce that expires after 5 minutes.
- **No recovery.** The service sends no email and offers no password reset. A forgotten password cannot be recovered, because the vault key comes from it.

### What the server can see

- Email addresses, vault revisions and update times, session expiry times, Google account subjects, and the T3 origins an administrator added.
- **Credentials used for tools.** The vault holds the user's OpenAI API key and the tokens of their T3 Code machines and MCP servers. To use a tool, the client decrypts them locally and sends the ones a request needs in the body of `POST /v1/tools`. The server uses them for that request and never writes them to disk. In memory it keeps only a SHA-256 fingerprint of each endpoint and token, to recognise the cached tool list.
- **The OpenAI key.** For a tool search (`"action": "find"`) the client sends its OpenAI API key as `openai_key`. The server uses it as the bearer token for one call to `POST https://api.openai.com/v1/decisions`. That call carries the names and one-line descriptions of the available tools and the spoken request. The key is neither stored nor logged.
- **Journals.** The client uploads them only when its owner turns recording on. They are stored in plain text.

So the vault is end-to-end encrypted at rest, but using tools means trusting the server you send credentials to. Run your own.

### Outbound connections

- T3 Code machines are contacted only at origins listed in `JARVIS_T3_ORIGINS` or added by the administrator. Plain HTTP is accepted only for private, loopback and CGNAT (`100.64.0.0/10`) addresses, as used inside a NetBird tunnel. Anything else needs HTTPS.
- Other MCP servers must use HTTPS with a public DNS name. IP addresses, `localhost` and single-label names are refused.
- Outbound HTTP clients never follow redirects.

### Voice safety

T3 Code tools that declare themselves read-only run at once. Another MCP server's read-only claim is believed only after the owner allowed that exact definition. Any other tool returns a confirmation that the client must approve with `approve`. The confirmation id works once, within two minutes. Tools that are marked destructive or carry no annotations are flagged for a stronger warning. Tools that are not read-only and whose names contain delete, remove, unlink, merge, destroy, drop, purge, revoke, uninstall or reset stay blocked unless the client lists them in `allow` as `name@hash`. So do the T3 tools that link a machine or change its settings. The hash covers the tool definition, so a changed definition needs a new allowance.

### Browser access

CORS is off unless `JARVIS_WEB_ORIGINS` lists origins. Only exact listed origins get CORS headers. Credentials are never allowed, because clients authenticate with bearer tokens, not cookies.

## Self-hosting

Whatever the deployment, keep these in mind:

- Serve the service over HTTPS. The Android app connects only over HTTPS. Plain HTTP on localhost is meant for testing the API from a development machine or behind an HTTPS proxy.
- Keep `/data` on a persistent volume and run a single replica. The container runs as UID/GID `10001:10001`. With a bind mount, make the directory writable for that UID.
- The default registration mode is `closed`. See [Registration](#registration).
- The image checks `GET /healthz` itself. External health checks can use the same path on port `8080`.

### Docker

```sh
docker build -t jarvis-cloud .
docker run -d --name jarvis-cloud --restart unless-stopped \
  -p 127.0.0.1:8080:8080 -v jarvis-data:/data \
  -e JARVIS_REGISTRATION=invite \
  -e JARVIS_INVITE_CODE="$(openssl rand -hex 24)" \
  -e JARVIS_PUBLIC_ORIGIN=https://jarvis.example.com \
  jarvis-cloud
curl --fail http://127.0.0.1:8080/healthz
```

Point your reverse proxy at `127.0.0.1:8080`. Keep the invite code: people need it to create an account.

### Docker Compose with NetBird

`compose.netbird.yml` runs the service together with the NetBird sidecar, so the service can reach T3 Code machines in a private NetBird network. The host must provide `/dev/net/tun`. The `netbird` service gets `NET_ADMIN`, `SYS_ADMIN` and `SYS_RESOURCE` and uses the network namespace of `jarvis`.

```sh
cat > .env <<EOF
JARVIS_REGISTRATION=invite
JARVIS_INVITE_CODE=$(openssl rand -hex 24)
JARVIS_ADMIN_SETUP_CODE=$(openssl rand -hex 24)
JARVIS_PUBLIC_ORIGIN=https://jarvis.example.com
EOF
docker compose -f compose.netbird.yml up -d --build
```

The file only exposes port `8080` to other containers. Attach your reverse proxy to the same Docker network, or publish the port from the `jarvis` service in a `compose.override.yml`, for example `ports: ["127.0.0.1:8080:8080"]`. The stack starts with an empty origin list and with NetBird not enrolled. Follow [NetBird and T3 Code](#netbird-and-t3-code) to connect it. When you update the stack, keep the `jarvis-data` and `netbird-state` volumes.

The compose file sets `NB_LAZY_CONN=off` for the NetBird client, so tunnels to the machines stay open. Reopening an idle tunnel takes about five seconds, and the service waits three seconds for a connection.

### Coolify

Coolify is one way to run either variant. The repository root is the service root.

**Dockerfile only:**

1. Create an application from this repository with the **Dockerfile** build pack. Base directory `/`, Dockerfile `/Dockerfile`.
2. Set the HTTPS domain and container port `8080`. Coolify's proxy terminates TLS.
3. Add a persistent volume mounted at `/data` and keep a single replica.
4. Set `JARVIS_REGISTRATION=invite` and `JARVIS_INVITE_CODE` as runtime variables. Generate the code with `openssl rand -hex 24`, for example. It must be at least 16 characters long.
5. Set `JARVIS_PUBLIC_ORIGIN` to the HTTPS address of the service, without a path, query or fragment.
6. Deploy and check `https://<domain>/healthz`. If you configure a Coolify health check, use path `/healthz` and port `8080`.

**With NetBird:**

1. Create a resource with the **Docker Compose** build pack. Base directory `/`, compose file `/compose.netbird.yml`.
2. Assign the HTTPS domain to the `jarvis` service with internal port `8080`.
3. Set `JARVIS_ADMIN_SETUP_CODE` as a runtime variable, and for invite-only registration a separate `JARVIS_INVITE_CODE`. `NETBIRD_MANAGEMENT_URL` optionally sets the default NetBird management address offered in the enrollment form.
4. Deploy, then follow [NetBird and T3 Code](#netbird-and-t3-code).

Coolify documentation: [Dockerfile](https://coolify.io/docs/applications/builds/dockerfile), [volumes](https://coolify.io/docs/core/persistent-storage/storage-mounts/volume-mounts), [health checks](https://coolify.io/docs/applications/configuration/health-checks), [networking](https://coolify.io/docs/core/networking-in-coolify).

### Connecting a client

Open the connection page at the server address. It shows the address and a QR code that contains only that address. In the Android app, open **Settings → Jarvis Cloud → Scan QR code**, scan it, then sign in or create an account with the invite. Jarvis Web asks for the server address. Its origin must be listed in [`JARVIS_WEB_ORIGINS`](#configuration).

### Registration

`JARVIS_REGISTRATION` controls who can create accounts:

- `closed` (default): nobody. Existing accounts keep working.
- `invite`: anyone with `JARVIS_INVITE_CODE`. The invite is needed only to create the account. Later sign-ins need only the email and password.
- `open`: anyone who can reach the server.

You can switch to `open` for self-service sign-up, or back to `closed` once the accounts you need exist. The email is only a sign-in identifier. The service sends no email and has no password reset.

### Administrator

The administrator manages the T3 origin allow-list and NetBird enrollment.

1. Set `JARVIS_ADMIN_SETUP_CODE` (32–256 printable ASCII characters, for example from `openssl rand -hex 24`).
2. Sign in to a client with your Jarvis account and claim the administrator role with that code. In the Android app: **Settings → Jarvis account → Network administration → Become administrator**. The client calls `POST /v1/admin/claim`.
3. The code works only while no administrator exists. The first account that claims it becomes the administrator, and that binding is stored in SQLite.

### NetBird and T3 Code

The client talks to Jarvis Cloud over HTTPS. Jarvis Cloud forwards requests to a running T3 Code instance at its address in the private network. When the chosen thread uses Codex with a ChatGPT sign-in, the work runs on that machine under its account.

1. In NetBird, put the T3 machines in a group, for example `t3-machines`. Create a one-off setup key that adds Jarvis to a group such as `jarvis-cloud`, and allow TCP from that group to `t3-machines` on the T3 port. On each machine, T3 Code must listen on its NetBird address or on an interface reachable through it.
2. Deploy with `compose.netbird.yml` and `JARVIS_ADMIN_SETUP_CODE`, and claim the administrator role as described above.
3. In the client's network administration (Android: **Connect NetBird**), enter the one-off setup key. For self-hosted NetBird, also enter its HTTPS management address. The bridge passes the key to the local NetBird client on stdin and enrolls with `--disable-dns --block-inbound --disable-server-routes`. NetBird keeps the enrolled peer in the `netbird-state` volume.
4. Add each T3 address with its port (Android: **Add T3 address**), for example `http://100.90.0.12:3773`. Jarvis checks that T3 Code with orchestration protocol 2 answers at `/.well-known/t3/environment` and stores the address in SQLite.

Use plain HTTP only for private IP addresses inside the tunnel, and HTTPS with a trusted certificate for DNS names. The compose file turns off NetBird's DNS management, so use the peer IP or a name that already resolves inside the container. Addresses carry no path, query or credentials. `JARVIS_T3_ORIGINS` remains a way to fix addresses at deploy time; fixed addresses cannot be removed from a client. Without NetBird, you can use the plain Dockerfile with `JARVIS_ADMIN_SETUP_CODE` and manage addresses the same way, as long as the network already routes to the machines.

**Tokens for a machine.** Each user connects a machine in their own client with two T3 Code session tokens, issued on the machine:

```sh
# Tool token: MCP access for the tool gateway
t3 auth session issue --subject mcp-client --scope orchestration:read --scope orchestration:operate \
  --ttl 1825d --label 'Jarvis tools' --token-only
# Send token: sends messages to threads as the user
t3 auth session issue --scope orchestration:read --scope orchestration:operate \
  --ttl 1825d --label 'Jarvis send' --token-only
```

The tokens last five years and can be revoked on the machine with `t3 auth session revoke`. For read-only access, keep only `--scope orchestration:read` in the first command and skip the second. Clients keep the tokens in the encrypted vault. This was tested with T3 Code 0.1.11.

Upstream documentation: [NetBird in Docker](https://docs.netbird.io/get-started/install/docker), [T3 Code remote access](https://github.com/pingdotgg/t3code/blob/main/docs/user/remote-access.md).

### Google sign-in

1. In one Google Auth Platform project, create a **Web** OAuth client and, for the Android app, an **Android** client. The Android client uses package `dev.jarvis.companion` and the SHA-1 of the Play App Signing certificate. A browser client that offers Google sign-in must have its origin listed under the Web client's authorized JavaScript origins.
2. Put the Web client ID in `JARVIS_GOOGLE_CLIENT_ID`. No client secret is needed.
3. While the app is in testing mode, add the Google accounts that may sign in to **Test users**.

The password still matters with Google sign-in, because it decrypts the vault. A new account created through Google sets its password during registration, and the server checks the invite according to the registration mode. Such an account signs in only through Google. To link Google to an existing account, sign in with the password and link a Google account with the same email (`POST /v1/auth/google/exchange` with the session token). Both methods then work.

### Backups

Back up the SQLite database in `/data` (`jarvis.sqlite3` with its `-wal` and `-shm` files). Snapshot the volume while the service is stopped, or take a consistent online copy through the SQLite backup API, for example `sqlite3 /data/jarvis.sqlite3 ".backup /backup/jarvis.sqlite3"` from a container that mounts the volume. Make a backup before changing the volume or moving the server. With NetBird, also keep the `netbird-state` volume, or enroll again with a new setup key.

When you move the server, keep the HTTPS address that clients use for sign-in, or set up both domains as described below.

### Changing the domain

The login proof is bound to the credential origin (see [Security model](#security-model)), so a new domain alone would make every password fail. To move to a new domain:

1. Point both the old and the new domain at the same service.
2. Set `JARVIS_PUBLIC_ORIGIN` to the new HTTPS origin and `JARVIS_CREDENTIAL_ORIGIN` to the old one.

`GET /v1/connection` then reports both. The Android app checks that the old origin confirms the move: its `/v1/connection` must report the new `public_origin` and the same `credential_origin`. It then keeps deriving the proof for the old origin. Keep the old domain for as long as clients may connect to it.

## Configuration

`main.rs` reads these variables. For the variables whose default is "none", an empty value counts as unset. An empty `JARVIS_REGISTRATION` stops startup.

| Variable | Default | Meaning |
|---|---|---|
| `JARVIS_LISTEN` | `127.0.0.1:8080` (image: `0.0.0.0:8080`) | Address and port to listen on |
| `JARVIS_DB` | `jarvis.sqlite3` (image: `/data/jarvis.sqlite3`) | SQLite database path |
| `JARVIS_REGISTRATION` | `closed` | `open`, `invite` or `closed`. Any other value stops startup |
| `JARVIS_INVITE_CODE` | none | Required with `invite`, at least 16 bytes |
| `JARVIS_PUBLIC_ORIGIN` | none | Public HTTPS origin without a path. Turns on the connection page and is reported by `/v1/connection` |
| `JARVIS_CREDENTIAL_ORIGIN` | none (the server's own origin) | Origin that clients derive login proofs for. Set it to the old origin after a [domain change](#changing-the-domain) |
| `JARVIS_GOOGLE_CLIENT_ID` | none (Google sign-in off) | Google OAuth Web client ID, ending in `.apps.googleusercontent.com` |
| `JARVIS_ADMIN_SETUP_CODE` | none (no administrator claim) | 32–256 printable ASCII characters. Lets the first account that presents it become administrator |
| `JARVIS_T3_ORIGINS` | none | Comma-separated T3 Code origins allowed at deploy time. HTTP only for private, loopback and CGNAT addresses |
| `JARVIS_NETBIRD_SOCKET` | none (NetBird management off) | Unix socket of the NetBird bridge. `compose.netbird.yml` sets `/run/jarvis-netbird/bridge.sock` |
| `JARVIS_WEB_ORIGINS` | none (no CORS headers) | Comma-separated exact origins of browser clients. See below |

**`JARVIS_WEB_ORIGINS`.** Each entry is an origin (`scheme://host[:port]`) with no path, query, fragment or credentials. Entries must use `https`. The only exceptions are `http://localhost` and `http://127.0.0.1` on any port, for development. Entries are matched exactly against the browser's `Origin` header after normalisation: lowercase host, no default port, no trailing slash. Listed origins may use `GET`, `POST`, `PUT`, `DELETE` and `OPTIONS` with the `authorization` and `content-type` headers. Preflights may be cached for 10 minutes. Responses to listed origins carry the CORS headers, errors included. An invalid entry stops startup. Example: `JARVIS_WEB_ORIGINS=https://web.jarvis.example.com,http://localhost:5173`.

Invalid values for `JARVIS_PUBLIC_ORIGIN`, `JARVIS_GOOGLE_CLIENT_ID`, `JARVIS_ADMIN_SETUP_CODE`, `JARVIS_T3_ORIGINS` and `JARVIS_INVITE_CODE` also stop startup.

The NetBird bridge (`jarvis-cloud --netbird-bridge`, the `netbird` service in the compose file) reads `JARVIS_NETBIRD_SOCKET` (default `/run/jarvis-netbird/bridge.sock`) and `NB_MANAGEMENT_URL` (default `https://api.netbird.io:443`), the management address offered when the client leaves it empty. The compose file fills `NB_MANAGEMENT_URL` from `NETBIRD_MANAGEMENT_URL`.

## API overview

All endpoints take and return JSON. Errors look like `{"error": "code"}` with a matching HTTP status. Authenticated endpoints expect `Authorization: Bearer <session token>`. Request bodies are limited to 257 KiB, or 1 MiB for the journal.

| Method and path | Auth | Purpose |
|---|---|---|
| `GET /healthz` | — | Liveness, empty `200` |
| `GET /v1/connection` | — | `service`, `registration`, `credential_origin`, `public_origin`, `google_client_id` |
| `POST /v1/auth/register` | — | `{email, proof, invite?}` → `201` session `{account_id, email, token, expires_at}` |
| `POST /v1/auth/login` | — | `{email, proof}` → session |
| `POST /v1/auth/logout` | Bearer | Revokes the current session, `204` |
| `GET /v1/account` | Bearer | `{google_linked, administrator, claim_available}` |
| `GET /v1/vault` | Bearer | `{revision, blob}`. `blob` is `null` before the first upload |
| `PUT /v1/vault` | Bearer | `{revision, blob}` with the revision the client last saw → `200`, or `409` with the current vault |
| `POST /v1/auth/google/nonce` | — | Single-use nonce and the Google client ID |
| `POST /v1/auth/google/exchange` | Optional | `{nonce, id_token}`. With a session it links Google to that account. Without one it returns a ticket for `finish` |
| `POST /v1/auth/google/finish` | — | `{ticket, proof, invite?}` → session |
| `GET`, `POST`, `DELETE /v1/journal` | Bearer | Journal summary, upload, delete all |
| `POST /v1/tools` | Bearer | [Tool gateway](#tool-gateway) |
| `POST /v1/t3` | Bearer | Direct T3 Code actions on an allowed origin: `pair`, `threads`, `status`, `send` |
| `GET /v1/admin` | Bearer | Administrator overview and, for the administrator, the T3 origins |
| `POST /v1/admin/claim` | Bearer | `{setup_code}`, claims the administrator role |
| `POST`, `DELETE /v1/admin/t3` | Administrator | `{origin}`, adds (after probing) or removes a T3 origin |
| `GET`, `POST /v1/admin/netbird` | Administrator | NetBird status. `POST {setup_key, management_url?}` enrolls |

Common errors: `400` for malformed input (`invalid_email`, `invalid_credentials`, `invalid_vault`, …), `401 unauthorized`, `403` for refused registration or missing rights, `409` for conflicts, `429 try_again_later`, `502` for upstream failures, `503 server_busy` or `auth_busy`.

With `JARVIS_PUBLIC_ORIGIN` set, the service also serves the connection page at `/` and its assets under `/connect/`.

## Tool gateway

`POST /v1/tools` gives the voice assistant the tools of connected T3 Code machines over MCP. Clients keep the machine tokens and the OpenAI key in the encrypted vault and send them with each request. The server keeps none of them. Tool lists and conversation memory live in process memory and are rebuilt on the next request. Every machine origin must be allowed through `JARVIS_T3_ORIGINS` or by the administrator.

A request names the sources and the action:

```json
{
  "sources": [{"id": "host-1", "name": "Studio", "kind": "t3", "url": "http://100.90.0.12:3773",
               "token": "<tool token>", "send_token": "<send token>"}],
  "conversation": "<conversation id>",
  "action": "threads",
  "query": "login"
}
```

`kind` is `t3` (default) or `mcp`. For `t3` the URL is the machine's origin, and the gateway uses its `/mcp` endpoint. `allow` optionally lists blocked tools the owner switched on, as `name@hash`.

| Action | What it does |
|---|---|
| `sync` | Reads each machine's tool list and reports what was added, changed or turned off for voice. Also returns linked machines (`sources` with a `through` field) and the project and repository names on each machine (`names`) |
| `threads`, `thread` | Lists the owner's threads on all machines, or the state of one thread with the agent's latest reply (up to 1500 characters; `reply_cut` means the reply is longer) |
| `send` | Prepares a message to a thread. It is sent after confirmation |
| `find` | Picks a tool for the request through the OpenAI Decisions API, with `openai_key`. If the pick is confident and the tool only reads, it runs at once. Otherwise it returns up to three candidates, and `next` says what to do |
| `call` | Calls a tool by name. A change returns a confirmation request |
| `approve` | Runs a confirmed action. The id works once, within two minutes |
| `more` | Continues a long list |

Rules the server applies itself:

- **Names instead of identifiers.** The server resolves a spoken thread or project name on the machines. If several match, it returns the options and does not choose for the user.
- **Short references.** Answers refer to threads and projects as `t1`, `p2`, and to other long identifiers as `#3`. The server accepts these references back in arguments.
- **Confirmation tiers.** A T3 Code tool annotated as read-only runs at once. Everything else needs confirmation. Tools whose names contain delete, merge, unlink, reset and similar verbs, and the T3 tools that link a machine or change its settings, are off until the client lists them in `allow`. The Android app never sends that list, so for voice they are always off. Search never offers them, a direct request for one gets the error `blocked`, and a call by name gets the same error before any question about the machine.
- **No matching tool.** When no tool does what was asked, `find` answers with `next`: work in a project or on a server goes to a coding agent through `threads` and `send`, instead of the nearest tool by meaning. So "check the version on the VPS and redeploy" does not turn into linking a new machine.
- **Compact answers.** A tool result is cut to about 1500 characters: at most five list items and no internal fields.
- **The owner's threads.** Lists and title searches skip helper threads that agents start for themselves. Such a thread is found by its title only when nothing else matches.
- **When a thread was worked on.** T3 Code orders threads by `updatedAt`. For an open thread that date trails the latest work by minutes. For a settled thread it marks the settling or a later housekeeping change, so a week-old thread settled today looks like today's. For recent threads the server therefore reads fifty threads from each machine, reads the time of the latest agent run for settled threads near the top, and sorts by that. It repeats this up to three times, until the first page consists of threads with a known time.
- **A word from the request.** `threads` matches a word in the thread title, in the name of its project, or in the repository of its pull requests. A product name thus leads to its threads, recent ones first. Without matches it searches the conversation text.
- **A project without threads.** If the named project has no threads, the thread list and search cover all projects, and the answer says so in `note`. For other tools, the rule about several matching projects still applies.
- **An unavailable machine.** A machine that did not answer is left alone for a minute and named in `unavailable`. A new conversation starts with `sync`, which asks every machine again.
- **Linked machines.** The server asks each connected machine for `t3_environment_links` and adds machines with status `reachable` as separate sources. A call to such a source goes to the connected machine with its token and an `environmentId` argument, so only tools that accept that argument are available. The link list is cached for ten minutes. A machine whose own `environmentId` matches another machine's link is not added twice. A message to a thread on a linked machine is sent with `t3_thread_send` after confirmation.
- **Machine names.** Part of a name is enough for `machine` if it fits one machine only: "MacBook Air" finds "Alice’s MacBook Air".

Other MCP servers (`"kind": "mcp"`) are accepted only over HTTPS with a public DNS name. The Android app has no screen for them yet.

A limitation of T3 Code 0.1.11: a tool token gets the "with confirmation" level, so MCP cannot change a thread that runs in a wider mode. Sending messages uses the separate send path as the user and is not limited this way.

## Conversation journal

With recording turned on, a client uploads each finished conversation to `POST /v1/journal`. `GET /v1/journal` returns the account's number of conversations and when the latest one started. `DELETE /v1/journal` deletes them all. The server stores each conversation as received, in plain text, in the `journals` table of the same SQLite database. It keeps up to 1 MiB per conversation and the newest 100 conversations per account, for at most 30 days. Uploading a conversation with the same `id` again replaces it.

A journal is JSON with the start time (`started`, milliseconds since the epoch), app version, model and a list of events in `entries`. Each event has `t`, milliseconds since the start, and a kind `k`:

- `user` and `assistant`: what the user and the assistant said.
- `call` and `result`: a tool call by the model and the result it got, with its duration.
- `confirm` and `approval`: a confirmation request and the decision. `voice` in the request says whether spoken consent is enough. `by` in the decision says who decided: `voice`, `phone`, `timeout` or `replaced`.
- `consent` and `consent_refused`: spoken consent the phone accepted or refused, with the words the model heard (`said`), the transcriber's text (`transcribed`) and the reason for a refusal (`not_heard`, `no_words`, `unclear`, `phone_only`, `nothing_waits`).
- `speech_started`, `speech_stopped`, `response_started`, `audio_started`: timestamps for measuring latency.
- `response`: how a model response ended and how many tokens it used.
- `error`, `failure`, `socket_failed`, `calls_dropped`: errors and lost calls.
- `close`: why the conversation ended.

Read journals on a machine with access to the database. `tools/journal.py` needs only Python 3 and opens the database read-only, so it is safe to run next to the live service:

```sh
python3 tools/journal.py /data/jarvis.sqlite3              # list conversations, newest first
python3 tools/journal.py /data/jarvis.sqlite3 last         # the newest conversation, event by event
python3 tools/journal.py /data/jarvis.sqlite3 0b0f6a52     # the conversation whose id starts with this
python3 tools/journal.py /data/jarvis.sqlite3 last --json  # the stored JSON
```

## Development

You need a Rust toolchain (edition 2024, `rust-version` 1.92 or newer; CI uses stable).

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Run the service locally with open registration and a database in the working directory:

```sh
JARVIS_REGISTRATION=open cargo run
curl --fail http://127.0.0.1:8080/healthz
```

To develop a browser client against it, allow the dev server's origin, for example `JARVIS_WEB_ORIGINS=http://localhost:5173`.

The integration tests run the router in process against stand-ins:

- `tests/api.rs`: accounts, vault, invitations, CORS, administrator, NetBird bridge, journal, and the T3 orchestration API.
- `tests/tools.rs`: the tool gateway against stand-in T3 Code machines (MCP over HTTP) and a stand-in Decisions API. `tests/fixtures/t3_tools.json` is a tool list as T3 Code reports it.

CI (`.github/workflows/ci.yml`) runs the three checks above and builds both Docker targets without pushing. See [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request, and [SECURITY.md](SECURITY.md) to report a vulnerability.

## Clients

- **[Jarvis Web](https://github.com/DanteDeBraso/jarvis-web)**: an open-source browser client, served from its own origin. Add that origin to `JARVIS_WEB_ORIGINS`.
- **Jarvis for Android**: the original client. It is not public yet.

A new client must implement the key derivation in [Security model](#security-model) byte for byte, or it cannot sign in to existing accounts or read their vaults.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
