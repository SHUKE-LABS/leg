# Local changes to the vendored iSH tree

The tree under `vendor/ish` is the upstream iSH tree at the revision in
`ISH_REVISION`, plus the changes listed here. Everything else is upstream
material.

## `emu`: `movmskps` (single precision)

Upstream implements `movmskpd` (`0f 50 /r` with a memory operand) in the
single precision decode branch of `emu/decode.h`, but it does not implement
`movmskps` at all. The pinned guest bundle is built for
`i686-unknown-linux-musl`, and rustc enables `sse` and `sse2` for that
target, so the guest programs contain `movmskps` instructions. Without the
instruction the guest dies with `SIGILL` before it can draw anything.

The change adds the missing instruction:

- `emu/vec.c`: `vec_fmovmask_s128` moves the sign bits of the four single
  precision lanes of an XMM register into the low four bits of the
  destination.
- `emu/vec.h`: the declaration of that helper.
- `emu/decode.h`: the `0x50` opcode in the single precision branch now
  dispatches on the form of the operand. A register operand is `movmskps`
  and takes the four bit mask; a memory operand is `movmskpd` and keeps
  the two bit mask that upstream implemented.

`movmskpd` with a register operand is not a valid encoding, so the two
forms cannot be confused.

This is the only instruction the pinned guest bundle needs that the
vendored emulator did not implement.

## `emu`: `movlhps`, `movhlps` and `shufps`

Upstream decodes these instructions but gives them wrong results. The guest
programs since v0.52.8 use `movlhps` and `shufps` to build strings, so the
guest got a string with a null pointer and died with `SIGSEGV` in its first
turn.

- `emu/decode.h`: `0f 16` and `0f 12` are `movhps` and `movlps` with a memory
  operand, and `movlhps` and `movhlps` with a register operand. Upstream took
  the register operand from the general registers. The register form now takes
  it from the XMM registers.
- `emu/vec.c`, `emu/vec.h`: `vec_movlh_ps128` and `vec_movhl_ps128` move the
  half of the register for these forms.
- `emu/vec.c`: `vec_shuffle_ps128` wrote the first lane of the destination
  before it read the others. It now reads its operands first.

`GuestRuntimeKernelTests` checks the results.

## `fs/sock` and `fs/IshBridgeSocketHook`: the fixed LegHost capability socket

The iSH Unix socket namespace normally maps every guest socket to another
socket inside the emulator process. The native `leg-bridge` client needs one
host-owned endpoint instead. The vendored hook provisions the fixed guest path
`/run/leghost-bridge.sock` in the fake filesystem, records its inode, and maps
that inode to the per-session private Unix socket path the host supplies. The
socket skips iSH's in-process peer-pointer handshake because the peer is the
host listener. The path is registered by the host, never selected by a guest
request; the hook removes only the endpoint inode it made and retains its
record if cleanup needs to be retried. All other guest Unix sockets retain the
upstream behavior.

## `kernel/uname.c`: bound host names

Darwin can return a host nodename longer than iSH's fixed 65-byte guest
hostname field. The copy into the guest `uname` structure is bounded and
always NUL-terminated, so a long CI runner name cannot overflow the runtime.

## `fs/proc`: the `exe` link of a task without an address space

`fs/proc/pid.c` answers the other `/proc/<pid>` entries with a check for a
task that has no address space: a task that is on its way out has already
released its memory, and `task->mm` is `NULL` for it. The `exe` link did not
have that check and dereferenced `task->mm` directly, so a `readlink` of
`/proc/<pid>/exe` for such a task took the whole emulator down with a
segmentation fault inside the host.

The change adds the check the other handlers already have: a task without an
address space, or without an executable in it, has no `exe` link to point at,
so the read fails with `ESRCH` instead of crashing the emulator.

## `fs/sock`: the socket timeout options

A guest that set a read or a write timeout on a socket had its `setsockopt`
refused with `EINVAL`, so every program that bounded its socket reads, a HTTP
client among them, failed before it sent anything.

Two things were wrong:

- The emulator initially knew neither timeout ABI: legacy Linux uses
  `SO_RCVTIMEO`/`SO_SNDTIMEO` at 20 and 21, while musl 1.2 time64 uses the
  `*_NEW` IDs 66 and 67. The guest asks for the IDs belonging to its ABI, so
  the option was unknown and the emulator refused it.
