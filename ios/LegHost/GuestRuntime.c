/*
 * The guest runtime for the LegHost iOS host. See GuestRuntime.h.
 *
 * The boot sequence follows the one the vendored iSH app uses: mount the
 * fakefs root, become the first process, create the device nodes, mount
 * /proc and /dev/pts and attach a console. The session then runs one program
 * on a pseudo terminal, exactly like iSH does for its shell.
 */

#include "GuestRuntime.h"
#include "GuestProvision.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include <os/log.h>

#include "emu/cpu.h"
#include "emu/interrupt.h"
#include "emu/tlb.h"
#include "fs/devices.h"
#include "fs/IshBridgeSocketHook.h"
#include "fs/fd.h"
#include "fs/path.h"
#include "fs/proc.h"
#include "fs/real.h"
#include "fs/tty.h"
#include "kernel/calls.h"
#include "kernel/fs.h"
#include "kernel/futex.h"
#include "kernel/init.h"
#include "kernel/task.h"
#include "kernel/time.h"
#include "util/sync.h"

#if DEBUG
extern const char *uname_hostname_override;
#endif

#define GUEST_OUTPUT_CAPACITY (256 * 1024)
#define GUEST_CONSOLE_TTYS 64
/* The HOME of the guest environment (see GuestHostController). */
static const char *start_directory = "/root";

static pthread_mutex_t output_mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t output_space = PTHREAD_COND_INITIALIZER;
static uint8_t output_buffer[GUEST_OUTPUT_CAPACITY];
static size_t output_head = 0;
static size_t output_length = 0;
static guest_output_notify_callback output_notify = NULL;
static void *output_notify_context = NULL;
static guest_exit_notify_callback exit_notify = NULL;
static void *exit_notify_context = NULL;
static guest_exit_notify_callback service_exit_notify = NULL;
static void *service_exit_notify_context = NULL;

/* The callbacks of the runtime are registered by the host and called by the
 * guest thread. The lock keeps a registration from racing a call: the
 * registration waits for a call that is running, so the host can release the
 * context of a callback only after the callback is done with it. */
static pthread_mutex_t notify_mutex = PTHREAD_MUTEX_INITIALIZER;

/* The runtime is booted once per process. A session that was stopped and
 * started again runs on the kernel and on the root that are already there. */
static bool runtime_booted = false;

static struct tty *session_tty = NULL;
/* The last size the host reported. The terminal of the host can report its size
 * before the session has a terminal, and it does not report it again, so the
 * next session starts with this size. The mutex keeps a report and the start of
 * a session apart. */
static pthread_mutex_t session_size_mutex = PTHREAD_MUTEX_INITIALIZER;
static struct winsize_ session_size = {.col = 80, .row = 24};

/* The pid of the process the session runs. Only its exit ends the session: a
 * helper process the guest program spawns exits on its own, and the session
 * has to keep running then. */
static int session_pid = 0;

/* The pid of the program of the service, or 0. The service starts while the
 * guest runs, so the exit hook can read the pid at that time. */
static atomic_int service_pid = 0;

/* The console driver owns its terminals, the pseudo terminal driver gets the
 * slave terminals from pty_open_fake. */
static struct tty *guest_console_ttys[GUEST_CONSOLE_TTYS];
static struct tty_driver guest_console_driver = {
    .ops = NULL,
    .major = TTY_CONSOLE_MAJOR,
    .ttys = guest_console_ttys,
    .limit = GUEST_CONSOLE_TTYS,
};
static struct tty_driver guest_pty_driver = {
    .ops = NULL,
    .major = 0,
    .ttys = NULL,
    .limit = 0,
};

/* ------------------------------------------------------------ output ring */

/*
 * Hands terminal output to the host. The buffer is a ring so the guest never
 * has to wait for the app; if the app stops draining, the oldest output is
 * dropped rather than stalling the guest.
 */
static void deliver_output(const void *data, size_t length) {
    if (length == 0)
        return;

    pthread_mutex_lock(&output_mutex);

    if (length > GUEST_OUTPUT_CAPACITY)
        length = GUEST_OUTPUT_CAPACITY;

    if (output_length + length > GUEST_OUTPUT_CAPACITY) {
        struct timespec deadline;
        clock_gettime(CLOCK_REALTIME, &deadline);
        deadline.tv_nsec += 100 * 1000 * 1000;
        if (deadline.tv_nsec >= 1000000000) {
            deadline.tv_sec += 1;
            deadline.tv_nsec -= 1000000000;
        }
        while (output_length + length > GUEST_OUTPUT_CAPACITY) {
            if (pthread_cond_timedwait(&output_space, &output_mutex, &deadline) != 0)
                break;
        }
        if (output_length + length > GUEST_OUTPUT_CAPACITY) {
            /* Still full: drop the oldest half so the guest keeps running. */
            size_t drop = (output_length + length) - GUEST_OUTPUT_CAPACITY;
            if (drop > output_length / 2)
                drop = output_length / 2;
            output_head = (output_head + drop) % GUEST_OUTPUT_CAPACITY;
            output_length -= drop;
        }
    }

    size_t tail = (output_head + output_length) % GUEST_OUTPUT_CAPACITY;
    size_t first = GUEST_OUTPUT_CAPACITY - tail;
    if (first > length)
        first = length;
    memcpy(output_buffer + tail, data, first);
    if (length > first)
        memcpy(output_buffer, (const uint8_t *) data + first, length - first);
    output_length += length;

    pthread_mutex_unlock(&output_mutex);

    /* The callback runs under the lock of the callbacks: a registration that
     * comes while it runs waits for it, so the host releases the context of
     * the callback only after the callback is done with it. */
    pthread_mutex_lock(&notify_mutex);
    if (output_notify != NULL)
        output_notify(output_notify_context);
    pthread_mutex_unlock(&notify_mutex);
}

size_t guest_runtime_read_output(void *buffer, size_t max_length) {
    pthread_mutex_lock(&output_mutex);

    size_t length = output_length < max_length ? output_length : max_length;
    if (length > 0) {
        size_t first = GUEST_OUTPUT_CAPACITY - output_head;
        if (first > length)
            first = length;
        memcpy(buffer, output_buffer + output_head, first);
        if (length > first)
            memcpy((uint8_t *) buffer + first, output_buffer, length - first);
        output_head = (output_head + length) % GUEST_OUTPUT_CAPACITY;
        output_length -= length;
        pthread_cond_broadcast(&output_space);
    }

    pthread_mutex_unlock(&output_mutex);
    return length;
}

void guest_runtime_clear_output(void) {
    pthread_mutex_lock(&output_mutex);
    output_head = 0;
    output_length = 0;
    pthread_cond_broadcast(&output_space);
    pthread_mutex_unlock(&output_mutex);
}

void guest_runtime_set_output_notify(guest_output_notify_callback callback, void *context) {
    pthread_mutex_lock(&notify_mutex);
    output_notify = callback;
    output_notify_context = context;
    pthread_mutex_unlock(&notify_mutex);
}

void guest_runtime_set_exit_notify(guest_exit_notify_callback callback, void *context) {
    pthread_mutex_lock(&notify_mutex);
    exit_notify = callback;
    exit_notify_context = context;
    pthread_mutex_unlock(&notify_mutex);
}

void guest_runtime_set_service_exit_notify(guest_exit_notify_callback callback, void *context) {
    pthread_mutex_lock(&notify_mutex);
    service_exit_notify = callback;
    service_exit_notify_context = context;
    pthread_mutex_unlock(&notify_mutex);
}

/* ------------------------------------------------------------ tty drivers */

static int guest_tty_init(struct tty *tty) {
    (void) tty;
    return 0;
}

static int guest_tty_write(struct tty *tty, const void *buf, size_t len, bool blocking) {
    (void) tty;
    (void) blocking;
    deliver_output(buf, len);
    return (int) len;
}

static void guest_tty_cleanup(struct tty *tty) {
    (void) tty;
}

static const struct tty_driver_ops guest_tty_ops = {
    .init = guest_tty_init,
    .write = guest_tty_write,
    .cleanup = guest_tty_cleanup,
};

/* ------------------------------------------------------------------- boot */

/* Reports how the guest program ended. The kernel calls this when a task
 * exits; the code is the exit status, or the signal that killed it.
 *
 * The hook is called for every task that exits, so it fires for the helper
 * processes the guest program spawns as well. Only the exit of the session
 * itself ends the session, so the group leader of the exiting task is
 * compared with the pid of the session: a helper has its own group and its
 * own leader. The exit of the service is told apart the same way. */
static void guest_exit_hook(struct task *task, int code) {
    struct task *leader = task->group->leader;
    os_log_with_type(OS_LOG_DEFAULT, OS_LOG_TYPE_INFO,
                     "[LegHost] the guest task %d (%s) exited with %d", leader->pid, leader->comm, code);
    int service = leader->pid;
    bool service_ended = atomic_compare_exchange_strong(&service_pid, &service, 0);
    if (leader->pid != session_pid && !service_ended)
        return;

    /* The callback runs under the lock of the callbacks: a registration that
     * comes while it runs waits for it, so the host releases the context of
     * the callback only after the callback is done with it. */
    pthread_mutex_lock(&notify_mutex);
    if (service_ended) {
        if (service_exit_notify != NULL)
            service_exit_notify(code, service_exit_notify_context);
    } else if (exit_notify != NULL) {
        exit_notify(code, exit_notify_context);
    }
    pthread_mutex_unlock(&notify_mutex);
}

