# Where authentication state lives

Short-lived authentication handshakes are held **in process**. Long-lived
credentials are in the database. This page says which is which, why, and
what it costs — because the distinction is load-bearing for deployment and
it is not visible from any single module.

## The table

| state | storage | survives a restart |
|---|---|---|
| NextCloud pending login flows | `Arc<Mutex<HashMap>>` — `application/services/nextcloud_login_flow_service.rs` | no |
| OPAQUE login exchange | moka — `infrastructure/services/opaque_login_exchange.rs` | no |
| Realtime / WebSocket tickets | `DashMap` — `infrastructure/services/rt_ticket_store.rs` | no |
| Basic-auth verification cache | moka, 300 s TTL — `application/services/app_password_service.rs` | no |
| Sessions and refresh tokens | DB — `auth.sessions` | yes |
| App passwords | DB — `auth.app_passwords` | yes |
| Device-flow codes | DB — `auth.device_codes` | yes |
| Magic-link tokens | DB — `auth.magic_link_tokens` | yes |

## The rule for new auth state

**Does it have to survive the browser that started it?**

If no, keep it in process. A handshake that both parties are present for,
that the user can retry, and that expires in minutes, gains nothing from a
table, a migration and a cleanup job.

If yes, it goes in the database. Magic-link tokens are the clear case: they
are issued, emailed, and redeemed later from a browser that may be on
another device — the opposite of a handshake.

## What in-process state costs

**A restart drops it, and that is usually fine.** A pending NextCloud
pairing whose flow is gone makes the client's next poll 404; the user starts
again from the client. This is indistinguishable from the flow expiring
normally, which is why the user-facing copy for both is one sentence
("this request expired — start again from your client") rather than two.

**Multi-instance deployment does not work without sticky sessions.** This is
the consequence worth knowing in advance. State created on instance A is
invisible to instance B, so behind a round-robin load balancer:

- OPAQUE logins fail when `ke1` and `ke3` land on different instances;
- WebSocket upgrades fail when the ticket was issued elsewhere;
- NextCloud pairings fail when the client's poll reaches the wrong instance.

Each failure looks like a different bug, and all three are the same cause.
**Three independent subsystems share this constraint**, so it is a property
of the deployment rather than of any one feature — adding a fourth
in-process store does not change the posture, and removing one would not
lift it.

So: run one instance, or pin a client to one. If horizontal scaling is ever
wanted, the work is to move these three stores to shared storage — not to
discover the constraint one subsystem at a time.

This sits comfortably within the stated target (self-hosted, up to ~10k
users, explicitly not a mass hoster — see `AGENTS.md` § Purpose). It is
recorded because "we scaled out and logins broke intermittently" is an
expensive way to learn it.

## Related

- `docs/architecture/auth-model.md` — what the credentials are
- `docs/architecture/magic-link-auth.md` — the one persisted handshake, and why
- `docs/plan/app-password-lifecycle.md` — the app-password cache's TTL and invalidation rules