- The value of a timeout has two guest layouts: older i386 binaries use two
  32-bit fields, while musl 1.2 time64 binaries use two 64-bit fields. The
  host may use a different layout, and the kernel checks the length of the
  value it is given, so the hook accepts either guest layout and translates it
  in both directions.

The change gives the two options the numbers a Linux guest uses and
translates the timeout in both directions: the guest's timeval goes out as the
host's, and the host's comes back as the guest's.

## `kernel/exit.c`: the mark of a task that is on its way out

`do_exit` released the files of the task before it marked the task as
exiting, and the mark was made in the part of the exit that holds
`pids_lock`. A walker of the tasks that held `pids_lock` could therefore see
a task that was not marked, and the files of that task could be gone already:
the table of files of the task was freed while the walker held a pointer to
it.

The change moves the mark to the front of the exit: the task is marked as
exiting under `pids_lock` before it lets go of its files, and the mark that
the exit made later is gone. A walker that holds `pids_lock` sees a task that
holds its files, or a task that is marked. The two cannot both be true.

The detaching of the files is part of the mark now. The exit released the
table of the files outside of `pids_lock` and set the files of the task to
none only after the release, so a walker that held `pids_lock` and came in
between the mark and the release saw a task that holds a table that is on its
way to be freed. The table of the files is detached under `pids_lock` with
the mark, and the table that was detached is let go after the lock is let go.
A walker that holds `pids_lock` sees either a task that holds its files, or
a task that holds none, and the table of a task that is let go cannot be
freed while such a walker holds it.

## `fs/fd.c`: `fdtable_retain` keeps a table of files alive

`fdtable_release` frees the table of files when its reference count falls to
zero, and the count is not protected by the lock of the table on the path
that raises it.

The change adds `fdtable_retain`: it takes the lock of the table, raises the
reference count, and lets the lock go. A caller that holds a table this way
keeps the table and the files in it alive until it lets the table go with
`fdtable_release`. The files of a table that a task owns stay open until then,
even when the task that owns the table lets it go.

## `kernel/fork.c`: the files of a task that is made

Two things in `copy_task` touched the files of a task without the lock that
the tables of files need.

- A task that is made with `CLONE_FILES_` shares the table of files of its
  parent, and the count of the table was raised without the lock of the
  table. The count is now raised with `fdtable_retain`, which takes the lock
  of the table, like every other raise of the count.
- A task that could not be made let go of its files with `fdtable_release`
  outside of `pids_lock`, and the task kept the pointer to the table that was
  gone until the task was destroyed. The files are now let go under
  `pids_lock`, and the files of the task are set to none, so a walker of the
  tasks that holds `pids_lock` skips the task.

## `kernel/task.c`: `tasks_end_data_waits` ends the waits that wait for data

The signal of a kill stays pending until the task runs the next instruction
of the guest, and a task that waits in a system call of the host does not run
that instruction until the system call returns. A task that waits for data
therefore stays in that wait after the kill, and a host that stops a guest
needs to end that wait.

The kernel has an API for that now:

- `kernel/task.c`: `tasks_end_data_waits` walks the tables of files of the
  tasks and ends the wait of every file that waits for data: the socket of
  the guest is shut down, and a byte is written into the pipe of the guest.
  The task that waits wakes up, and the kill that is pending lands before the
  guest runs another instruction.
- `kernel/task.h`: the declaration of `tasks_end_data_waits`.

The walk is done in the kernel and not in the host, because the files of a
task belong to the task: the task frees them when it exits, and a host that
reads them while the task exits reads memory that is gone. The walk holds
`pids_lock` the whole time, and every path that lets go of the files of a
task holds that lock: a task that exits marks itself as exiting under the
lock before it lets go of its files, and a task that could not be made lets
go of its files under the lock as well. A table of files therefore cannot be
freed while the walk runs, and the walk keeps every table alive with
`fdtable_retain` while it walks it as well, so a task that exits in the
meantime leaves its table behind: the files of the task are closed when the
last one that holds the table lets it go. A task that is on its way out is
left alone, because the mark of the exit comes before the release of the
files.

The API sends no signal of the guest: the guest may block a signal or ignore
it, and a host that stops a guest does not want to change what the guest
sees.