int guest_runtime_boot(const char *root_data_dir) {
    /* The kernel and the root of the guest are set up once per process. A
     * session that starts again after it was stopped runs on them. */
    if (runtime_booted)
        return 0;

    exit_hook = guest_exit_hook;

    guest_console_driver.ops = &guest_tty_ops;
    guest_pty_driver.ops = &guest_tty_ops;

    int err = mount_root(&fakefs, root_data_dir);
    if (err < 0)
        return err;

    /* The first process has to exist before the device nodes are created. */
    err = become_first_process();
    if (err < 0)
        return err;

    create_some_device_nodes();

    /* The root of the fakefs comes out of the import with unusable
     * permissions, so fix them the way iSH does. */
    generic_setattrat(AT_PWD, "/", (struct attr) {.type = attr_mode, .mode = 0755}, false);

    do_mount(&procfs, "proc", "/proc", "", 0);
    do_mount(&devptsfs, "devpts", "/dev/pts", "", 0);

    tty_drivers[TTY_CONSOLE_MAJOR] = &guest_console_driver;
    set_console_device(TTY_CONSOLE_MAJOR, 1);

    err = create_stdio("/dev/console", TTY_CONSOLE_MAJOR, 1);
    if (err < 0)
        return err;

    runtime_booted = true;
    return 0;
}

int guest_runtime_adopt_host_tree(const char *path) {
    if (!runtime_booted)
        return -ENODEV;
    if (!guest_fakefs_path_is_clean(path))
        return -EINVAL;
    struct mount *mount = mount_find((char *) path);
    /* Only the root fakefs holds host-written files; /proc and /dev/pts
     * do not. */
    int err = -EINVAL;
    if (mount->fs == &fakefs && strcmp(mount->point, "") == 0)
        err = guest_fakefs_adopt_tree(&mount->fakefs, mount->root_fd, path);
    mount_release(mount);
    return err;
}

/* ---------------------------------------------------------------- session */

/* Moves the current task to the start directory of a session. `leg-tui` uses
 * the directory it starts in as the workspace of a new session. A root without
 * the directory still gets its session, which then starts in `/`. */
static void enter_start_directory(void) {
    struct fd *directory = generic_open(start_directory, O_RDONLY_ | O_DIRECTORY_, 0);
    if (IS_ERR(directory)) {
        os_log_with_type(OS_LOG_DEFAULT, OS_LOG_TYPE_ERROR,
                         "[LegHost] the session starts in /: opening %{public}s returned %d",
                         start_directory, (int) PTR_ERR(directory));
        return;
    }
    fs_chdir(current->fs, directory);
}

#if DEBUG
void guest_runtime_lose_start_directory(void) {
    start_directory = "/leghost-missing-start-directory";
}
#endif

int guest_runtime_start_session(const char *program, const char *arguments,
                                size_t argument_count, const char *environment) {
    if (program == NULL || arguments == NULL || argument_count == 0)
        return -EINVAL;

    /* The session runs as a child of the init process. The kernel keeps the
     * current task per thread, so the session needs a task of its own: the
     * terminal then has a foreground process group and the interrupt signals
     * reach the guest. */
    int err = become_new_init_child();
    if (err < 0)
        return err;

    /* The session runs in its own process group. Its pid tells the exit hook
     * which exit ends the session. */
    session_pid = current->pid;

    struct tty *tty = pty_open_fake(&guest_pty_driver);
    if (IS_ERR(tty))
        return PTR_ERR(tty);

    char stdio_file[64];
    snprintf(stdio_file, sizeof(stdio_file), "/dev/pts/%d", tty->num);
    err = create_stdio(stdio_file, TTY_PSEUDO_SLAVE_MAJOR, tty->num);
    if (err < 0) {
        lock(&ttys_lock);
        tty_release(tty);
        unlock(&ttys_lock);
        return err;
    }

    /* The runtime keeps a reference of its own: the guest closes its end of
     * the terminal when it exits, and the terminal may not be freed before
     * that. */
    lock(&tty->lock);
    tty->refcount++;
    unlock(&tty->lock);

    /* The reference that pty_open_fake took is not needed anymore. */
    lock(&ttys_lock);
    tty_release(tty);
    unlock(&ttys_lock);

    /* The guest program asks for the terminal size as soon as it starts, so
     * the terminal gets its size before the program runs. */
    pthread_mutex_lock(&session_size_mutex);
    session_tty = tty;
    tty_set_winsize(tty, session_size);
    pthread_mutex_unlock(&session_size_mutex);

    /* The endpoint of the capability bridge is a file of the guest, so it is
     * made in the task context of the session, before the program runs. */
    if (ish_bridge_socket_provision() < 0) {
        os_log_with_type(OS_LOG_DEFAULT, OS_LOG_TYPE_ERROR, "[LegHost] the bridge endpoint could not be made");
        err = GUEST_RUNTIME_BRIDGE_ERROR;
    } else {
        enter_start_directory();
        /* The kernel copies the argument vector and the environment into the
         * new process, so both can be released right afterwards. */
        err = do_execve(program, argument_count, arguments, environment);
        os_log_with_type(OS_LOG_DEFAULT, OS_LOG_TYPE_INFO, "[LegHost] exec %{public}s returned %d", program, err);
    }
    if (err < 0) {
        /* The endpoint goes while the task of the session is still the
         * current task: removing a file of the guest needs one. */
        ish_bridge_socket_cleanup();
        /* The session could not start, so the task of the session never ran.
         * The kernel lets the task go: the task is marked as gone and its
         * files are detached under the lock of the tasks, so a walk of the
         * files of the tasks leaves the task alone. */
        task_abandon(current);
        current = NULL;
        session_pid = 0;
        return err;
    }

    task_start(current);
    int pid = current->pid;
    /* The guest runs on a thread of its own now, and that thread knows which
     * task it runs. The thread that started the session is a thread of the
     * host, so it does not point at a task of the guest anymore: a task
     * that is gone must not be reached through it. */
    current = NULL;
    os_log_with_type(OS_LOG_DEFAULT, OS_LOG_TYPE_INFO, "[LegHost] guest task %d started", pid);
    return 0;
}

/* Gives the current task its standard files: /dev/null to read from, and the
 * write end of a host pipe for the output and the errors. The files of the
 * task own `output` afterwards, or it is closed. */
static int service_open_stdio(int output) {
    struct fd *input = generic_open("/dev/null", O_RDONLY_, 0);
    int err = IS_ERR(input) ? (int) PTR_ERR(input) : f_install(input, 0);
    struct fd *file = err < 0 ? NULL : adhoc_fd_create(&realfs_fdops);
    if (file == NULL) {
        close(output);
        return err < 0 ? err : -ENOMEM;
    }
    file->real_fd = output;
    file->stat.mode = S_IFIFO | 0600;
    fd_retain(file);
    err = f_install(file, 0);
    if (err < 0)
        fd_close(file);
    else
        err = f_install(file, 0);
    return err < 0 ? err : 0;
}

int guest_runtime_start_service(const char *program, const char *arguments,
                                size_t argument_count, const char *environment, int *output_fd) {
    if (program == NULL || arguments == NULL || argument_count == 0 || output_fd == NULL)
        return -EINVAL;
    if (!runtime_booted)
        return -ENODEV;
    if (service_pid != 0)
        return -EBUSY;

    int output[2];
    if (pipe(output) < 0)
        return -errno;
    int err = become_new_init_child();
    if (err < 0) {
        close(output[0]);
        close(output[1]);
        return err;
    }

    err = service_open_stdio(output[1]);
    if (err == 0) {
        enter_start_directory();
        err = do_execve(program, argument_count, arguments, environment);
        os_log_with_type(OS_LOG_DEFAULT, OS_LOG_TYPE_INFO, "[LegHost] exec %{public}s returned %d", program, err);
    }
    if (err < 0) {
        /* The task never ran. The kernel closes its files, and the write end
         * of the pipe with them. */
        task_abandon(current);
        current = NULL;
        close(output[0]);
        return err;
    }

    service_pid = current->pid;
    task_start(current);
    current = NULL;
    *output_fd = output[0];
    return 0;
}

#if DEBUG
int guest_runtime_check_uname_hostname_bounds(void) {
    char long_hostname[UNAME_LENGTH + 32];
    memset(long_hostname, 'x', sizeof(long_hostname) - 1);
    long_hostname[sizeof(long_hostname) - 1] = '\0';

    const char *previous_hostname = uname_hostname_override;
    uname_hostname_override = long_hostname;
    struct uname uts;
    do_uname(&uts);
    uname_hostname_override = previous_hostname;

    return uts.hostname[UNAME_LENGTH - 1] == '\0'
        && memcmp(uts.hostname, long_hostname, UNAME_LENGTH - 1) == 0;
}
#endif

