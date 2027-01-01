/*
 * The guest runtime for the LegHost iOS host.
 *
 * The runtime drives the vendored iSH kernel: it mounts the provisioned
 * fakefs root, opens a pseudo terminal and runs one guest program on it. The
 * host reads the guest output from a ring buffer and writes guest input into
 * the terminal, so the terminal stays responsive even when the guest is
 * slower than the user.
 */

#ifndef LEGHOST_GUEST_RUNTIME_H
#define LEGHOST_GUEST_RUNTIME_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

/* Called after guest output was queued, from the guest thread. */
typedef void (*guest_output_notify_callback)(void *context);

/* Called when the guest program ended, from the guest thread. The code is
 * the exit status of the program, or the signal that killed it. */
typedef void (*guest_exit_notify_callback)(int code, void *context);

/*
 * Mounts the provisioned root and prepares the kernel. `root_data_dir` is the
 * `data` directory of a provisioned root: the fakefs keeps its database in the
 * parent directory and mirrors the guest files below `data`.
 */
int guest_runtime_boot(const char *root_data_dir);

/*
 * Gives the guest the files the host wrote at and below the guest path
 * `path` of the booted root (see guest_fakefs_adopt_tree). Any thread may call
 * it: the fakefs database serializes the writes with the guest. Returns 0, or
 * a negative errno; -ENODEV when the runtime is not booted.
 */
int guest_runtime_adopt_host_tree(const char *path);

/*
 * Runs `program` on a pseudo terminal, in `/root`.
 *
 * `arguments` holds the program name followed by its arguments as one buffer
 * of NUL separated strings, and `argument_count` counts those strings.
 * `environment` holds the "KEY=VALUE" entries the same way and may be NULL.
 */
int guest_runtime_start_session(const char *program, const char *arguments,
                                size_t argument_count, const char *environment);

/* What guest_runtime_start_session returns when the endpoint of the
 * capability bridge could not be made in the guest. */
#define GUEST_RUNTIME_BRIDGE_ERROR (-10001)

/*
 * Runs `program` next to the session, in `/root` and without a terminal. The
 * arguments and the environment have the form guest_runtime_start_session
 * takes.
 *
 * The program reads from /dev/null, and its output and its errors go to a
 * pipe. `output_fd` takes the read end of the pipe, which the caller drains
 * and closes. The pipe ends when the last process that holds it is gone. A
 * stop of the session writes NUL bytes into it, so the reader skips them.
 *
 * One service runs at a time, and the stop of the session ends it as well.
 * Returns 0, or a negative errno with nothing left to close.
 */
int guest_runtime_start_service(const char *program, const char *arguments,
                                size_t argument_count, const char *environment, int *output_fd);

/* Registers the callback that is invoked when the program of the service
 * ended. */
void guest_runtime_set_service_exit_notify(guest_exit_notify_callback callback, void *context);

/* Registers the callback that is invoked after guest output was queued. */
void guest_runtime_set_output_notify(guest_output_notify_callback callback, void *context);

/* Registers the callback that is invoked when the guest program ended. */
void guest_runtime_set_exit_notify(guest_exit_notify_callback callback, void *context);

/* Reads queued guest output. Returns the number of bytes copied. */
size_t guest_runtime_read_output(void *buffer, size_t max_length);

/* Throws the output of the session that stopped away.
 *
 * The output belongs to the session that produced it, so it is cleared once
 * that session is quiet: the pump of the session that comes next does not
 * read the text of the session that was stopped. */
void guest_runtime_clear_output(void);

/* Writes guest input into the terminal. Returns the number of bytes taken. */
int guest_runtime_write_input(const void *data, size_t length);

/* Reports the new terminal size to the guest. Without a session it returns
 * -ENOTTY and keeps the size for the next session. */
int guest_runtime_resize(int columns, int rows);

/* Ends the session and releases the terminal. */
void guest_runtime_shutdown(void);

