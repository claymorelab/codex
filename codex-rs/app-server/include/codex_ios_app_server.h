#ifndef CODEX_IOS_APP_SERVER_H
#define CODEX_IOS_APP_SERVER_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct codex_ios_app_server codex_ios_app_server;

/* C interface revision. */
uint32_t codex_ios_app_server_abi_version(void);

/* Static NUL-terminated Cargo package version. */
const char *codex_ios_app_server_version(void);

/* Copies an absolute UTF-8 directory containing the host's config.toml.
 * NULL indicates invalid input. The host owns and protects the directory. */
codex_ios_app_server *codex_ios_app_server_new(const char *codex_home);

/* Single-use blocking call. The library allocates its own server thread stack.
 * Listens on IPv4 loopback. Pass a nonzero port and the SHA-256 of a fresh
 * random bearer token. Readiness requires an authenticated RPC initialize.
 * Returns after the runtime exits: 0 clean, 1 invalid input, 2 already run,
 * 3 startup/runtime failure, 4 caught Rust panic. */
int32_t codex_ios_app_server_run(codex_ios_app_server *handle, uint16_t port,
                                const uint8_t token_sha256[32]);

/* Thread-safe and idempotent. Drains in-flight turns and rejects new turns.
 * The host may interrupt a turn through the authenticated protocol. */
void codex_ios_app_server_request_stop(codex_ios_app_server *handle);

/* Release once after run and every other caller returns. A timeout waiting
 * for run leaves the handle live. NULL is permitted. */
void codex_ios_app_server_free(codex_ios_app_server *handle);

#ifdef __cplusplus
}
#endif

#endif