int guest_runtime_write_input(const void *data, size_t length) {
    struct tty *tty = session_tty;
    if (tty == NULL)
        return -ENOTTY;
    ssize_t written = tty_input(tty, data, length, false);
    if (written < 0)
        return (int) written;
    return (int) written;
}

int guest_runtime_resize(int columns, int rows) {
    if (columns <= 0 || rows <= 0)
        return -EINVAL;

    pthread_mutex_lock(&session_size_mutex);
    session_size = (struct winsize_) {.col = columns, .row = rows};
    struct tty *tty = session_tty;
    if (tty != NULL)
        tty_set_winsize(tty, session_size);
    pthread_mutex_unlock(&session_size_mutex);
    return tty != NULL ? 0 : -ENOTTY;
}

void guest_runtime_shutdown(void) {
    struct tty *tty = session_tty;
    if (tty == NULL)
        return;
    session_tty = NULL;

    lock(&tty->lock);
    tty_hangup(tty);
    unlock(&tty->lock);

    lock(&ttys_lock);
    tty_release(tty);
    unlock(&ttys_lock);
}

/* ---------------------------------------------------------- stopping a guest */

/* The time the runtime waits for the guest of a session to stop.
 *
 * The guest is killed before the wait starts, so the wait is short. It is
 * bounded anyway, so a guest that does not stop cannot hold the host. */
#define GUEST_STOP_TIMEOUT_MS 5000
/* The step between two checks of the tasks of the guest. */
#define GUEST_STOP_STEP_MS 20

/* The number of tasks of the guest that run.
 *
 * The init process of the kernel is not counted: it is the parent of every
 * session and it does not run. A task that is on its way out is not counted
 * either: it released its files already, so it cannot write to the trail of
 * the guest anymore. */
int guest_runtime_running_tasks(void) {
    int running = 0;
    lock(&pids_lock);
    for (int pid = 2; pid <= MAX_PID; pid++) {
        struct task *task = pid_get_task((dword_t) pid);
        /* A task that never started does not run: the kernel leaves the task
         * of a session behind when the session could not start. */
        if (task != NULL && !task->exiting && task->thread != 0)
            running++;
    }
    unlock(&pids_lock);
    return running;
}

/* Writes the tasks of the guest that run to the log.
 *
 * The tasks are the evidence of a guest that does not stop: the log says
 * which task of the guest is still there and what it waits for. */
static void guest_log_tasks(void) {
    lock(&pids_lock);
    for (int pid = 2; pid <= MAX_PID; pid++) {
        struct task *task = pid_get_task((dword_t) pid);
        if (task == NULL)
            continue;
        os_log_with_type(OS_LOG_DEFAULT, OS_LOG_TYPE_ERROR,
                         "[LegHost] the task %d (%s) of the guest runs: exiting %d, "
                         "pending 0x%llx, blocked 0x%llx, waits %d",
                         pid, task->comm, task->exiting,
                         (unsigned long long) task->pending,
                         (unsigned long long) task->blocked,
                         task->waiting_cond != NULL);
    }
    unlock(&pids_lock);
}

/* Ends the wait of the tasks of the guest that read the terminal.
 *
 * The terminal belongs to the host, so the host may hang it up: a task that
 * reads the terminal wakes up, and the kill that waits for the task lands
 * before the task runs another instruction of the guest.
 *
 * The wait of a task that reads the connection of the provider ends when the
 * host closes that connection: the host stops the fixture of the run after
 * the kill, and the fixture closes the connections it holds.
 *
 * The host does not touch the files of a task: the files of a task belong to
 * the task, and the task frees them when it exits. A host that reads the
 * files of a task while the task exits reads memory that is gone. */
static void guest_hangup_terminal(void) {
    struct tty *tty = session_tty;
    if (tty == NULL)
        return;
    lock(&tty->lock);
    tty_hangup(tty);
    unlock(&tty->lock);
}

/* Kills every task of the guest.
 *
 * The signal does not go through the syscall of the kernel: that path reads
 * the current task of the calling thread, and the host has none. The kernel
 * delivers the kill before the guest runs another instruction, so the guest
 * cannot write to the trail of the guest anymore.
 *
 * The kill is given again while the guest is still there: a task that the
 * guest forked after the first kill is killed as well. */
static void guest_kill_tasks(void) {
    lock(&pids_lock);
    for (int pid = 2; pid <= MAX_PID; pid++) {
        struct task *task = pid_get_task((dword_t) pid);
        if (task == NULL)
            continue;
        /* A task that is on its way out is left alone: its thread is gone
         * and it cannot write to the trail of the guest anymore. A task that
         * never started has no thread to signal. A task that holds no
         * signals cannot be signalled at all: the host makes such a task
         * for the check of the cleanup of a session, and the kill leaves
         * the task alone. */
        if (task->exiting || task->thread == 0 || task->sighand == NULL)
            continue;
        send_signal(task, SIGKILL_, SIGINFO_NIL);
    }
    unlock(&pids_lock);
}

void guest_runtime_kill_guest(void) {
    /* The kernel keeps the current task per thread, and a thread of the
     * host is not a task of the guest. The signal of the kill has to reach
     * the tasks that run, so the current task of this thread is cleared for
     * the time of the stop. */
    current = NULL;

    guest_kill_tasks();
    guest_hangup_terminal();
    /* The waits of the tasks that wait for data end here: the kernel knows
     * the files of the tasks and ends the waits that block in the host. The
     * host does not touch the files of a task itself: the files of a task
     * belong to the task, and the task frees them when it exits. */
    tasks_end_data_waits();
}

int guest_runtime_stop_session(void) {
    guest_runtime_kill_guest();

    struct timespec deadline;
    clock_gettime(CLOCK_MONOTONIC, &deadline);
    deadline.tv_sec += GUEST_STOP_TIMEOUT_MS / 1000;
    deadline.tv_nsec += (long) (GUEST_STOP_TIMEOUT_MS % 1000) * 1000000L;
    if (deadline.tv_nsec >= 1000000000L) {
        deadline.tv_sec += 1;
        deadline.tv_nsec -= 1000000000L;
    }

    bool stopped = false;
    while (true) {
        if (guest_runtime_running_tasks() == 0) {
            stopped = true;
            break;
        }
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        if (now.tv_sec > deadline.tv_sec
            || (now.tv_sec == deadline.tv_sec && now.tv_nsec >= deadline.tv_nsec))
            break;
        struct timespec step = { .tv_sec = 0, .tv_nsec = GUEST_STOP_STEP_MS * 1000000L };
        nanosleep(&step, NULL);
        /* The kill is given again while the guest is still there: a task
         * that the guest forked after the first kill is killed as well. The
         * waits are ended again as well: a task that waits again after a
         * wake waits for a long time, and the round that follows ends that
         * wait as well. */
        guest_kill_tasks();
        tasks_end_data_waits();
    }

    if (!stopped) {
        guest_log_tasks();
        os_log_with_type(OS_LOG_DEFAULT, OS_LOG_TYPE_ERROR,
                         "[LegHost] the guest of the session did not stop");
        return -ETIMEDOUT;
    }

    /* The session is gone, so its pid is not the pid of a session any more:
     * the exit of a task of the guest does not end a session that is not
     * there. */
    session_pid = 0;

    /* The endpoint of the capability bridge is removed once no task of the
     * guest can reach it. Removing a file of the guest needs a task context,
     * and the init process is the one task that is left. */
    lock(&pids_lock);
    struct task *init = pid_get_task(1);
    unlock(&pids_lock);
    if (init != NULL) {
        current = init;
        ish_bridge_socket_cleanup();
        current = NULL;
    }
    return 0;
}

#if DEBUG
/*
 * The check of the cleanup of a session that failed and the walk of the files
 * of the tasks.
 *
 * The two run at the same time in the host: the walk of the files of the
 * tasks must not see the files of a task that is let go. The check makes
 * tasks with tables of files, lets one of them go while the walk runs, and
 * repeats it. A walk that sees the files of a task that is let go keeps a
 * table that is gone: it reads the table of a memory that is gone, and it
 * lets the table go a second time. The run ends in a crash then.
 *
 * The tasks of the check are made by the host: they hold files and no
 * signals, and they are left alone by the walk of the kill. The check runs
 * where the guest does not run, so the walk of the tasks walks the tasks of
 * the check only.
 *
 * The result is the number of rounds that ran. */
struct cleanup_walk_check {
    struct task **tasks;
    int task_count;
    int rounds;
    atomic_bool walking;
};

/* The number of files a task of the check holds. The files make the release
 * of the table of the task take a while, so the walk of the tasks has a
 * chance to see the table of the task while it is let go. */
#define CHECK_TASK_FILES 16