/*
 * Kills the guest of the session.
 *
 * Every task of the guest is killed and the terminal of the session is hung
 * up, so a guest that reads the terminal wakes up. The kill is delivered
 * before the guest runs another instruction, so the guest cannot write to
 * the trail of the guest anymore once it wakes up.
 *
 * The host stops the fixture of the run after this call: the fixture closes
 * the connections of the provider, and a guest that waits for the answer of
 * the provider ends its wait.
 */
void guest_runtime_kill_guest(void);

/*
 * Stops the guest of the session and waits for it to end.
 *
 * Once the guest stopped, the endpoint of the capability bridge is removed
 * from the guest.
 *
 * Every task of the guest is killed and the waits of the tasks that wait are
 * ended, so a guest that waits for the provider wakes up. The call returns
 * when none of the tasks runs anymore: the kernel delivers the kill before
 * the guest runs another instruction, so the guest cannot write to the trail
 * of the guest anymore and cannot run next to the session that comes next.
 *
 * Returns 0 when the guest stopped, and -ETIMEDOUT when a task of the guest
 * still runs after the wait.
 */
int guest_runtime_stop_session(void);

/*
 * The number of tasks of the guest that run.
 *
 * The init process of the kernel is not counted: it is the parent of every
 * session and it does not run.
 */
int guest_runtime_running_tasks(void);

#if DEBUG
/* Makes the sessions of this process look for a start directory that is not
 * there. */
void guest_runtime_lose_start_directory(void);

/*
 * The check of the cleanup of a session that failed and the walk of the
 * files of the tasks.
 *
 * The two run at the same time in the host: the walk of the files of the
 * tasks must not see the files of a task that is let go. The check makes
 * tasks with tables of files, lets one of them go while the walk runs, and
 * repeats it. A walk that sees the files of a task that is let go keeps a
 * table that is gone, and the run ends in a crash.
 *
 * The result is the number of rounds that ran.
 */
int guest_runtime_check_cleanup_walk_race(int rounds, int tasks);

/*
 * The check of the exit of a task and the walk of its files by the /proc.
 *
 * A task that exits lets its files go, and the /proc walks the files of a
 * task: the two run at the same time, and the walk must not see the files of
 * a task that is let go. The check lets a task go the way a task that exits
 * lets its files go, while the /proc walks the files of the task, and it
 * repeats it. A walk that sees the files of a task that is let go reads a
 * table that is gone, and the run ends in a crash.
 *
 * The result is the number of rounds that ran.
 */
int guest_runtime_check_exit_walk_race(int rounds, int tasks);

/* The host name copied into the guest uname structure must fit its fixed
 * field, even when the host supplies a longer name. */
int guest_runtime_check_uname_hostname_bounds(void);

/* Kills the program of the service. Returns false when none runs. */
bool guest_runtime_kill_service(void);

/* The number of guest processes with `text` in their arguments. */
int guest_runtime_count_arguments(const char *text);

/* One FUTEX_WAIT_BITSET call of a guest task on a futex word that holds 0. */
struct guest_futex_wait_check {
    /* The value the call expects in the word. */
    uint32_t value;
    uint32_t bitset;
    /* The deadline is on CLOCK_REALTIME instead of CLOCK_MONOTONIC. */
    bool realtime;
    /* The deadline, from the time the guest clock shows before the call. */
    int32_t deadline_ms;
    /* Passes raw_sec and raw_nsec as the deadline instead. */
    bool raw_deadline;
    uint32_t raw_sec;
    uint32_t raw_nsec;
    /* The host wakes the futex once the call waits on it. */
    bool wake;
};

/* Makes the call and returns its guest result: 0 or a negative Linux errno.
 * elapsed_ns is the time the call took on the clock of the deadline. Returns 1
 * when the check could not be set up, or when the call did not return within
 * about ten seconds. */
int guest_runtime_check_futex_wait_bitset(struct guest_futex_wait_check check, int64_t *elapsed_ns);

/* One SYS_nanosleep call of a guest task. */
struct guest_nanosleep_check {
    /* The request of the sleep, in the layout of the guest: the seconds and
     * the nanoseconds are the two words of a timespec of a guest. */
    uint32_t request_sec;
    uint32_t request_nsec;
    /* The host sends a signal to the task while it sleeps. */
    bool signal;
};