## `kernel/task.c`: `task_abandon` lets a task go

A task that never ran, a session of the host that could not start, is let go
by the host: the task is marked as exiting and its files are let go. The host
did that itself, outside of `pids_lock`, and it did it before the task was
marked, so a walk of the files of the tasks could see a task that holds a
table of files that is gone.

The kernel has an API for that now: `task_abandon` marks the task as exiting
and detaches its files under `pids_lock`, and lets the table that was
detached go after the lock is let go. A walk that holds `pids_lock` sees
either a task that holds its files or a task that is marked, and a table that
is detached is not walked any more. The host touches no table of files at all.

## `kernel/task.c`: `task_detach_files` detaches the files of a task

The mark of a task that is on its way out and the detaching of its files are
one step under `pids_lock`, and the exit of a task and the host that lets a
session that failed go do the same thing. The step is an API of its own now:
`task_detach_files` marks the task as exiting, detaches its files under
`pids_lock` and returns the table that was detached. The caller lets the
table go with `fdtable_release` after the lock is let go.

The exit of a task uses it, and `task_abandon` uses it, so the two paths
cannot drift apart again.

## `fs/proc/pid.c`: the walk of the files of a task

The host checks that the exit of a task and the walk of the files of a task
by the /proc do not race. The check needs the walk of the /proc itself: a
walk that is written in the host would not hold the locks the way the /proc
holds them.

`proc_pid_fd_walk` walks the files of a task the way the /proc walks them:
the lock of the tasks is held while the files of the task are read, and the
lock of the table of the files is taken while they are read. The walk is
bounded, so a task that is gone does not make it run forever.

## `fs/fd.c`: the bound of a file belongs to the table that is read

`fdtable_get` bounded the number of a file with the size of the table of
files of the task that reads, and not with the size of the table that is
read. Every caller that reads the table of the task that reads was
unaffected, but a caller that reads the table of another task, or a table
that was detached from its task, read past the end of the table. The
detaching of the files of a task is such a caller: the table is read while
the task holds no table any more, and the read took the host down.

The bound is the size of the table that is read now.

## `fs/proc/pid.c`: the files of a task that is let go

A task that is on its way out holds no files: it let them go. The directory
of the files of such a task was read as if the task still held a table of
files, and the read took the host down with a segmentation fault.

A task that holds no files has no files to show, and a file of it is not
there.

The check of the host walks the files of a task with the walk of the /proc
while the task lets its files go, and it holds for the exit of a task as
well: the files of a task that exits are detached under the lock of the
tasks, so the walk of the /proc sees either the files of the task or none.

## `fs/proc/pid.c`: a process that outlives its main thread

When the main thread of a process exits and another thread still runs, the
leader stays in the task table and is not a zombie yet, but `do_exit` already
cleared its `sighand` and its `fs`. Upstream reads both without a check, so
`ps`, which reads `/proc/<pid>/stat`, took the host down.

- `/proc/<pid>/stat` shows 0 for the ignored and caught signals of such a
  process. The other fields are unchanged.
- `/proc/<pid>/cwd` of such a process gets `ESRCH`.

`do_exit` clears `sighand` under `pids_lock`, which the read holds, but it
releases `fs` without that lock. A read of `cwd` at the moment the thread exits
can therefore still race.

## `fs/IshBridgeSocketHook.c`, `fs/sock.c`: the capability bridge endpoint

The LegHost guest reaches the host's capability listener at one fixed path,
`/run/leghost-bridge.sock`. The listener is a real Unix socket of the app at
a private host path; upstream rewrites every guest Unix socket path to
`/tmp/ishsock<pid>.<id>`, so the guest could not reach it.

- `fs/IshBridgeSocketHook.c` and `.h` (new): the host registers one
  generation and its listener path, then provisions a fake socket inode at
  the endpoint in the task context of the guest before the program runs, and
  cleans it up after a failed start or a stop. The hook holds the inode, so
  its socket id is stable, and removes only the inode it created: the node,
  its device and inode number, and the hold come together, so a start that
  fails after that still removes it, and the hold keeps fakefs from giving
  that inode number to another node. A cleanup whose lookup or unlink fails
  keeps the record and the hold, past the unregistration, until a cleanup or
  the next provision ends the record. A socket an earlier generation left at the endpoint is
  replaced; anything else there fails the start.
  `ish_bridge_socket_inject_faults` injects the failures and foreign sockets
  the checks of that cleanup need.