static struct task *walk_check_make_task(void) {
    struct task *task = task_create_(NULL);
    if (task == NULL)
        return NULL;
    task->files = fdtable_new(CHECK_TASK_FILES + 1);
    if (IS_ERR(task->files)) {
        task->files = NULL;
        lock(&pids_lock);
        task_destroy(task);
        unlock(&pids_lock);
        return NULL;
    }
    for (int index = 0; index < CHECK_TASK_FILES; index++) {
        /* The file is made the way the kernel makes a file of the host: it
         * has a mount, so the walk of the /proc can read its path. */
        struct fd *file = adhoc_fd_create(&realfs_fdops);
        if (file == NULL)
            continue;
        file->real_fd = open("/dev/null", O_RDONLY);
        if (file->real_fd < 0) {
            fd_close(file);
            continue;
        }
        task->files->files[index] = file;
    }
    /* The task runs, as far as the walk of the tasks knows: the walk leaves
     * a task that never started alone. */
    task->thread = (pthread_t) (uintptr_t) 1;
    return task;
}

static void *cleanup_walk_check_walk(void *context) {
    struct cleanup_walk_check *check = context;
    while (atomic_load(&check->walking))
        tasks_end_data_waits();
    return NULL;
}

static void *cleanup_walk_check_release(void *context) {
    struct cleanup_walk_check *check = context;
    for (int round = 0; round < check->rounds; round++) {
        int index = round % check->task_count;
        struct task *task = check->tasks[index];
        /* The task is let go the way the host lets a session that failed go:
         * the task is marked as gone and its files are detached under the
         * lock of the tasks. */
        task_abandon(task);
        lock(&pids_lock);
        check->tasks[index] = NULL;
        task_destroy(task);
        unlock(&pids_lock);
        struct task *fresh = walk_check_make_task();
        if (fresh == NULL)
            break;
        lock(&pids_lock);
        check->tasks[index] = fresh;
        unlock(&pids_lock);
    }
    atomic_store(&check->walking, false);
    return NULL;
}

int guest_runtime_check_cleanup_walk_race(int rounds, int tasks) {
    if (rounds < 1 || tasks < 1)
        return 0;
    struct cleanup_walk_check check = {0};
    check.task_count = tasks;
    check.rounds = rounds;
    check.tasks = calloc(tasks, sizeof(struct task *));
    if (check.tasks == NULL)
        return 0;
    for (int index = 0; index < tasks; index++) {
        check.tasks[index] = walk_check_make_task();
        if (check.tasks[index] == NULL) {
            for (int other = 0; other < index; other++) {
                task_abandon(check.tasks[other]);
                lock(&pids_lock);
                task_destroy(check.tasks[other]);
                unlock(&pids_lock);
            }
            free(check.tasks);
            return 0;
        }
    }
    atomic_store(&check.walking, true);
    pthread_t walker;
    pthread_t releaser;
    if (pthread_create(&walker, NULL, cleanup_walk_check_walk, &check) != 0) {
        free(check.tasks);
        return 0;
    }
    if (pthread_create(&releaser, NULL, cleanup_walk_check_release, &check) != 0) {
        atomic_store(&check.walking, false);
        pthread_join(walker, NULL);
        free(check.tasks);
        return 0;
    }
    pthread_join(releaser, NULL);
    pthread_join(walker, NULL);
    for (int index = 0; index < tasks; index++) {
        struct task *task = check.tasks[index];
        if (task == NULL)
            continue;
        task_abandon(task);
        lock(&pids_lock);
        task_destroy(task);
        unlock(&pids_lock);
    }
    free(check.tasks);
    return rounds;
}

/*
 * The check of the exit of a task and the walk of its files by the /proc.
 *
 * A task that exits lets its files go, and the /proc walks the files of a
 * task: the two run at the same time, and the walk must not see the files of
 * a task that is let go. The check lets a task go the way a task that exits
 * lets its files go, while the /proc walks the files of the task, and it
 * repeats it. A walk that sees the files of a task that is let go reads a
 * table that is gone, and the run ends in a crash then.
 *
 * The result is the number of rounds that ran. */
struct exit_walk_check {
    struct task **tasks;
    int task_count;
    int rounds;
    atomic_bool walking;
};

static void *exit_walk_check_walk(void *context) {
    struct exit_walk_check *check = context;
    while (atomic_load(&check->walking)) {
        for (int index = 0; index < check->task_count; index++) {
            /* The task is read under the lock of the tasks: the walk of the
             * /proc takes the lock itself, and the task must not be gone
             * while it is read. */
            pid_t_ pid = 0;
            lock(&pids_lock);
            struct task *task = check->tasks[index];
            if (task != NULL)
                pid = task->pid;
            unlock(&pids_lock);
            if (pid != 0)
                proc_pid_fd_walk(pid);
        }
    }
    return NULL;
}

static void *exit_walk_check_release(void *context) {
    struct exit_walk_check *check = context;
    for (int round = 0; round < check->rounds; round++) {
        int index = round % check->task_count;
        struct task *task = check->tasks[index];
        /* The task exits the way a task of the guest exits: the task is
         * marked as exiting and its files are detached under the lock of the
         * tasks, and the table that was detached is let go after the lock is
         * let go. The pause between the two widens the window in which a
         * walk of the /proc can come. */
        struct fdtable *files = task_detach_files(task);
        struct timespec pause = {.tv_sec = 0, .tv_nsec = 1000000};
        nanosleep(&pause, NULL);
        if (files != NULL)
            fdtable_release(files);
        lock(&pids_lock);
        check->tasks[index] = NULL;
        task_destroy(task);
        unlock(&pids_lock);
        struct task *fresh = walk_check_make_task();
        if (fresh == NULL)
            break;
        lock(&pids_lock);
        check->tasks[index] = fresh;
        unlock(&pids_lock);
    }
    atomic_store(&check->walking, false);
    return NULL;
}

int guest_runtime_check_exit_walk_race(int rounds, int tasks) {
    if (rounds < 1 || tasks < 1)
        return 0;
    struct exit_walk_check check = {0};
    check.task_count = tasks;
    check.rounds = rounds;
    check.tasks = calloc(tasks, sizeof(struct task *));
    if (check.tasks == NULL)
        return 0;
    for (int index = 0; index < tasks; index++) {
        check.tasks[index] = walk_check_make_task();
        if (check.tasks[index] == NULL) {
            for (int other = 0; other < index; other++) {
                struct fdtable *files = task_detach_files(check.tasks[other]);
                if (files != NULL)
                    fdtable_release(files);
                lock(&pids_lock);
                task_destroy(check.tasks[other]);
                unlock(&pids_lock);
            }
            free(check.tasks);
            return 0;
        }
    }
    atomic_store(&check.walking, true);
    pthread_t walker;
    pthread_t releaser;
    if (pthread_create(&walker, NULL, exit_walk_check_walk, &check) != 0) {
        free(check.tasks);
        return 0;
    }
    if (pthread_create(&releaser, NULL, exit_walk_check_release, &check) != 0) {
        atomic_store(&check.walking, false);
        pthread_join(walker, NULL);
        free(check.tasks);
        return 0;
    }
    pthread_join(releaser, NULL);
    pthread_join(walker, NULL);
    for (int index = 0; index < tasks; index++) {
        struct task *task = check.tasks[index];
        if (task == NULL)
            continue;
        struct fdtable *files = task_detach_files(task);
        if (files != NULL)
            fdtable_release(files);
        lock(&pids_lock);
        task_destroy(task);
        unlock(&pids_lock);
    }
    free(check.tasks);
    return rounds;
}

/* Makes a guest task with an address space and signal handlers of its own, for
 * a check that runs one call or one instruction. Returns NULL when it could not
 * be made. The check maps its own pages, and makes the task current on the
 * thread that needs it. */
static struct task *check_task_create(void) {
    struct task *task = task_create_(NULL);
    if (task == NULL)
        return NULL;
    struct mm *mm = mm_new();
    struct sighand *sighand = sighand_new();
    if (mm == NULL || sighand == NULL) {
        if (mm != NULL)
            mm_release(mm);
        if (sighand != NULL)
            sighand_release(sighand);
        lock(&pids_lock);
        task_destroy(task);
        unlock(&pids_lock);
        return NULL;
    }
    task_set_mm(task, mm);
    task->sighand = sighand;
    return task;
}

/* Makes previous the current task of this thread again and lets the task of
 * check_task_create go. No other thread may still use the task. */
static void check_task_release(struct task *task, struct task *previous) {
    current = previous;
    mm_release(task->mm);
    sighand_release(task->sighand);
    lock(&pids_lock);
    task_destroy(task);
    unlock(&pids_lock);
}

/* Makes a group of the guest for a check. Returns NULL when it could not be
 * made. */
static struct tgroup *check_group_new(void) {
    struct tgroup *group = calloc(1, sizeof(*group));
    if (group == NULL)
        return NULL;
    list_init(&group->threads);
    list_init(&group->session);
    list_init(&group->pgroup);
    lock_init(&group->lock);
    cond_init(&group->child_exit);
    cond_init(&group->stopped_cond);
    /* A check that gives the guest files needs the group to hold them, so
     * the limit of the files of the group is not zero. */
    group->limits[RLIMIT_NOFILE_] = (struct rlimit_) {.cur = 1024, .max = 1024};
    return group;
}

/* The guest page of the futex check: the futex word, the deadline and the
 * time the guest clock shows. */
#define FUTEX_CHECK_PAGE 0x10000
#define FUTEX_CHECK_WORD (FUTEX_CHECK_PAGE << PAGE_BITS)
#define FUTEX_CHECK_DEADLINE (FUTEX_CHECK_WORD + 16)
#define FUTEX_CHECK_NOW (FUTEX_CHECK_WORD + 32)