/* Makes the call and returns its guest result: 0 or a negative Linux errno.
 * elapsed_ns is the time the call took, and remaining_ns the time that was
 * left of the sleep when the call returned. Returns 1 when the check could
 * not be set up, or when the call did not return within about ten seconds. */
int guest_runtime_check_nanosleep(struct guest_nanosleep_check check,
                                  int64_t *elapsed_ns, int64_t *remaining_ns);

/* Runs one instruction of a guest task that works on xmm0 and xmm1.
 *
 * xmm0 holds destination, xmm1 holds source, and eax holds the address of a
 * copy of source, for the form of the instruction with a memory operand. The
 * destination takes the value of xmm0 after the instruction. Returns 0, or
 * the interrupt that ended the instruction, or -1 when the check could not be
 * set up. */
int guest_runtime_check_vector_instruction(const uint8_t *code, size_t length,
                                           const uint32_t source[4], uint32_t destination[4]);

/* Reads /proc/<pid>/stat of a process with two threads that ignores SIGHUP and
 * catches SIGUSR1. With leader_ended, the main thread exits before the read
 * and the other thread stays.
 *
 * pid takes the pid of the process and line the text, cut to size. With
 * leader_ended, cwd_result takes the result of a read of /proc/<pid>/cwd.
 * Returns the result of the read of stat, or 1 when the check could not be set
 * up. */
int guest_runtime_check_proc_stat(bool leader_ended, int *pid, char *line, size_t size,
                                  int *cwd_result);

/* Opens the fakefs root whose `data` directory is root_data_dir the way the
 * boot does, reads the mode the guest sees for `/`, and closes the root.
 * Returns 0, or a negative guest errno. */
int guest_runtime_check_root_mode(const char *root_data_dir, uint32_t *mode);

/* The check of a guest that waits for data while the signal of the host is
 * blocked.
 *
 * The kernel interrupts the thread of a task with SIGUSR1 of the host when a
 * signal of the guest arrives for it, so a task that waits in a read of the
 * host wakes up when the guest is killed. A thread of the host that blocks
 * SIGUSR1 passes that mask to the threads it starts, and the threads of the
 * guest are started by the thread that starts the guest: a guest thread that
 * waits for data waits for ever when that thread blocks the signal.
 *
 * The check starts a guest from a thread that blocks SIGUSR1. The guest has
 * two tasks: a reader that announces itself and then waits in a read on an
 * open, empty pipe, and a leader that ends the group of the guest. The group
 * of the guest ends when its last task is gone, so the parent of the check
 * sees the exit of the guest only when the reader died with the leader.
 *
 * The result is 0 when the exit was seen within five seconds, and 1 when it
 * was not. */
int guest_runtime_check_blocked_signal_exit(void);

/* The check of the exit of a process and the reads of its memory by the /proc.
 *
 * Each round starts a process, reads its exe, auxv, cmdline, maps and mem in a
 * loop while the process exits, and reaps it. A round passes when exe names
 * the executable of the live process, is ESRCH for the ended one, and is never
 * read from a file that the exit already closed.
 *
 * Returns the number of rounds that passed; the first one that fails ends the
 * check. A read of memory that is gone can also end the run in a crash. */
int guest_runtime_check_exit_exe_race(int rounds);

/* The check of the threads of a process that share a table of files.
 *
 * In each round the threads open, duplicate and mark files close-on-exec while
 * the table grows. A round passes when every file keeps its mark.
 *
 * Returns the number of rounds that passed; the first one that fails ends the
 * check. A write to a table that is gone can also end the run in a crash. */
int guest_runtime_check_files_race(int rounds);

/* Duplicates an open file to the number -1, with dup3 and with F_DUPFD, and
 * sets the two results. Returns 0, or 1 when the check could not be set up. */
int guest_runtime_check_negative_dup(int *dup3_result, int *dupfd_result);
#endif

#endif /* LEGHOST_GUEST_RUNTIME_H */
