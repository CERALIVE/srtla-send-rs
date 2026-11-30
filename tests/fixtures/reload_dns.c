/* Test-only, fail-closed getaddrinfo for the Linux loopback process tests. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <netdb.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

int getaddrinfo(const char *name, const char *port, const struct addrinfo *hints,
                struct addrinfo **result)
{
    if (!name || strcmp(name, "reload-fixture.invalid") != 0)
        return EAI_NONAME;
    int (*next)(const char *, const char *, const struct addrinfo *,
                struct addrinfo **) = dlsym(RTLD_NEXT, "getaddrinfo");
    if (!next)
        return EAI_FAIL;
    static atomic_uint calls;
    unsigned call = atomic_fetch_add(&calls, 1) + 1;
    struct addrinfo numeric = *hints;
    numeric.ai_flags = AI_NUMERICHOST | AI_NUMERICSERV;
    fprintf(stderr, "fixture DNS enter %u\n", call);
    if (call == 2) {
        const char *release = getenv("RELOAD_FIXTURE_RELEASE");
        struct timespec step = {0, 2000000};
        /* Fail closed even if a test aborts without releasing the gate. */
        for (unsigned tries = 0; tries < 3500; ++tries) {
            if (release && access(release, F_OK) == 0)
                break;
            nanosleep(&step, NULL);
        }
        if (!release || access(release, F_OK) != 0)
            return EAI_AGAIN;
    }
    const char *v4_only = getenv("RELOAD_FIXTURE_IPV4_ONLY");
    const char *move = getenv("RELOAD_FIXTURE_MOVE");
    const char *address = call == 1 || (v4_only && access(v4_only, F_OK) == 0)
                            ? "127.0.0.1" : "::1";
    if (move && access(move, F_OK) == 0)
        address = "127.0.0.2";
    int rc = next(address, port, &numeric, result);
    fprintf(stderr, "fixture DNS return %u rc=%d\n", call, rc);
    return rc;
}