#define FUTEX_CHECK_WAIT_BITSET_PRIVATE (9 | 128)
#define FUTEX_CHECK_CLOCK_REALTIME 256

/* Longer than every deadline the check is used with. */
#define FUTEX_CHECK_LIMIT_MS 10000

/* The call runs on a thread of its own, so a wait that never ends fails the
 * check instead of blocking the host. */
struct futex_check_call {
    struct task *task;
    dword_t op;
    dword_t value;
    dword_t bitset;
    dword_t clock;
    int64_t start;
    int result;
    int64_t elapsed_ns;
    atomic_bool done;
};

static int64_t futex_check_now(dword_t clock) {
    struct timespec_ now = {0};
    sys_clock_gettime(clock, FUTEX_CHECK_NOW);
    (void) user_get(FUTEX_CHECK_NOW, now);
    return (int64_t) now.sec * 1000000000 + now.nsec;
}

static void *futex_check_run(void *context) {
    struct futex_check_call *call = context;
    current = call->task;
    call->result = (int) sys_futex(FUTEX_CHECK_WORD, call->op, call->value, FUTEX_CHECK_DEADLINE, 0, call->bitset);
    call->elapsed_ns = futex_check_now(call->clock) - call->start;
    current = NULL;
    atomic_store(&call->done, true);
    return NULL;
}

int guest_runtime_check_futex_wait_bitset(struct guest_futex_wait_check check, int64_t *elapsed_ns) {
    int result = 1;
    struct task *previous = current;
    struct futex_check_call *call = calloc(1, sizeof(*call));
    if (call == NULL)
        return result;
    struct task *task = check_task_create();
    if (task == NULL) {
        free(call);
        return result;
    }
    current = task;

    write_wrlock(&task->mem->lock);
    int err = pt_map_nothing(task->mem, FUTEX_CHECK_PAGE, 1, P_READ | P_WRITE);
    write_wrunlock(&task->mem->lock);
    if (err < 0)
        goto out;

    call->task = task;
    call->op = FUTEX_CHECK_WAIT_BITSET_PRIVATE | (check.realtime ? FUTEX_CHECK_CLOCK_REALTIME : 0);
    call->value = check.value;
    call->bitset = check.bitset;
    call->clock = check.realtime ? CLOCK_REALTIME_ : CLOCK_MONOTONIC_;
    call->start = futex_check_now(call->clock);
    int64_t deadline_ns = call->start + (int64_t) check.deadline_ms * 1000000;
    struct timespec_ deadline = {
        .sec = (dword_t) (deadline_ns / 1000000000),
        .nsec = (dword_t) (deadline_ns % 1000000000),
    };
    if (check.raw_deadline)
        deadline = (struct timespec_) {.sec = check.raw_sec, .nsec = check.raw_nsec};
    if (user_put(FUTEX_CHECK_DEADLINE, deadline))
        goto out;

    pthread_t thread;
    if (pthread_create(&thread, NULL, futex_check_run, call) != 0)
        goto out;

    /* A wake counts the waiters it ended, so it is repeated until the call
     * is the one it ended. */
    bool wake = check.wake;
    for (int waited_ms = 0; !atomic_load(&call->done); waited_ms++) {
        if (waited_ms == FUTEX_CHECK_LIMIT_MS) {
            /* The thread still uses the task and the call, so both stay. */
            pthread_detach(thread);
            current = previous;
            return result;
        }
        if (wake && futex_wake(FUTEX_CHECK_WORD, 1) == 1)
            wake = false;
        usleep(1000);
    }
    pthread_join(thread, NULL);
    result = call->result;
    *elapsed_ns = call->elapsed_ns;

out:
    check_task_release(task, previous);
    free(call);
    return result;
}

/* The guest page of the sleep check: the request of the sleep and the time
 * that is left of it. */
#define NANOSLEEP_CHECK_PAGE 0x12000
#define NANOSLEEP_CHECK_REQUEST (NANOSLEEP_CHECK_PAGE << PAGE_BITS)
#define NANOSLEEP_CHECK_REMAINING (NANOSLEEP_CHECK_REQUEST + 16)

/* Longer than every sleep the check is used with. */
#define NANOSLEEP_CHECK_LIMIT_MS 10000

/* The address of the handler of the signal of the check. It never runs. */
#define NANOSLEEP_CHECK_HANDLER 0x1000

/* The call runs on a thread of its own, so a sleep that never ends fails the
 * check instead of blocking the host. */
struct nanosleep_check_call {
    struct task *task;
    int result;
    int64_t elapsed_ns;
    atomic_bool done;
};

static void *nanosleep_check_run(void *context) {
    struct nanosleep_check_call *call = context;
    current = call->task;
    /* The kernel interrupts the thread of a task with a signal of the host
     * when a signal of the guest arrives for it, so the thread of the task
     * has to be known. */
    call->task->thread = pthread_self();
    struct timespec start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    call->result = (int) sys_nanosleep(NANOSLEEP_CHECK_REQUEST, NANOSLEEP_CHECK_REMAINING);
    struct timespec end;
    clock_gettime(CLOCK_MONOTONIC, &end);
    call->elapsed_ns = (int64_t) (end.tv_sec - start.tv_sec) * 1000000000
        + (end.tv_nsec - start.tv_nsec);
    current = NULL;
    atomic_store(&call->done, true);
    return NULL;
}

/* Makes the sleep of a guest task and returns its guest result: 0 or a
 * negative Linux errno.
 *
 * The task is a task of the guest of its own, with an address space and a
 * guest page of its own, so the sleep runs on the kernel of the emulator
 * and the time that is left of it is read the way the guest reads it.
 *
 * elapsed_ns is the time the call took, and remaining_ns the time that was
 * left of the sleep when the call returned. */
int guest_runtime_check_nanosleep(struct guest_nanosleep_check check,
                                  int64_t *elapsed_ns, int64_t *remaining_ns) {
    int result = 1;
    *elapsed_ns = 0;
    *remaining_ns = 0;

    /* The kernel interrupts the thread of a task with SIGUSR1 of the host
     * when a signal of the guest arrives for it, and the default action of
     * that signal would take the host down. The runtime installs the
     * handler when it boots, and the check does not boot the runtime. */
    establish_signal_handlers();

    struct task *previous = current;
    struct sigqueue *sigqueue, *tmp;
    struct nanosleep_check_call *call = calloc(1, sizeof(*call));
    if (call == NULL)
        return result;
    struct task *task = check_task_create();
    if (task == NULL) {
        free(call);
        return result;
    }
    /* The thread of this host does not become the task: the kernel only
     * interrupts the thread of a task when the signal comes from a thread
     * that is not the task itself. The task is current on the thread that
     * calls the kernel. */

    write_wrlock(&task->mem->lock);
    int err = pt_map_nothing(task->mem, NANOSLEEP_CHECK_PAGE, 1, P_READ | P_WRITE);
    write_wrunlock(&task->mem->lock);
    if (err < 0)
        goto out;

    /* The signal of the check is handled by the guest: the action of the
     * signal names a handler, so the kernel does not ignore it. The address
     * of the handler never runs, and it only has to be one that is neither
     * the default of the kernel nor the address that ignores the signal:
     * `SIG_DFL_` is 0 and `SIG_IGN_` is 1. */
    if (check.signal)
        task->sighand->action[SIGUSR1_].handler = NANOSLEEP_CHECK_HANDLER;

    struct timespec_ request = {
        .sec = check.request_sec,
        .nsec = check.request_nsec,
    };
    if (user_put_task(task, NANOSLEEP_CHECK_REQUEST, request))
        goto out;

    call->task = task;
    pthread_t thread;
    if (pthread_create(&thread, NULL, nanosleep_check_run, call) != 0)
        goto out;

    if (check.signal) {
        /* The signal goes to the task while it waits: a signal that arrives
         * before the wait would end the sleep at once, and the check would
         * not show that the wait of the kernel ends. */
        bool sent = false;
        for (int waited_ms = 0; !sent && waited_ms < NANOSLEEP_CHECK_LIMIT_MS; waited_ms++) {
            lock(&task->waiting_cond_lock);
            bool waiting = task->waiting_cond != NULL;
            unlock(&task->waiting_cond_lock);
            if (!waiting) {
                usleep(1000);
                continue;
            }
            send_signal(task, SIGUSR1_, SIGINFO_NIL);
            sent = true;
        }
        if (!sent) {
            /* The thread still uses the task and the call, so both stay. */
            pthread_detach(thread);
            current = previous;
            return result;
        }
    }

    for (int waited_ms = 0; !atomic_load(&call->done); waited_ms++) {
        if (waited_ms == NANOSLEEP_CHECK_LIMIT_MS) {
            /* The thread still uses the task and the call, so both stay. */
            pthread_detach(thread);
            current = previous;
            return result;
        }
        usleep(1000);
    }
    pthread_join(thread, NULL);
    result = call->result;
    *elapsed_ns = call->elapsed_ns;

    /* The time that is left of the sleep is what the kernel wrote to the
     * guest, so the check reads it the way the guest reads it. */
    struct timespec_ rem = {0};
    if (!user_get_task(task, NANOSLEEP_CHECK_REMAINING, rem))
        *remaining_ns = (int64_t) rem.sec * 1000000000 + rem.nsec;

out:
    /* The signal that was queued for the task is let go, the way
     * receive_signals lets it go. */
    list_for_each_entry_safe(&task->queue, sigqueue, tmp, queue) {
        list_remove(&sigqueue->queue);
        free(sigqueue);
    }
    check_task_release(task, previous);
    free(call);
    return result;
}

