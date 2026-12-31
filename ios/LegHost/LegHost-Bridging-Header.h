/*
 * The Objective-C bridge for the LegHost app.
 *
 * The host talks to the deterministic guest provisioner, to the vendored iSH
 * runtime and to the resolver of iOS through these C interfaces. Nothing else from the guest is
 * exposed to Swift.
 */

#ifndef LEGHOST_BRIDGING_HEADER_H
#define LEGHOST_BRIDGING_HEADER_H

#include "GuestProvision.h"
#include "GuestResolver.h"
#include "GuestRuntime.h"
#include "Sha256.h"
#include "fs/IshBridgeSocketHook.h"

#endif /* LEGHOST_BRIDGING_HEADER_H */
