/*
 * The name servers iOS uses.
 *
 * iOS keeps them in its system configuration and not in a file. The resolver
 * library reads them, and its names are macros that Swift cannot import.
 */

#ifndef LEGHOST_GUEST_RESOLVER_H
#define LEGHOST_GUEST_RESOLVER_H

#include <stddef.h>
#include <sys/socket.h>

/*
 * Copies up to `capacity` name servers into `servers` and the search domains,
 * separated by spaces, into `search`. A domain that does not fit is left out.
 *
 * Returns the number of servers, which is 0 when iOS reports none.
 */
int guest_resolver_read(struct sockaddr_storage *servers, int capacity,
                        char *search, size_t search_size);

#endif /* LEGHOST_GUEST_RESOLVER_H */