/* The guest page of the instruction check: the code and the memory operand. */
#define VECTOR_CHECK_PAGE 0x10000
#define VECTOR_CHECK_CODE (VECTOR_CHECK_PAGE << PAGE_BITS)
#define VECTOR_CHECK_OPERAND (VECTOR_CHECK_CODE + 64)

int guest_runtime_check_vector_instruction(const uint8_t *code, size_t length,
                                           const uint32_t source[4], uint32_t destination[4]) {
    static const uint8_t breakpoint = 0xcc;
    int result = -1;
    if (length > 15)
        return result;
    struct task *previous = current;
    struct task *task = check_task_create();
    if (task == NULL)
        return result;
    current = task;

    write_wrlock(&task->mem->lock);
    int err = pt_map_nothing(task->mem, VECTOR_CHECK_PAGE, 1, P_RWX);
    write_wrunlock(&task->mem->lock);
    if (err < 0 ||
        user_write(VECTOR_CHECK_CODE, code, length) ||
        user_put(VECTOR_CHECK_CODE + (addr_t) length, breakpoint) ||
        user_write(VECTOR_CHECK_OPERAND, source, sizeof(union xmm_reg)))
        goto out;

    struct cpu_state *cpu = &task->cpu;
    memcpy(&cpu->xmm[0], destination, sizeof(union xmm_reg));
    memcpy(&cpu->xmm[1], source, sizeof(union xmm_reg));
    cpu->eax = VECTOR_CHECK_OPERAND;
    cpu->eip = VECTOR_CHECK_CODE;
    struct tlb tlb = {0};
    tlb_refresh(&tlb, &task->mem->mmu);
    read_wrlock(&task->mem->lock);
    int interrupt = cpu_run_to_interrupt(cpu, &tlb);
    read_wrunlock(&task->mem->lock);
    memcpy(destination, &cpu->xmm[0], sizeof(union xmm_reg));
    result = interrupt == INT_BREAKPOINT ? 0 : interrupt;

out:
    check_task_release(task, previous);
    return result;
}

static struct proc_dir_entry *proc_check_entry(const char *name) {
    for (size_t index = 0; index < proc_pid.children->count; index++) {
        struct proc_dir_entry *entry = &proc_pid.children->entries[index];
        if (strcmp(entry->name, name) == 0)
            return entry;
    }
    return NULL;
}

static void *proc_check_exit(void *context) {
    current = context;
    do_exit(0);
}

bool guest_runtime_kill_service(void) {
    lock(&pids_lock);
    struct task *task = service_pid != 0 ? pid_get_task((dword_t) service_pid) : NULL;
    if (task != NULL)
        send_signal(task, SIGKILL_, SIGINFO_NIL);
    unlock(&pids_lock);
    return task != NULL;
}

int guest_runtime_count_arguments(const char *text) {
    struct proc_dir_entry *cmdline = proc_check_entry("cmdline");
    if (cmdline == NULL)
        return -1;
    int count = 0;
    for (int pid = 2; pid <= MAX_PID; pid++) {
        struct proc_entry entry = {.meta = cmdline, .pid = pid};
        struct proc_data data = {0};
        if (cmdline->show(&entry, &data) == 0 && data.size > 0 &&
            memmem(data.data, data.size, text, strlen(text)) != NULL)
            count++;
        free(data.data);
    }
    return count;
}

int guest_runtime_check_proc_stat(bool leader_ended, int *pid, char *line, size_t size,
                                  int *cwd_result) {
    struct proc_dir_entry *stat = proc_check_entry("stat");
    struct proc_dir_entry *cwd = proc_check_entry("cwd");
    struct tgroup *group = check_group_new();
    if (stat == NULL || cwd == NULL || group == NULL || size == 0) {
        free(group);
        return 1;
    }

    /* The threads share what the threads of a guest share, so the exit of
     * the leader leaves the resources to the other thread. */
    struct mm *mm = mm_new();
    struct fs_info *fs = fs_info_new();
    struct sighand *sighand = sighand_new();
    sighand->action[SIGHUP_].handler = SIG_IGN_;
    sighand->action[SIGUSR1_].handler = 0x1000;
    mm->refcount = fs->refcount = sighand->refcount = 2;

    struct task *threads[2];
    for (int index = 0; index < 2; index++) {
        struct task *task = threads[index] = task_create_(NULL);
        task_set_mm(task, mm);
        task->fs = fs;
        task->sighand = sighand;
        task->group = group;
        task->tgid = threads[0]->pid;
        lock(&pids_lock);
        list_add_tail(&group->threads, &task->group_links);
        unlock(&pids_lock);
    }
    struct task *leader = group->leader = threads[0];
    *pid = leader->pid;

    int result = 1;
    bool ended = false;
    if (leader_ended) {
        pthread_t thread;
        if (pthread_create(&thread, NULL, proc_check_exit, leader) != 0)
            goto out;
        pthread_join(thread, NULL);
        ended = true;
    }

    struct proc_entry entry = {.meta = stat, .pid = leader->pid};
    struct proc_data data = {0};
    result = stat->show(&entry, &data);
    size_t length = data.size < size ? data.size : size - 1;
    if (length > 0)
        memcpy(line, data.data, length);
    line[length] = 0;
    free(data.data);

    if (ended) {
        char path[MAX_PATH] = "";
        entry.meta = cwd;
        *cwd_result = cwd->readlink(&entry, path);
    }

out:
    for (int index = ended ? 1 : 0; index < 2; index++) {
        mm_release(mm);
        sighand_release(sighand);
    }
    /* The check gives the process no working directory, so fs_info_release
     * has no files to close here. */
    free(fs);
    lock(&pids_lock);
    task_destroy(threads[0]);
    task_destroy(threads[1]);
    unlock(&pids_lock);
    free(group);
    return result;
}

int guest_runtime_check_root_mode(const char *root_data_dir, uint32_t *mode) {
    /* The mount is not in the list of mounts, so the root of a guest that
     * runs in this process is left alone. The mount replaces its source, so
     * the source is allocated. */
    struct mount mount = {.point = "", .source = strdup(root_data_dir), .info = "", .fs = &fakefs};
    int err = fakefs.mount(&mount);
    if (err == 0) {
        struct statbuf stat = {0};
        err = fakefs.stat(&mount, "", &stat);
        *mode = stat.mode;
        fakefs.umount(&mount);
        close(mount.root_fd);
    }
    free((void *) mount.source);
    return err;
}

/* The page of the guest that holds the code of the threads of the check. */
#define SIGNAL_EXIT_CHECK_PAGE 0x13000
#define SIGNAL_EXIT_CHECK_CODE (SIGNAL_EXIT_CHECK_PAGE << PAGE_BITS)
#define SIGNAL_EXIT_CHECK_BUFFER (SIGNAL_EXIT_CHECK_CODE + 0x200)
/* The time the parent waits for the group of the guest to end. */
#define SIGNAL_EXIT_CHECK_LIMIT_MS 5000
/* The time the parent waits after the reader of the guest announced itself.
 * The reader has nothing else to do than to wait for the data of its pipe,
 * so the wait ends with the reader inside the read of the host. */
#define SIGNAL_EXIT_CHECK_SETTLE_MS 100

/* The system calls of the guest that the check uses. */
#define GUEST_SYS_EXIT 1
#define GUEST_SYS_READ 3
#define GUEST_SYS_WRITE 4
#define GUEST_SYS_EXIT_GROUP 252

/* Writes the code of one system call of the guest.
 *
 * The number of the call is in eax, the arguments are in ebx, ecx and edx,
 * and the call is made with int 0x80. */
static size_t signal_exit_check_call(uint8_t *code, int number, int arg0,
                                      uint32_t arg1, int arg2) {
    static const uint8_t registers[4] = {0xb8, 0xbb, 0xb9, 0xba};
    uint32_t values[4] = {(uint32_t) number, (uint32_t) arg0, arg1, (uint32_t) arg2};
    size_t offset = 0;
    for (int index = 0; index < 4; index++) {
        code[offset++] = registers[index];
        code[offset++] = values[index] & 0xff;
        code[offset++] = (values[index] >> 8) & 0xff;
        code[offset++] = (values[index] >> 16) & 0xff;
        code[offset++] = (values[index] >> 24) & 0xff;
    }
    code[offset++] = 0xcd;
    code[offset++] = 0x80;
    return offset;
}

/* A task of the guest with its own address space, its own files and its own
 * signals. */
