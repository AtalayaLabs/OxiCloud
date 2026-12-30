# Deployment & Docker

## Docker Image

OxiCloud uses a multi-stage Alpine build producing a **~40 MB** image:

1. **Base** — shared build dependencies (`musl-dev`, `pkgconfig`, `openssl-dev`, `libpq-dev`)
2. **Cacher** — pre-builds the dependency layer for fast rebuilds
3. **Builder** — compiles OxiCloud (`rust:1.94.0-alpine3.23`)
4. **Runtime** — minimal Alpine (`alpine:3.23.3`) with `libgcc`, `ca-certificates`, `libpq`, `tzdata`, `su-exec`

The final image runs as non-root user `oxicloud` (UID/GID 1001 by default — overridable via `PUID`/`PGID`, see [Matching the storage volume's UID/GID](#matching-the-storage-volumes-uidgid) below). Exposed port: **8086**.

## Docker Compose

```yaml
services:
  postgres:
    image: postgres:18.2-alpine3.23
    restart: always
    environment:
      # Overridable via .env; defaults match the historical hardcoded
      # values so `docker compose pull` on an existing deployment is
      # a no-op. See "Postgres credentials and ports" below.
      POSTGRES_USER: ${POSTGRES_USER:-postgres}
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD:-postgres}
      POSTGRES_DB: ${POSTGRES_DB:-oxicloud}
    # Deliberately NO host port mapping. The oxicloud service reaches
    # postgres over the internal bridge network by service name;
    # exposing 5432 to the host binds on 0.0.0.0 and makes the default
    # credentials externally reachable. Local psql / exporters belong
    # in a `docker-compose.override.yml` (gitignored by Compose
    # convention) binding to 127.0.0.1 — see the section below.
    networks:
      - oxicloud
    volumes:
      - pg_data:/var/lib/postgresql/
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U ${POSTGRES_USER:-postgres}"]
      interval: 5s
      timeout: 5s
      retries: 5

  oxicloud:
    image: diocrafts/oxicloud:latest
    restart: always
    build:
      context: .
      dockerfile: Dockerfile
    ports:
      - "8086:8086"
    networks:
      - oxicloud
    env_file:
      - .env
    volumes:
      - storage_data:/app/storage
    depends_on:
      postgres:
        condition: service_healthy

networks:
  oxicloud:
    driver: bridge

volumes:
  pg_data:
  storage_data:
```

This example mirrors the repository's current `docker-compose.yml`. If you deploy from a registry-only setup, you can keep the `image:` line and remove the `build:` stanza.

### Postgres credentials and ports

**Credentials**. The compose file parameterizes the Postgres service's `POSTGRES_USER` / `POSTGRES_PASSWORD` / `POSTGRES_DB` via `.env` with fallback defaults (`postgres` / `postgres` / `oxicloud`) that match the historical hardcoded values — a `docker compose pull` + `up` on an existing deployment is a no-op.

For **new** installs set a strong password BEFORE the first `docker compose up`:

```sh
# in your .env, before first boot
POSTGRES_PASSWORD=$(openssl rand -base64 24)
```

Then update `OXICLOUD_DB_CONNECTION_STRING` and `DATABASE_URL` in the same file to match.

Once the Postgres cluster has been initialized, **changing POSTGRES_USER / POSTGRES_PASSWORD / POSTGRES_DB in the env has no effect** — the Postgres image honors them only on `initdb` against an empty data dir. Changing them later is a role / password rename inside the running cluster:

```sh
# Rotate the password on an existing cluster:
docker compose exec postgres \
    psql -U postgres -d oxicloud -c "ALTER USER postgres WITH PASSWORD 'new-strong-password'"
# Then update POSTGRES_PASSWORD + OXICLOUD_DB_CONNECTION_STRING + DATABASE_URL
# in .env and `docker compose up -d` to reload the oxicloud service with the
# new string. (POSTGRES_PASSWORD in the Postgres service env is used by
# `pg_isready` for the healthcheck only; the role password lives in the
# cluster.)
```

**Ports**. The committed compose file does NOT map Postgres's port 5432 to the host — the `oxicloud` service reaches `postgres` through Docker's internal bridge network by service name, which is enough for every production use case. Binding 5432 to the host (and especially to `0.0.0.0:5432`, which `ports: "5432:5432"` does by default) would make a weak default password externally reachable; the omission is deliberate.

**For dev / ops that need local `psql`**, add a `docker-compose.override.yml` beside the main compose file. Compose auto-loads it on every `docker compose` command, and the file is gitignored by convention — your overrides never leak into commits:

```yaml
# docker-compose.override.yml — bind 5432 to 127.0.0.1 so only
# host-local tools reach it. Never bind to 0.0.0.0 in a dev override
# unless you intend to accept remote connections.
services:
  postgres:
    ports:
      - "127.0.0.1:5432:5432"
```

Then `psql -h 127.0.0.1 -U ${POSTGRES_USER:-postgres} oxicloud` from the host.

For a Prometheus `postgres_exporter` or similar on the same host, the same override shape applies — bind to `127.0.0.1` and point the exporter at it.

### Matching the storage volume's UID/GID

By default the container runs the application as `oxicloud:oxicloud` (UID/GID **1001:1001**). The entrypoint runs as root on first boot, chowns `/app/storage` + `/app/static` to that user, then drops privileges via `su-exec`.

On NAS deployments the host-side storage dataset is often already owned by a specific non-1001 UID that can't easily be changed (TrueNAS Scale apps run as `568:568`, Synology Container Manager assigns `1026:100`, Unraid uses whatever the share's `nobody:users` mapping says). Mounting such a dataset into `/app/storage` leaves the server unable to write to it — the application exits silently after service initialization and the container restarts in a loop.

Two ways to fix:

**Option 1 — Set `PUID` / `PGID` env vars (recommended)**. The entrypoint rewrites the oxicloud user's UID/GID to match before the chown. Idempotent across reboots.

```yaml
  oxicloud:
    image: diocrafts/oxicloud:latest
    environment:
      PUID: 568          # TrueNAS Scale app UID
      PGID: 568          # TrueNAS Scale app GID
      # … your OXICLOUD_* vars
    volumes:
      - /mnt/pool/oxicloud-data:/app/storage
```

**Option 2 — Use the Docker `user:` directive**. The container starts as the specified UID (not root), the entrypoint sees that and skips both the UID rewrite and the chown — you take responsibility for ensuring the host-side volume is already correctly owned.

```yaml
  oxicloud:
    image: diocrafts/oxicloud:latest
    user: 568:568
    volumes:
      - /mnt/pool/oxicloud-data:/app/storage   # must be chowned 568:568 on the host first
```

`PUID`/`PGID` is the more forgiving path and the one to use unless you have a specific reason to run the container unprivileged from PID 1. The two mechanisms are compatible: if both are set, the Docker `user:` directive wins (the entrypoint runs as that user, skips the UID rewrite).

**Option 3 — Rootless Docker or userns-remap (host-side fix)**. The kernel's user namespaces can map UID 1001 inside the container to an arbitrary host UID without the container knowing. No `PUID`/`PGID` or `user:` directive needed; the baked-in `oxicloud` user at UID 1001 keeps running inside the container, but the host sees whatever UID the mapping decides. This is the "proper" solution when the deployment platform supports it:

```sh
# Rootless Docker — install per https://docs.docker.com/engine/security/rootless/
# then every container's root maps to your user; UID 1001 inside maps to the
# first entry of your /etc/subuid range.
dockerd-rootless-setuptool.sh install

# Or rootful Docker with userns-remap — add to /etc/docker/daemon.json:
#   { "userns-remap": "default" }
# Then restart dockerd. Container UID 1001 maps to a specific host UID
# derived from /etc/subuid for the `dockremap` user.
```

Trade-offs vs. `PUID`/`PGID`:
- Pros: no in-container privilege manipulation, no entrypoint UID rewrite, works with the stock image as-shipped. OS-level isolation is stronger.
- Cons: not available on most NAS products (TrueNAS Scale, Synology, Unraid all ship rootful Docker without userns-remap and don't expose the config). Requires host-side setup. Rootless adds its own quirks (ports <1024, limited cgroups, etc.).

If your platform supports it (standard Linux hosts, Kubernetes with user-namespace pods), use rootless/userns-remap and ignore `PUID`/`PGID`. If you're on a NAS, use `PUID`/`PGID`.

## Kubernetes (Helm)

### Prerequisites
- Kubernetes cluster
- Default StorageClass
- Ingress Controller
- Helm 3+

### Install

```bash
helm upgrade --install oxicloud charts/oxicloud \
  -f charts/oxicloud/values.yaml
```

### Verify

```bash
kubectl get pods -n oxicloud
kubectl logs statefulset/oxicloud -n oxicloud
```

### WOPI Verification

If Collabora/OnlyOffice is enabled:

```bash
kubectl logs statefulset/oxicloud -n oxicloud | grep "WOPI discovery loaded"
```

## Reverse Proxy & Subpath Deployments

**OxiCloud does not terminate TLS itself.** The server speaks plain HTTP on
its listen port and expects a reverse proxy in front to handle HTTPS. For
any internet-facing deployment, running one of the proxies below is the
recommended shape — without it, cookies, DPoP, OIDC callbacks and share
links all travel in clear text.

OxiCloud runs happily behind any reverse proxy (nginx, Apache, Caddy, Traefik).
Two rules apply to every proxy setup:

1. Set `OXICLOUD_BASE_URL` to the public URL (e.g. `https://cloud.example.com`)
   so share links, OIDC callbacks and WOPI URLs are generated correctly, and
   set `OXICLOUD_COOKIE_SECURE=true` when the proxy terminates TLS.
2. Forward `X-Forwarded-Proto` and `X-Forwarded-Host` — the DPoP middleware
   reconstructs the browser-visible URL from them; without them every bound
   request fails with `dpop.verify_failed reason=wrong_htu`.

### Traefik (Docker Compose, same host)

For a deployment where Traefik and OxiCloud run as containers on the same Docker host, the clean shape is a `docker-compose.override.yml` that attaches OxiCloud to Traefik's external network, drops the host port exposure, and adds the router labels. The base `docker-compose.yml` stays untouched.

Prerequisites — created once on the host, outside the compose file:

```sh
# External network Traefik is attached to. Name must match the one
# Traefik's own compose/config uses.
docker network create traefik-net
```

Then alongside OxiCloud's `docker-compose.yml`:

```yaml
# docker-compose.override.yml — gitignored by Compose convention
services:
  oxicloud:
    # The committed compose maps 8086 to the host; with Traefik in
    # front, nothing outside the Docker network should reach OxiCloud
    # directly. `!reset []` REPLACES the base ports list rather than
    # appending (Compose default list behaviour is merge). Needs
    # Compose v2.24+ — see "Postgres credentials and ports" above.
    ports: !reset []

    networks:
      - oxicloud          # base — keep for postgres reachability
      - traefik-net       # add — so Traefik can route to us

    labels:
      - "traefik.enable=true"
      - "traefik.docker.network=traefik-net"
      # Router — adjust the Host rule to your domain and `websecure`
      # to whatever your Traefik calls its TLS entrypoint.
      - "traefik.http.routers.oxicloud-secure.rule=Host(`cloud.example.com`)"
      - "traefik.http.routers.oxicloud-secure.entrypoints=websecure"
      - "traefik.http.routers.oxicloud-secure.tls=true"
      - "traefik.http.routers.oxicloud-secure.tls.certresolver=letsencrypt"
      # Service — the port OxiCloud actually listens on INSIDE the
      # container (`OXICLOUD_SERVER_PORT`), not any host-side port.
      - "traefik.http.services.oxicloud.loadbalancer.server.port=8086"

networks:
  traefik-net:
    external: true
```

OxiCloud-side env (set in your `.env`):

```sh
OXICLOUD_BASE_URL=https://cloud.example.com
# OXICLOUD_COOKIE_SECURE auto-detects from the https:// prefix above —
# no explicit setting needed. See `example.env` for the full
# auto-detect matrix.

# REQUIRED when a reverse proxy sits in front. Without it, OxiCloud
# refuses to honour X-Forwarded-For / X-Forwarded-Proto from Traefik,
# every request looks like it came from the Docker bridge gateway,
# and DPoP breaks with `dpop.verify_failed reason=wrong_htu` because
# the server thinks the scheme is http.
#
# 172.16.0.0/12 is Docker's default bridge-network pool (user-defined
# networks like traefik-net are carved from it). If you pinned a
# narrower subnet with `--subnet=` on `docker network create`, use
# that instead — tighter is better.
OXICLOUD_TRUST_PROXY_CIDR=172.16.0.0/12
```

Traefik-side config needs the matching entrypoint + certresolver. Minimal `traefik.yml`:

```yaml
entryPoints:
  web:
    address: ":80"
    http:
      redirections:
        entryPoint:
          to: websecure
          scheme: https
          permanent: true
  websecure:
    address: ":443"

certificatesResolvers:
  letsencrypt:
    acme:
      email: you@example.com
      storage: /letsencrypt/acme.json
      httpChallenge:
        entryPoint: web

providers:
  docker:
    exposedByDefault: false      # label-opt-in; `traefik.enable=true` above does it
    network: traefik-net
```

Checks after `docker compose up -d`:

```sh
# Container attached to BOTH networks:
docker inspect oxicloud --format '{{range $k,$_ := .NetworkSettings.Networks}}{{$k}} {{end}}'
# Expected: oxicloud traefik-net

# Traefik dashboard (if enabled) shows the router at Host(`cloud.example.com`)
# with TLS resolved via letsencrypt. The service lists one healthy backend
# on 8086.

# End-to-end — a /ready probe over HTTPS:
curl -fsSI https://cloud.example.com/ready
```

Not forwarding `X-Forwarded-Proto` is the usual DPoP footgun (`dpop.verify_failed reason=wrong_htu`). Traefik forwards it by default; verify by hitting `/api/debug/forwarded-headers` once if you suspect a header-stripping intermediate (another proxy in front of Traefik).

WebSocket upgrade (message bus, WOPI, collab) works without any extra labels — Traefik passes `Upgrade: websocket` through natively on any router that matches. Unlike nginx, no `headers`-middleware or `Connection: Upgrade` setting is required.

### Caddy

Caddy is the shortest reverse-proxy config OxiCloud supports — automatic HTTPS via Let's Encrypt is built in, `reverse_proxy` passes `X-Forwarded-*` and handles the WebSocket upgrade without any extra directives. The example below assumes both Caddy and OxiCloud run on the same host (bare-metal binary or systemd service); for a containerized Caddy next to a containerized OxiCloud, the shape is identical to Traefik above — a shared external network, `ports: !reset []` on OxiCloud, and the trust CIDR set to the Docker bridge pool.

`/etc/caddy/Caddyfile`:

```caddy
cloud.example.com {
    reverse_proxy 127.0.0.1:8086
}
```

That is the entire proxy config. The three things that matter — TLS cert, `X-Forwarded-Proto`, WebSocket upgrade — are all defaults, and Caddy renews certs on its own.

OxiCloud-side env (set in your `.env` or systemd unit):

```sh
OXICLOUD_BASE_URL=https://cloud.example.com

# Both services run on the host, so Caddy connects to OxiCloud via
# loopback and the request's source address is 127.0.0.1.
OXICLOUD_TRUST_PROXY_CIDR=127.0.0.0/8
```

Then `systemctl reload caddy` (or `caddy run --config /etc/caddy/Caddyfile` out of a shell). On the first request to `cloud.example.com` Caddy fetches a certificate via the HTTP-01 challenge, serves OxiCloud over HTTPS, and renews on its own — no cert-resolver block, no `certbot` cron, no manual `nginx -s reload` on renewal.

### Serving under a subpath

To serve OxiCloud under a URL prefix instead of a (sub)domain root — e.g.
`https://example.com/oxicloud` — set `OXICLOUD_BASE_PATH=/oxicloud` and include
the prefix in `OXICLOUD_BASE_URL` (`https://example.com/oxicloud`). That is the
whole configuration: the prefix is a runtime setting, so the same binary and the
same frontend build serve any prefix, and changing it is a restart.

The frontend carries no prefix. Its asset URLs are relative and the shell's
`<base href>` anchors them; the server fills that tag in from
`OXICLOUD_BASE_PATH` when it serves `index.html`. A shell built by a frontend
too old to carry the tag fails the boot with a rebuild hint.

The proxy must forward the prefix **unstripped** — the server expects to see
`/oxicloud/...` on the wire:

::: code-group

```nginx [nginx]
location /oxicloud {
    # No trailing slash on either side: the prefix is passed through as-is.
    proxy_pass http://127.0.0.1:8086;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_set_header X-Forwarded-Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    # WebSocket upgrade for /oxicloud/api/rt/ws (message bus)
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    client_max_body_size 0;
}
```

```apache [Apache]
# mod_proxy + mod_proxy_http + mod_proxy_wstunnel
ProxyPreserveHost On
RequestHeader set X-Forwarded-Proto "https"

# WebSocket upgrade (message bus) — upgrade=websocket handles it in-place
ProxyPass        /oxicloud http://127.0.0.1:8086/oxicloud upgrade=websocket
ProxyPassReverse /oxicloud http://127.0.0.1:8086/oxicloud
```

:::

The Caddy equivalent is `handle_path /oxicloud/* { reverse_proxy 127.0.0.1:8086 }` inside the site block; for Traefik, add a `PathPrefix(\`/oxicloud\`)` matcher to the router rule.

Known limitation: RFC 6764 requires the CalDAV/CardDAV **autodiscovery**
endpoints `/.well-known/caldav` and `/.well-known/carddav` at the domain
root, which a subpath deployment cannot own. DAV clients still work when
given the full URL (`https://example.com/oxicloud/caldav/...`); to keep
autodiscovery, have the proxy redirect the two well-known paths to the
prefixed ones.

## Outbound TLS and Trust Store

Every outbound TLS connection OxiCloud makes — to PostgreSQL, SMTP, OIDC providers, webhook endpoints, Azure Blob Storage, S3-compatible storage (AWS, MinIO, Backblaze B2, Cloudflare R2, Wasabi…), WOPI editor discovery (Collabora Online / OnlyOffice), and plugin-manifest HTTP fetches — validates certificates against the **operating system's native trust store**.

OxiCloud does not ship a bundled Mozilla root list. There is no OxiCloud-side CA configuration knob. The trust store is whatever the host OS says it is.

### What this gives you

- **Internal / corporate CAs work out of the box.** Add your CA to the OS trust store once, and OxiCloud trusts it for *every* outbound TLS surface — PG, SMTP, OIDC, webhooks, Azure, S3 — without any OxiCloud configuration change.
- **CA distrust propagates automatically.** When a root CA gets compromised and the OS vendor ships a `ca-certificates` package update marking it distrusted, OxiCloud picks that up on the next process restart. No OxiCloud release required.
- **One trust story across the whole stack.** The CAs trusted by your PG client, your `curl` test, and OxiCloud are the same set — fewer "it works in one place but not the other" mysteries.

### Post-quantum key exchange

HTTPS clients (OIDC, webhooks, WOPI discovery, Azure, S3, plugin HTTP) and SMTP offer the hybrid group `X25519MLKEM768` first, so OxiCloud can reach an identity provider or proxy that requires it. Servers without it still negotiate X25519 or P-256; there is nothing to configure. PostgreSQL connections use classical key exchange only.

### Adding an internal CA — by deployment shape

The CA file must be **PEM-encoded** (base64 between `-----BEGIN CERTIFICATE-----` and `-----END CERTIFICATE-----`). If your CA is in DER (binary), convert it first:

```bash
openssl x509 -inform der -in root.der -out root.crt
```

Pick the recipe that matches how you run OxiCloud.

#### Linux host (bare-metal binary or systemd service)

```bash
# Debian / Ubuntu / Alpine — PEM goes under /usr/local/share/ca-certificates/
# with a .crt extension
sudo cp my-internal-root.crt /usr/local/share/ca-certificates/
sudo update-ca-certificates

# RHEL / Fedora / CentOS / Rocky — different directory, different refresh
sudo cp my-internal-root.pem /etc/pki/ca-trust/source/anchors/
sudo update-ca-trust

# Restart OxiCloud so the trust store is re-read on process start
sudo systemctl restart oxicloud
```

#### Docker (recommended — rebuild the image)

```dockerfile
FROM atalayalabs/oxicloud:latest
COPY my-internal-root.crt /usr/local/share/ca-certificates/
RUN update-ca-certificates
```

```bash
docker build -t oxicloud-internal .
docker run -d --name oxicloud oxicloud-internal
```

Clean separation: the CA is baked into your downstream image, no runtime mounts to re-create after each `docker rm`.

#### Docker (quick — bind-mount the full bundle)

Build a bundle on the host once, mount it over the one inside the container:

```bash
# Append your CA to a copy of the system bundle
cat /etc/ssl/certs/ca-certificates.crt my-internal-root.crt \
  > /etc/oxicloud/ca-bundle.crt

# Mount it over the container's bundle
docker run -d --name oxicloud \
  -v /etc/oxicloud/ca-bundle.crt:/etc/ssl/certs/ca-certificates.crt:ro \
  atalayalabs/oxicloud:latest
```

No custom image build. Trade-off: regenerate the bundle whenever the host's `ca-certificates` package updates — otherwise you lose Mozilla distrust propagation.

#### Docker Compose

```yaml
services:
  oxicloud:
    image: atalayalabs/oxicloud:latest
    volumes:
      - /etc/oxicloud/ca-bundle.crt:/etc/ssl/certs/ca-certificates.crt:ro
    # …rest of the service config
```

#### Kubernetes (Helm chart)

Mount your CA bundle as a `Secret` or `ConfigMap` into the pod's trust path. The Helm chart (`charts/oxicloud`) exposes `extraVolumes` / `extraVolumeMounts` for this:

```yaml
extraVolumes:
  - name: internal-ca
    secret:
      secretName: oxicloud-internal-ca   # kubectl create secret generic …
                                          #   --from-file=ca-bundle.crt=/path/…
extraVolumeMounts:
  - name: internal-ca
    mountPath: /etc/ssl/certs/ca-certificates.crt
    subPath: ca-bundle.crt
    readOnly: true
```

### Minimal / distroless deployments

OxiCloud's binary expects a populated OS trust store. If you deploy on a minimal base image that does not include CA certificates (scratch, distroless, some Alpine variants), outbound TLS fails with `certificate verify failed, no issuer certificate`. The fix is a one-line package install:

- **Alpine** / Alpine-based Docker image: `apk add --no-cache ca-certificates`
- **Debian slim / distroless-cc**: already includes `ca-certificates`
- **scratch**: copy `/etc/ssl/certs/ca-certificates.crt` from a builder stage, or switch to `distroless-cc`

The official OxiCloud Docker image already installs `ca-certificates` — no action needed if you use it as a base.

### Verifying your CA is trusted

The simplest smoke test is PG with full certificate verification. Point `OXICLOUD_DB_CONNECTION_STRING` at a PG whose cert chains to your internal CA with `sslmode=verify-full`:

```
OXICLOUD_DB_CONNECTION_STRING=postgres://user:pass@internal-pg.corp.lan:5432/oxicloud?sslmode=verify-full
```

Then start OxiCloud:

- **Clean startup** → trust store sees your CA. Done.
- **`certificate verify failed, unable to get local issuer certificate`** → the CA isn't where OxiCloud is looking. Re-check: PEM format, correct trust-store directory for the distribution, refresh command ran successfully, container restarted after the cert was installed.
- **`certificate verify failed, Hostname mismatch`** → trust store is fine; your cert's `subjectAltName` doesn't match the hostname in the connection string. OxiCloud trust is working — fix the cert.

The same recipe works for every other outbound surface. Replace the PG URL with any of these to verify the matching surface against your internal CA:

| Surface | Env var pointing at an internal-TLS endpoint |
|---|---|
| **S3-compatible storage** | `OXICLOUD_S3_ENDPOINT_URL` (and `OXICLOUD_STORAGE_BACKEND=s3`) |
| **Azure Blob storage** | `OXICLOUD_AZURE_ENDPOINT_URL` |
| **OIDC** | `OXICLOUD_OIDC_ISSUER_URL` |
| **SMTP** | `OXICLOUD_SMTP_HOST` + `OXICLOUD_SMTP_PORT` |
| **Webhooks** | `OXICLOUD_WEBHOOK_URL` |
| **WOPI (Collabora / OnlyOffice)** | `OXICLOUD_WOPI_DISCOVERY_URL` |

If one surface works and another fails against the same internal CA, the gap is not OxiCloud's trust story — all eight surfaces share the OS trust store at runtime. Look at the cert chain for the failing endpoint specifically (`openssl s_client -connect host:port -showcerts`).

## Feature Dependency Matrix

| Feature | Requires DB | Requires Auth | Feature Flag |
|---|---|---|---|
| File storage | Yes | No | Always on |
| Authentication | Yes | — | `OXICLOUD_ENABLE_AUTH` |
| OIDC / SSO | Yes | Yes | `OXICLOUD_OIDC_ENABLED` |
| File sharing | Yes | Yes | `OXICLOUD_ENABLE_FILE_SHARING` |
| Trash | Yes | No | `OXICLOUD_ENABLE_TRASH` |
| Search | Yes | No | `OXICLOUD_ENABLE_SEARCH` |
| Favorites | Yes | Yes | Always on |
| Storage quotas | Yes | Yes | Per-user via admin panel (no master switch) |
| WebDAV | Yes | Optional | Always on |
| CalDAV / CardDAV | Yes | Yes | Always on |
| Deduplication | No | No | Always on |
| Thumbnails | No | No | Always on |
| Chunked uploads | No | No | Always on |

## IP geolocation database

Resolving a session address to a country needs a MaxMind-format `.mmdb` that
**you supply** — OxiCloud ships none and downloads none at boot. The feature
is off until `OXICLOUD_GEOIP_DATABASE_PATH` is set.

### Why it is not in the image

Deliberately not baked at build time, for four reasons:

- the data is published monthly, so a file in an image is stale the day the
  tag is cut — and the admin panel would then advise updating the image's
  own copy;
- DB-IP Lite is CC BY 4.0 and may be redistributed, but **MaxMind's GeoLite2
  may not** — each user obtains it under their own account. Baking one picks
  a vendor on your behalf;
- `oxicloud geoip update` swaps the file in place, so it must live on a
  **volume** or every update is lost on the next restart;
- setting the path for you would enable a privacy-adjacent feature nobody
  asked for.

### Compose

Put the database on the storage volume you already persist, so updates
survive a container replacement:

```yaml
services:
  oxicloud:
    environment:
      OXICLOUD_GEOIP_DATABASE_PATH: /app/storage/geoip/dbip-country-lite.mmdb
      # Days before the admin panel advises an update (default 35, 0 silences).
      # Raise it if your source publishes less often than monthly.
      OXICLOUD_GEOIP_STALE_AFTER_DAYS: "35"
    volumes:
      - storage_data:/app/storage
```

Fetch it once, then on a schedule:

```sh
# First install, and every refresh thereafter:
docker compose exec oxicloud oxicloud geoip update

# Monthly, from the HOST's crontab — the container has no cron:
0 4 3 * *  cd /srv/oxicloud && docker compose exec -T oxicloud oxicloud geoip update
```

`-T` matters in cron: without a TTY, `exec` fails on a non-interactive
stdin.

The command downloads beside the target, **verifies the file by opening it
with the same reader the server uses**, then swaps it in atomically and
keeps one previous generation as `<path>.old`. A failed download therefore
leaves the working database untouched, and a running server picks up the
new file within about five minutes — **no restart needed**.

### Letting the server keep it current

Instead of a cron, the server can refresh it itself. **Off unless you
schedule it** — the schedule IS the opt-in, so doing nothing leaves an
operator's own `geoipupdate` unopposed:

```yaml
environment:
  OXICLOUD_GEOIP_DATABASE_PATH: /app/storage/geoip/dbip-country-lite.mmdb
  # Poll often; see below for why this is not a monthly interval.
  #
  # OVERRIDES the built-in schedule per job, rather than replacing all of
  # it: the defaults — `consistency_batch` at 168h among them — keep
  # running, and naming a job here changes only that job. Disable one with
  # `name=off`; an empty value disables everything, defaults included.
  OXICLOUD_JOBS_SCHEDULED: geoip_update=72h
  # Bootstrap an empty deployment on first boot. (`OXICLOUD_STARTUP_JOBS`
  # is the deprecated pre-1.0 spelling; setting BOTH panics at boot.)
  OXICLOUD_JOBS_STARTUP: geoip_update
```

Then the admin jobs panel shows each run, its outcome and the build date of
what it fetched — and a failure reaches your configured alert sink
(`OXICLOUD_WEBHOOK_URL` / `OXICLOUD_JOBS_NOTIFY_EMAIL_TO`) instead of
sitting silently in a container log, which is the main thing a cron cannot
do for you.

**Why 72h and not 720h.** Worst-case staleness is roughly *publication
cadence + poll period*: polling monthly means a release landing the day
after a run waits another month, so the data can be ~59 days old. Polling
often costs nothing here, because **the month is the version** — DB-IP
names each file for its month, so a run compares the local database's build
month with the current one and does **no network work** when they match. A
short interval therefore caps staleness at the publication lag itself, and
the only download is the one real release per month.

Start-up runs behave differently on purpose: they skip when the file is
merely young (so a restart loop re-downloads nothing), where a scheduled
run asks the sharper question "is a newer release out?".

### Binary / systemd

```sh
oxicloud geoip update                 # honours OXICLOUD_GEOIP_DATABASE_PATH
oxicloud geoip update --path /var/lib/oxicloud/geoip/dbip-country-lite.mmdb
oxicloud geoip update --url https://mirror.internal/dbip-country-lite.mmdb.gz
```

A systemd timer is the tidier form of the cron above; the command is
idempotent and safe to run more often than the data changes.

### Using MaxMind instead

Nothing in the reader is vendor-specific: it reads `country.iso_code` and
never branches on `database_type`, so a GeoLite2 Country **or City**
database works unchanged. Refresh it with MaxMind's own `geoipupdate` on
your schedule and point `OXICLOUD_GEOIP_DATABASE_PATH` at the result —
`oxicloud geoip update` is then unnecessary, and no background job of ours
will fight yours. The About dialog credits whichever vendor is actually
loaded.

### Using IP2Location LITE instead

The IP2Location LITE DB1 MMDB is a country database that needs no account
to download. It reports the database type `GeoLite2-Country` and uses the
same `country.iso_code` field, so the reader resolves IPv4 and IPv6
addresses from it unchanged. It was checked with the project's own
`GEOIP_TEST_DATABASE` test.

The file is published as a ZIP archive, so download and extract it, then
point `OXICLOUD_GEOIP_DATABASE_PATH` at the extracted `.mmdb` file:

```sh
curl -LO https://download.ip2location.com/lite/ip2location/db1/IP2LOCATION-LITE-DB1.MMDB.ZIP
unzip -o IP2LOCATION-LITE-DB1.MMDB.ZIP IP2LOCATION-LITE-DB1.MMDB
```

`oxicloud geoip update` downloads DB-IP Lite, so refresh this file by
repeating the download instead. A new release is published on the 1st and
15th of each month. IP2Location LITE is licensed under CC BY-SA 4.0. The
About dialog shows the database type of the loaded file, so if you use this
database, credit it as: OxiCloud uses the IP2Location LITE database for IP
geolocation (https://www.ip2location.com).

## Persistent themes

Slate and Basalt are shipped as editable CSS files under `/app/resources/themes` in the Docker
image. To manage themes over SSH/SFTP and retain edits across container updates,
mount a persistent host catalogue read-only for the application and set
`OXICLOUD_THEMES_PATH` to its container path. The mount replaces the image's
catalogue, so copy Slate into it if desired. See [theme installation and
management](themes.md) for the folder format, volume example and recovery steps.
