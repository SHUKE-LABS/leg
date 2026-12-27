#ifndef KERNEL_INIT_H
#define KERNEL_INIT_H

#include "fs/tty.h"

// Incredibly sloppy. Please do not reference as an example of good API design.
int mount_root(const struct fs_ops *fs, const char *source);
void set_console_device(int major, int minor);
int become_first_process(void);
int become_new_init_child(void);
void create_some_device_nodes(void);
int create_stdio(const char *file, int major, int minor);
int create_piped_stdio(void);

/* Installs the handler of SIGUSR1 of the host and ignores SIGPIPE.
 *
 * The kernel interrupts the thread of a task with SIGUSR1 when a signal
 * arrives for it, so the host needs the handler: without it the default
 * action of the signal would take the host down. A host that drives the
 * kernel without booting it installs the handler itself. */
void establish_signal_handlers(void);

#endif