static struct task *signal_exit_check_task(struct tgroup *group, struct task *parent) {
    struct task *task = task_create_(parent);
    if (task == NULL)
        return NULL;
    struct mm *mm = mm_new();
    if (mm == NULL)
        goto fail;
    task_set_mm(task, mm);
    task->fs = fs_info_new();
    if (task->fs == NULL)
        goto fail;
    /* The task needs a working directory, so the release of the files of the
     * task has something to close. */
    struct fd *root = adhoc_fd_create(&realfs_fdops);
    if (root == NULL)
        goto fail;
    root->real_fd = -1;
    root->stat.rdev = dev_make(0, 0);
    task->fs->root = root;
    task->fs->pwd = fd_retain(root);
    task->sighand = sighand_new();
    if (task->sighand == NULL)
        goto fail;
    task->group = group;
    lock(&pids_lock);
    list_add_tail(&group->threads, &task->group_links);
    unlock(&pids_lock);
    return task;

fail:
    if (task->fs != NULL)
        fs_info_release(task->fs);
    if (task->mm != NULL)
        mm_release(task->mm);
    if (task->sighand != NULL)
        sighand_release(task->sighand);
    lock(&pids_lock);
    task_destroy(task);
    unlock(&pids_lock);
    return NULL;
}

/* Releases a task of the guest that never ran.
 *
 * The kernel releases the tasks that ran themselves, so a task that never ran
 * is released by the check. */
static void signal_exit_check_release(struct task *task) {
    if (task == NULL)
        return;
    struct fdtable *files = task_detach_files(task);
    if (files != NULL)
        fdtable_release(files);
    if (task->mm != NULL)
        mm_release(task->mm);
    if (task->fs != NULL)
        fs_info_release(task->fs);
    if (task->sighand != NULL)
        sighand_release(task->sighand);
    lock(&pids_lock);
    list_remove(&task->group_links);
    task_destroy(task);
    unlock(&pids_lock);
}

/* Puts the code of the guest into the page of the task. */
static bool signal_exit_check_code(struct task *task, const uint8_t *code, size_t length) {
    write_wrlock(&task->mem->lock);
    int err = pt_map_nothing(task->mem, SIGNAL_EXIT_CHECK_PAGE, 1, P_READ | P_WRITE);
    write_wrunlock(&task->mem->lock);
    if (err < 0)
        return false;
    struct task *previous = current;
    current = task;
    int failed = user_write(SIGNAL_EXIT_CHECK_CODE, code, length);
    current = previous;
    if (failed)
        return false;
    task->cpu.eip = SIGNAL_EXIT_CHECK_CODE;
    return true;
}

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
int guest_runtime_check_blocked_signal_exit(void) {
    int result = 1;

    /* The kernel interrupts the thread of a task with a signal of the host
     * when a signal of the guest arrives for it, so the host needs the
     * handler of that signal. */
    establish_signal_handlers();

    /* The host starts the guest on a thread that blocks SIGUSR1: the threads
     * of the guest inherit that mask. */
    sigset_t sigusr1;
    sigset_t previous;
    sigemptyset(&sigusr1);
    sigaddset(&sigusr1, SIGUSR1);
    pthread_sigmask(SIG_BLOCK, &sigusr1, &previous);

    int data_pipe[2] = {-1, -1};
    int ready_pipe[2] = {-1, -1};
    struct tgroup *group = NULL;
    struct tgroup *parent_group = NULL;
    struct task *parent = NULL;
    struct task *leader = NULL;
    struct task *reader = NULL;
    bool group_ended = false;
    bool reader_started = false;

    if (pipe(data_pipe) != 0 || pipe(ready_pipe) != 0)
        goto out;
    group = check_group_new();
    parent_group = check_group_new();
    if (group == NULL || parent_group == NULL)
        goto out;

    /* The leader of the group of the guest has a parent, or the exit of the
     * group would take the host down with it. */
    parent = task_create_(NULL);
    if (parent == NULL)
        goto out;
    parent->group = parent_group;
    parent_group->leader = parent;
    parent->sighand = sighand_new();

    leader = signal_exit_check_task(group, parent);
    if (leader == NULL)
        goto out;
    group->leader = leader;
    leader->tgid = leader->pid;
    reader = signal_exit_check_task(group, parent);
    if (reader == NULL)
        goto out;
    reader->tgid = leader->pid;

    /* The files of the reader: the pipe it waits for, and the pipe it
     * announces itself in. */
    struct fdtable *reader_files = fdtable_new(8);
    if (IS_ERR(reader_files))
        goto out;
    reader->files = reader_files;
    struct task *previous_current = current;
    current = reader;
    struct fd *data_fd = adhoc_fd_create(&realfs_fdops);
    if (data_fd == NULL) {
        current = previous_current;
        goto out;
    }
    data_fd->real_fd = data_pipe[0];
    /* The end of the pipe belongs to the file of the reader now: the file
     * closes it when the task lets go of its files, and the check must not
     * close it a second time. */
    data_pipe[0] = -1;
    data_fd->stat.rdev = dev_make(0, 0);
    int data_number = f_install(data_fd, 0);
    struct fd *ready_fd = adhoc_fd_create(&realfs_fdops);
    if (ready_fd == NULL) {
        current = previous_current;
        goto out;
    }
    ready_fd->real_fd = ready_pipe[1];
    ready_pipe[1] = -1;
    ready_fd->stat.rdev = dev_make(0, 0);
    int ready_number = f_install(ready_fd, 0);
    current = previous_current;
    if (data_number < 0 || ready_number < 0)
        goto out;

    /* The code of the reader: it announces itself, waits for data that never
     * comes, and ends when the host closes the pipe. */
    /* Every call of the guest takes 22 bytes, and the reader makes three of
     * them. */
    uint8_t code[96];
    size_t length = 0;
    length += signal_exit_check_call(code + length, GUEST_SYS_WRITE, ready_number,
                                      SIGNAL_EXIT_CHECK_BUFFER, 1);
    length += signal_exit_check_call(code + length, GUEST_SYS_READ, data_number,
                                      SIGNAL_EXIT_CHECK_BUFFER, 1);
    length += signal_exit_check_call(code + length, GUEST_SYS_EXIT, 0, 0, 0);
    if (!signal_exit_check_code(reader, code, length))
        goto out;

    /* The code of the leader: it ends the group of the guest. */
    length = signal_exit_check_call(code, GUEST_SYS_EXIT_GROUP, 0, 0, 0);
    if (!signal_exit_check_code(leader, code, length))
        goto out;

    /* The guest starts: the reader first, so it is inside its read before
     * the leader ends the group. Both tasks run in the thread of the kernel,
     * so both of them take the mask of this thread. */
    task_start(reader);
    reader_started = true;

    struct pollfd poll_fd = {.fd = ready_pipe[0], .events = POLLIN};
    if (poll(&poll_fd, 1, SIGNAL_EXIT_CHECK_LIMIT_MS) != 1)
        goto out;
    char byte = 0;
    if (read(ready_pipe[0], &byte, 1) != 1)
        goto out;
    usleep(SIGNAL_EXIT_CHECK_SETTLE_MS * 1000);

    task_start(leader);

    /* The parent sees the exit of the guest when the leader of the group is
     * a zombie: the group ended, so the reader died with it. */
    bool ended = false;
    for (int waited_ms = 0; waited_ms < SIGNAL_EXIT_CHECK_LIMIT_MS; waited_ms++) {
        lock(&pids_lock);
        ended = leader->zombie;
        unlock(&pids_lock);
        if (ended)
            break;
        usleep(1000);
    }
    result = ended ? 0 : 1;

out:
    /* The reader of the guest waits for data that never comes: the pipe is
     * closed, so the wait ends, the kill of the group is delivered and the
     * task ends. */
    if (data_pipe[1] >= 0) {
        close(data_pipe[1]);
        data_pipe[1] = -1;
    }
    for (int waited_ms = 0; waited_ms < 2000; waited_ms++) {
        lock(&pids_lock);
        group_ended = group != NULL && list_empty(&group->threads);
        unlock(&pids_lock);
        if (group_ended)
            break;
        usleep(1000);
    }
    /* The ends that the reader did not take belong to the check. */
    if (data_pipe[0] >= 0)
        close(data_pipe[0]);
    if (ready_pipe[0] >= 0)
        close(ready_pipe[0]);
    if (ready_pipe[1] >= 0)
        close(ready_pipe[1]);

    bool tasks_gone = false;
    if (!reader_started) {
        /* The reader of the guest never ran, so the check holds the tasks of
         * the guest: it ends them itself. */
        signal_exit_check_release(reader);
        signal_exit_check_release(leader);
        tasks_gone = true;
    } else if (group_ended) {
        /* The kernel let the tasks of the guest go: the reader ended itself,
         * and the leader is the only task of the group that the kernel does
         * not destroy, because the parent of the guest never reaps it. */
        lock(&pids_lock);
        task_destroy(leader);
        unlock(&pids_lock);
        tasks_gone = true;
    } else {
        /* The reader of the guest still runs: it uses the group of the guest,
         * the leader of the group and the parent of the leader, so none of
         * them is let go here. */
        os_log_with_type(OS_LOG_DEFAULT, OS_LOG_TYPE_ERROR,
                         "[LegHost] the guest of the check did not end");
    }
    if (tasks_gone) {
        if (parent != NULL) {
            sighand_release(parent->sighand);
            lock(&pids_lock);
            task_destroy(parent);
            unlock(&pids_lock);
        }
        free(parent_group);
        free(group);
    }
    pthread_sigmask(SIG_SETMASK, &previous, NULL);
    return result;
}

