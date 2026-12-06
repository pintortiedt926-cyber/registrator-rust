# Migration & Rollback Guide

This guide covers switching from `gliderlabs/registrator` (Go) to `registrator-rust` and rolling back safely if needed.

## Pre-Cutover Checklist

1. **Review security-related default changes** (see [docs/SECURITY.md](SECURITY.md) and [docs/COMPATIBILITY.md](COMPATIBILITY.md)):
   - If containers rely on Consul `SERVICE_CHECK_SCRIPT` or `SERVICE_CHECK_CMD` in a trusted network, add `-allow-script-checks`.
   - If `-tags` uses `httpGet`, add `-allow-template-http` and configure `-template-http-allowlist` (and `-template-http-allow-private` only if querying an approved internal metadata service).
   - If using `zookeeper://`, configure `ZK_AUTH=digest:<user>:<password>` (recommended) or pass `-zk-acl=world` (`-zk-world-acl`) during migration in an isolated trusted network.
   - If an external supervisor expects `registrator` to exit when the Docker event stream disconnects, add `-fail-fast-events`.
   - Verify no scripts pass negative values for `-ttl`, `-ttl-refresh`, `-resync`, or `-retry-attempts < -1`.

2. **Verify wire compatibility in staging**:
   - Leave `-cleanup` off initially, or combine `-cleanup` with `-cleanup-dry-run` first to inspect what `registrator-rust` classifies as owned vs. unowned legacy records.

## Drop-In Compose Cutover

Change only the image reference in your Compose / orchestrator manifest (existing `/tmp/docker.sock` mount, single-dash flags, `SERVICE_*` labels/env, and environment variables remain unchanged):

```diff
 services:
   registrator:
-    image: gliderlabs/registrator:v7
+    image: ghcr.io/pintortiedt926-cyber/registrator-rust:v7.4.0
     network_mode: host
     volumes:
       - /var/run/docker.sock:/tmp/docker.sock:ro
     command:
       - "-ip=192.0.2.10"
+      - "-cleanup-dry-run" # remove once dry-run output is confirmed
       - "consul://127.0.0.1:8500"
```

### Migrating Pre-Existing Go Records with `-cleanup`

When `-cleanup` is enabled:

- `registrator-rust` writes three low-overhead Consul `Meta` keys (`registrator_managed=true`, `registrator_host=<hostname>`, `registrator_container=<12-char-id>`) on newly registered services so it can prove ownership across restarts. (When `-cleanup=false`, `Meta` is untouched and matches upstream Go.)
- Pre-existing records written by Go `registrator` lack those keys and will be **preserved** with a warning log (`cleanup skipped unowned candidate`) instead of silently deleted.
- **Recommended staged transition:**
  1. Start `registrator-rust` with `-cleanup -cleanup-dry-run -cleanup-legacy-allow` (optionally scoped with `-cleanup-allowlist=svc1,svc2`).
  2. Review stderr logs confirming only true dangling Go records are listed.
  3. Run once with `-cleanup -cleanup-legacy-allow` (with `-cleanup-allowlist` if sharing the Consul agent with manual services).
  4. Remove `-cleanup-legacy-allow` after all active containers have been re-registered with ownership metadata.

## Graceful Restart & Coexistence Notes

- Stopping `registrator-rust` via `SIGTERM` or `SIGINT` drains bounded in-flight operations, closes backend clients, and **does not deregister healthy services** (Consul, Consul KV, etcd, SkyDNS 2).
- For **ZooKeeper**, stopping the process cleanly closes the ZooKeeper session; ephemeral znodes created by that session expire immediately as designed in ZooKeeper. Start the replacement instance promptly so services are re-created under the new session.
- Do not run Go `registrator` and `registrator-rust` simultaneously against the **same** host and registry with `-cleanup=true`.

## Rollback to Go `gliderlabs/registrator`

All registry key layouts, service IDs, service names, tags, and JSON payloads are backward-compatible with Go `gliderlabs/registrator`:

1. Stop `registrator-rust` (`SIGTERM`). Healthy registrations remain intact in Consul, Consul KV, etcd v2, and SkyDNS 2.
2. Restore the previous image tag (`gliderlabs/registrator:v7` or your pinned internal digest) and remove any Rust-only flags (`-allow-script-checks`, `-allow-template-http`, `-zk-acl`, `-cleanup-dry-run`, `-cleanup-legacy-allow`, `-cleanup-allowlist`, `-fail-fast-events`, `-consul-ttl-heartbeat`, `-log-format`, `-metrics-addr`, `-hostname`).
3. Start Go `registrator`. On its initial sync, Go `registrator` re-registers active containers with matching IDs and overwrites Consul `Meta` (clearing any `registrator_managed` / `registrator_host` / `registrator_container` keys if `-cleanup` was used).
4. **ZooKeeper rollback note:** If you switched from world ACL to authenticated `digest` ACL (`-zk-acl=safe`), existing persistent parent znodes (`<base>` and `<base>/<name>`) carry `auth::cdrwa` ACLs that unauthenticated Go `registrator` cannot modify. Before rolling back unauthenticated Go `registrator` on ZooKeeper, restore parent znode ACLs or point to a fresh base path.
5. **Cleanup verification:** Confirm expected service instances remain visible in your registry catalog and no critical health checks were inadvertently dropped.
