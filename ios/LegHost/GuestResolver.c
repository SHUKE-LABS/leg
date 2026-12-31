/*
 * Reads the name servers of iOS, the way iSH does in configureDns.
 */

#include "GuestResolver.h"

#include <netdb.h>
#include <netinet/in.h>
#include <arpa/nameser.h>
#include <resolv.h>
#include <string.h>

int guest_resolver_read(struct sockaddr_storage *servers, int capacity,
                        char *search, size_t search_size) {
    if (capacity <= 0 || search_size == 0)
        return 0;
    search[0] = '\0';

    struct __res_state state;
    memset(&state, 0, sizeof(state));
    if (res_ninit(&state) != 0)
        return 0;

    size_t used = 0;
    for (int i = 0; i < MAXDNSRCH && state.dnsrch[i] != NULL; i++) {
        size_t length = strlen(state.dnsrch[i]);
        size_t separator = used > 0 ? 1 : 0;
        if (length == 0 || used + separator + length >= search_size)
            continue;
        if (separator)
            search[used++] = ' ';
        memcpy(search + used, state.dnsrch[i], length + 1);
        used += length;
    }

    union res_sockaddr_union found[NI_MAXSERV];
    memset(found, 0, sizeof(found));
    int count = res_getservers(&state, found, NI_MAXSERV);
    if (count > capacity)
        count = capacity;
    for (int i = 0; i < count; i++) {
        memset(&servers[i], 0, sizeof(servers[i]));
        if (found[i].sin.sin_family == AF_INET6)
            memcpy(&servers[i], &found[i].sin6, sizeof(found[i].sin6));
        else
            memcpy(&servers[i], &found[i].sin, sizeof(found[i].sin));
    }
    res_ndestroy(&state);
    return count > 0 ? count : 0;
}