- `fs/fake.c`, `fs/fake.h`: `fakefs_mknod_stat` makes a node and returns its
  stat from the same transaction; `fakefs_mknod` is that call without the
  stat. The hook calls it under `inodes_lock`, as `generic_open` does, and
  takes its hold before the lock goes.
- `fs/sock.c`: `connect()` to the exact inode the hook provisioned is mapped
  onto the listener path, and skips the exchange of peer pointers that two
  iSH sockets make, since the listener is not an iSH socket. `bind()` and
  every other socket are unchanged.

The hook is in `meson.build`, `iSH.xcodeproj`, and the source list of
`scripts/build-ish-runtime.sh`.

## `fs/tty.c`: deliver window-change signals outside tty locks

`tty_set_winsize` now records the foreground process group while holding the
tty lock, releases that lock, and only then sends `SIGWINCH`. The `TIOCSWINSZ_`
path defers the same signal until `tty_ioctl` has released both the slave and,
when called through a pty master, the master lock. The LegHost host-resize
caller uses the unlocked helper, so a guest that reaps a child while its
terminal is resized cannot take `tty->lock` and `pids_lock` in the opposite
order.

`app/Terminal.m` calls `tty_set_winsize` without taking `tty->lock`; the helper
owns that lock and delivers `SIGWINCH` after releasing it.

## `kernel/futex.c`: `FUTEX_WAIT_BITSET`

Upstream answers `ENOSYS` to `FUTEX_WAIT_BITSET`. Rust's standard library uses
it for every timed wait, so a timed wait of the guest returned at once and its
caller spun until the timeout, with one line in the device log per call.

`sys_futex` implements the operation now:

- The timeout is an absolute deadline on the guest's `CLOCK_MONOTONIC`, or on
  its `CLOCK_REALTIME` with `FUTEX_CLOCK_REALTIME`. The wait does not report
  `ETIMEDOUT` before that clock reaches the deadline. A deadline that is not a
  valid time gets `EINVAL`.
- Only the match-any bitset (`0xffffffff`) is supported. A zero bitset gets
  `EINVAL`, any other still gets `ENOSYS`.
- A realtime clock that is set forward during a wait does not end the wait
  early: the kernel reads the clock again only when the wait it computed ends.

Two changes reach `FUTEX_WAIT` as well. A waiter that a wake already took off
the queue returns 0, not `ETIMEDOUT`. The condition of the wait is made with
`cond_init`, as `util/sync.h` asks; without it a timed wait ends at once when
the kernel is built on Linux.

## `tools/fakefs.c`, `fs/fake-db.c`: the type of the root entry

An archive without an entry for `/` gets one from the importer. Upstream writes
it with mode `0755` and no type, so `stat("/")` did not say directory and
busybox `mkdir -p` failed for every absolute path. LegHost leaves `/` out of
the archive it imports, so every root had such an entry.

- `tools/fakefs.c`: the importer writes the entry with mode `040755`.
- `fs/fake-db.c`: `fake_db_init` adds the directory type to a root entry that
  has no type, because LegHost keeps an imported root across app updates. It
  does not write an entry that has a type.

`guest_provision_test.c` checks the import, and `GuestRuntimeKernelTests` the
repair.

## `kernel/time.c`: a sleep of the guest ends with a signal

`sys_nanosleep` called the `nanosleep` of the host. The wait of the host does
not end when a signal of the guest arrives, so a guest that slept could not be
stopped: the kill of the host stayed pending, the sleep ran to its end, and
the host that stopped such a session gave up after five seconds and reported
that the guest of the session did not stop.

The sleep waits in the kernel now, the way the other waits of the kernel do:

- The wait is on the condition of the task (`current->pause`) under the lock
  of the signals of the task (`current->sighand->lock`), with the time that is
  left as the timeout, the way `sys_rt_sigtimedwait` waits. A signal of the
  task ends the wait of the condition, and the signal ends the wait of the
  guest.
- The deadline of the sleep is a monotonic deadline, read before the first
  wait. The wait is taken again with the time that is left until the deadline
  passes, because `wait_for` answers 0 for a wake without a signal and
  `_ETIMEDOUT` before it looks for a signal.