/* The executable of the process of the exe check. Its close takes a while, so
 * a read of the /proc that still finds the file comes while it is closed. */
#define EXE_CHECK_PATH "/bin/check"
#define EXE_CHECK_CLOSE_US 1000
/* The pause between two reads, so the exit gets the lock of the tasks. */
#define EXE_CHECK_PAUSE_US 10

static atomic_bool exe_check_closed;
static atomic_bool exe_check_read_after_close;

static int exe_check_close(struct fd *UNUSED(fd)) {
    atomic_store(&exe_check_closed, true);
    usleep(EXE_CHECK_CLOSE_US);
    return 0;
}

static int exe_check_getpath(struct fd *UNUSED(fd), char *buf) {
    if (atomic_load(&exe_check_closed))
        atomic_store(&exe_check_read_after_close, true);
    strcpy(buf, EXE_CHECK_PATH);
    return 0;
}

static const struct fd_ops exe_check_fdops = {.close = exe_check_close};
static const struct fs_ops exe_check_fs = {.getpath = exe_check_getpath};
static struct mount exe_check_mount = {.point = "", .fs = &exe_check_fs};

/* Reads the entries of the /proc that use the memory of a process, and returns
 * the result of the read of exe. */
static int exe_check_read(pid_t_ pid, char *path) {
    static const char *const shown[] = {"auxv", "cmdline", "maps"};
    struct proc_entry entry = {.pid = pid};
    for (size_t index = 0; index < sizeof(shown) / sizeof(shown[0]); index++) {
        struct proc_data text = {0};
        entry.meta = proc_check_entry(shown[index]);
        entry.meta->show(&entry, &text);
        free(text.data);
    }

    char byte = 0;
    struct proc_data memory = {.data = &byte, .size = 1, .capacity = 1};
    entry.meta = proc_check_entry("mem");
    entry.meta->pread(&entry, &memory, 0);
    entry.meta->pwrite(&entry, &memory, 0);

    entry.meta = proc_check_entry("exe");
    return entry.meta->readlink(&entry, path);
}

/* Starts one process, reads its /proc while it ends, and reaps it. */
static bool exe_check_round(struct task *parent) {
    struct tgroup *group = check_group_new();
    if (group == NULL)
        return false;
    struct task *task = signal_exit_check_task(group, parent);
    if (task == NULL) {
        free(group);
        return false;
    }
    group->leader = task;
    pid_t_ pid = task->pid;

    char path[MAX_PATH] = "";
    pthread_t thread;
    struct mm *mm = task->mm;
    mm->argv_start = mm->argv_end = mm->auxv_start = mm->auxv_end = 0;
    mm->exefile = fd_create(&exe_check_fdops);
    if (mm->exefile == NULL)
        goto fail;
    mount_retain(&exe_check_mount);
    mm->exefile->mount = &exe_check_mount;
    atomic_store(&exe_check_closed, false);
    atomic_store(&exe_check_read_after_close, false);

    if (exe_check_read(pid, path) != 0 || strcmp(path, EXE_CHECK_PATH) != 0)
        goto fail;
    if (pthread_create(&thread, NULL, proc_check_exit, task) != 0)
        goto fail;
    int result;
    while ((result = exe_check_read(pid, path)) == 0)
        usleep(EXE_CHECK_PAUSE_US);
    pthread_join(thread, NULL);
    bool passed = result == _ESRCH && exe_check_read(pid, path) == _ESRCH &&
        !atomic_load(&exe_check_read_after_close);

    lock(&pids_lock);
    task_destroy(task);
    unlock(&pids_lock);
    free(group);
    return passed;

fail:
    signal_exit_check_release(task);
    free(group);
    return false;
}

int guest_runtime_check_exit_exe_race(int rounds) {
    int passed = 0;
    struct tgroup *group = check_group_new();
    struct task *parent = task_create_(NULL);
    if (group != NULL && parent != NULL) {
        parent->group = group;
        group->leader = parent;
        while (passed < rounds && exe_check_round(parent))
            passed++;
    }
    if (parent != NULL) {
        lock(&pids_lock);
        task_destroy(parent);
        unlock(&pids_lock);
    }
    free(group);
    return passed;
}

#define FILES_CHECK_THREADS 4
#define FILES_CHECK_FILES 32

/* The commands of fcntl of a Linux guest. */
#define FILES_CHECK_DUPFD 0
#define FILES_CHECK_GETFD 1
#define FILES_CHECK_SETFD 2
#define FILES_CHECK_DUPFD_CLOEXEC 1030

static const struct fd_ops files_check_ops;

struct files_check_thread {
    struct task *task;
    atomic_bool *start;
    bool passed;
};

static bool files_check_marked(fd_t f) {
    return f >= 0 && sys_fcntl(f, FILES_CHECK_GETFD, 0) == 1;
}

static void *files_check_run(void *context) {
    struct files_check_thread *thread = context;
    current = thread->task;
    while (!atomic_load(thread->start))
        ;
    thread->passed = true;
    for (int index = 0; index < FILES_CHECK_FILES && thread->passed; index++) {
        /* musl marks the file with fcntl after each open with O_CLOEXEC. */
        struct fd *file = fd_create(&files_check_ops);
        fd_t f = file == NULL ? -1 : f_install(file, 0);
        sys_fcntl(f, FILES_CHECK_SETFD, 1);
        bool marked = files_check_marked(f);
        fd_t copy = sys_fcntl(f, FILES_CHECK_DUPFD_CLOEXEC, 0);
        marked = marked && files_check_marked(copy);
        marked = marked && sys_dup3(f, copy, O_CLOEXEC_) == (dword_t) copy &&
            files_check_marked(copy);
        sys_ioctl(f, FIONCLEX_, 0);
        sys_ioctl(f, FIOCLEX_, 0);
        thread->passed = marked && files_check_marked(f);
    }
    current = NULL;
    return NULL;
}

static bool files_check_round(struct task **tasks) {
    struct fdtable *table = fdtable_new(1);
    if (IS_ERR(table))
        return false;
    atomic_bool start = false;
    struct files_check_thread threads[FILES_CHECK_THREADS];
    pthread_t ids[FILES_CHECK_THREADS];
    int started = 0;
    for (; started < FILES_CHECK_THREADS; started++) {
        tasks[started]->files = table;
        threads[started] = (struct files_check_thread) {.task = tasks[started], .start = &start};
        if (pthread_create(&ids[started], NULL, files_check_run, &threads[started]) != 0)
            break;
    }
    atomic_store(&start, true);
    bool passed = started == FILES_CHECK_THREADS;
    for (int index = 0; index < started; index++) {
        pthread_join(ids[index], NULL);
        passed = passed && threads[index].passed;
    }
    for (int index = 0; index < FILES_CHECK_THREADS; index++)
        tasks[index]->files = NULL;
    fdtable_release(table);
    return passed;
}

/* Makes count tasks of one group. Returns false when one could not be made; the
 * caller releases what was made either way. */
static bool files_check_tasks(struct tgroup *group, struct task **tasks, int count) {
    for (int index = 0; index < count; index++) {
        tasks[index] = group == NULL ? NULL : task_create_(NULL);
        if (tasks[index] == NULL)
            return false;
        tasks[index]->group = group;
    }
    return true;
}

static void files_check_release(struct tgroup *group, struct task **tasks, int count) {
    lock(&pids_lock);
    for (int index = 0; index < count; index++)
        if (tasks[index] != NULL)
            task_destroy(tasks[index]);
    unlock(&pids_lock);
    free(group);
}

int guest_runtime_check_files_race(int rounds) {
    struct task *tasks[FILES_CHECK_THREADS] = {0};
    struct tgroup *group = check_group_new();
    int passed = 0;
    if (files_check_tasks(group, tasks, FILES_CHECK_THREADS))
        while (passed < rounds && files_check_round(tasks))
            passed++;
    files_check_release(group, tasks, FILES_CHECK_THREADS);
    return passed;
}

int guest_runtime_check_negative_dup(int *dup3_result, int *dupfd_result) {
    struct task *previous = current;
    struct task *task = NULL;
    struct tgroup *group = check_group_new();
    struct fdtable *table = fdtable_new(1);
    struct fd *file = fd_create(&files_check_ops);
    bool ready = files_check_tasks(group, &task, 1) && !IS_ERR(table) && file != NULL;
    if (ready) {
        task->files = table;
        current = task;
        fd_t f = f_install(file, 0);
        *dup3_result = sys_dup3(f, -1, 0);
        *dupfd_result = sys_fcntl(f, FILES_CHECK_DUPFD, -1);
        current = previous;
        task->files = NULL;
    } else if (file != NULL) {
        fd_close(file);
    }
    if (!IS_ERR(table))
        fdtable_release(table);
    files_check_release(group, &task, 1);
    return ready ? 0 : 1;
}
#endif
