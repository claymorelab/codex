/* Standalone smoke test. Pass an absolute test directory containing config.toml. */
#include "../../include/codex_ios_app_server.h"
#include <stdio.h>
#include <stdlib.h>

static void check(int passed, const char *condition) {
    if (!passed) {
        fprintf(stderr, "%s failed\n", condition);
        exit(EXIT_FAILURE);
    }
}
#define CHECK(condition) check((condition), #condition)

int main(int argc, char **argv) {
    const uint8_t digest[32] = {0};
    CHECK(argc == 2);
    CHECK(codex_ios_app_server_abi_version() == 1);
    CHECK(codex_ios_app_server_version()[0] != '\0');
    CHECK(codex_ios_app_server_new(NULL) == NULL);
    CHECK(codex_ios_app_server_new("relative") == NULL);

    codex_ios_app_server *instance = codex_ios_app_server_new(argv[1]);
    CHECK(instance != NULL);
    CHECK(codex_ios_app_server_run(instance, 0, digest) == 1);
    CHECK(codex_ios_app_server_run(instance, 8080, NULL) == 1);
    codex_ios_app_server_request_stop(instance);
    codex_ios_app_server_request_stop(instance);
    CHECK(codex_ios_app_server_run(instance, 8080, digest) == 0);
    CHECK(codex_ios_app_server_run(instance, 8080, digest) == 2);
    codex_ios_app_server_free(instance);
    return EXIT_SUCCESS;
}