- A signal that ends the wait answers `EINTR`, and the time that is left of
  the sleep is written to the guest, the way a Linux guest is told. The time
  that is left is computed from the same clock as the deadline and never goes
  below zero.
- The check of the host on the request is kept. The seconds of the guest are
  read as a signed 32-bit value: `struct timespec_` holds them in an
  unsigned `dword_t`, and a negative second must not become a sleep of
  decades. A negative second and a nanosecond part outside 0..999999999 are
  `EINVAL`.

## `kernel/init.c`: `establish_signal_handlers` is not static

The kernel interrupts the thread of a task with `SIGUSR1` of the host when a
signal of the guest arrives for it, so the host needs the handler of that
signal: without it the default action of the signal would take the host down.
The runtime installs the handler when it boots. A host that drives the kernel
without booting it, such as the check of the sleep of the guest in the
LegHost app, installs the handler itself, so the function is not static any
more and is declared in `kernel/init.h`.

## `kernel/task.c`: a guest thread takes the signal that ends its wait

The kernel interrupts the thread of a task with `SIGUSR1` of the host when a
signal of the guest arrives for it, so that a task that waits in a system
call of the host wakes up. A signal that is blocked stays pending, and a
thread of the host that blocks `SIGUSR1` passes that mask to the threads it
starts: every thread of the guest inherits the mask of the thread that
started the guest, and a guest thread that waits for data waits for ever,
because the signal that ends the wait never arrives.

The iOS host starts the guest on a worker of libdispatch, and those workers
block `SIGUSR1`. A turn of the guest that failed at its start therefore never
ended: the reader of the supervisor kept the pipes of the output, and the
program of the guest stayed on `Running` for ever.

- `kernel/task.c`: `task_thread` unblocks `SIGUSR1` for itself before it runs
  the task, so the mask of the thread that started the guest does not matter.
- `kernel/task.c`: the comment above `tasks_end_data_waits` says what is
  true now. The read of the host is interrupted by a signal, and the walk
  stays for the wait that a signal does not reach: a task that is between the
  last check of a pending signal and the start of its read waits for data
  that never comes.

## `kernel/task.c`, `fs/proc/pid.c`: the memory of a task that exits

`do_exit` released the address space of the task and cleared `task->mm` only
after that, without `general_lock`. A read of `/proc/<pid>/exe` in between
followed an `exefile` that was freed and took the host down. `task->mem` was
never cleared, so `maps` and `mem` could read freed memory after the exit too.

- `kernel/task.c`: `task_detach_mm` clears `mm` and `mem` under `general_lock`
  and returns the address space, and the caller releases it after the lock is
  let go. `do_exit` uses it, and so does the path of `copy_task` that gives up
  a task it could not make.
- `fs/proc/pid.c`: `exe`, `auxv` and `cmdline` already read under
  `general_lock` with a check of `mm`. `maps` and `mem` take the lock now. For
  a task without memory `maps` is empty and `mem` fails with `ESRCH`.
- `kernel/ptrace.c`: a tracee that is killed while it is stopped exits and
  still counts as stopped. The peek and the poke of its memory take the lock
  too, and fail with `EFAULT` when the memory is gone.

## `fs/fd.c`, `kernel/fs.c`: the table of files that threads share

The threads of a process share one table of files. A thread that opens a file
can expand the table, which frees the `files` and `cloexec` arrays it had.
Upstream used the table without its lock in `dup3`, in `fcntl` (`F_DUPFD`,
`F_DUPFD_CLOEXEC`, `F_GETFD`, `F_SETFD`) and in `ioctl` (`FIOCLEX`,
`FIONCLEX`), so a thread could write to an array that was gone. That corrupted
the heap, and a later `malloc` took the host down. musl marks the file with
`F_SETFD` after each `open` with `O_CLOEXEC`, so threads that open files at the
same time were enough.

- These calls look the file up and use the table under its lock now.
  `f_set_cloexec` is the one place that sets the mark of an open file.
- `dup3` to a negative number gets `EBADF`, and `F_DUPFD` from one gets
  `EINVAL`. Upstream wrote before the array, or ended the host with an assert.
- An `F_DUPFD_CLOEXEC` that fails sets no mark.

`GuestRuntimeKernelTests` checks both.
