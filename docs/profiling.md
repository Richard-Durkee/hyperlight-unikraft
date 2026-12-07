# Profiling

`hluk run --profile` (or `HLUK_PROFILE=1`, or `SandboxBuilder::profile(true)` from the library) records where a sandbox's time goes, seen from the host, and prints it when the run ends. `--profile=guest` adds the guest kernel's page faults and system calls ([below](#guest-counters)).

```sh
hluk run --cold --profile --initrd build-elfloader/quickjs-rootfs.cpio examples/quickjs/handler.js \
  --call handler --input '{"name":"x"}'
```

```
hluk profile (host side)                    count    total ms    mean µs     max µs    exits
entry Exec                                      1       0.205      205.4      205.4      2.0
  guest                                         1       0.205      204.9      204.9
  host functions                                1       0.001        0.6        0.6
entry Call                                      1       0.096       95.8       95.8      1.0
  guest                                         1       0.095       95.5       95.5
  host functions                                1       0.000        0.3        0.3
boot: evolve (cold boot)                        1      42.215    42214.8    42214.8
host GetTscHz                                   1      20.070    20070.0    20070.0
host Yield                                      3       0.001        0.3        0.3
...
```

| Row | What it measures |
|---|---|
| `entry NAME` | One VM entry (`step`, `resume`, `Exec`, `Call`, …), wall time. `exits` is the mean number of host function calls it made, one VM exit each. |
| `guest` | The entry's time outside host functions: the guest running, plus the VM exits and entries themselves. |
| `host functions` | The entry's time inside host functions. |
| `host NAME` | Each host function hluk registers, across all entries. |
| `halt submissions` | Preparing returned batches after the guest halted, outside the VM entry; not a host-call exit. |
| `restore: hyperlight` | Hyperlight's own restore, before the `resume` entry. |
| `boot: …` | A cold boot (`evolve`), or a sandbox started from a snapshot. |

From the library, `AppSandbox::profile()` gives the report (`report()`) and a way to start over after a warm-up (`reset()`). Off, the profiler costs one atomic load per entry and host function.

The `exits` column counts instrumented host calls, not every hypervisor exit:
it excludes the final halt, page faults and other hypervisor handling.
Normal idle submission/yield now travels in the guest-call return value, so a
warmed-up call can show `0.0` host-call exits while still halting once.
The example above illustrates the report layout, not current exit counts.

The host side tells guest time from host time, and counts exits, but not what the guest spent its time on. `--profile=guest` adds what the guest kernel counted.

## Guest counters

`hluk run --profile=guest` (or `HLUK_PROFILE=guest`, or `SandboxBuilder::profile_guest(true)`; a plain `--profile` overrides `HLUK_PROFILE=guest`) also asks the kernel for its page faults and system calls. It sends them at the end of every VM entry, and the report adds them per entry, under the host side:

```sh
hluk run --cold --profile=guest --initrd q1.cpio --entry "/bin/app q1 /mnt/data/lineitem_sf1.parquet 4" \
  --scratch-mb 1024 --mount data:/mnt/data:ro
```

```
hluk profile (guest side)                   count    total ms    mean µs
boot
  page faults                                3955      10.106        2.6
    copy-on-write                               3       0.010        3.5
  pages mapped                               3952
  system calls                             199711    4883.793       24.5
syscall pread64                               213    3828.465    17974.0
syscall openat                                221     856.174     3874.1
syscall clock_gettime                      198093      55.415        0.3
...
```

An entry-point program runs during the cold boot, so its counters are under `boot`. A driver's calls are under their entries (`entry Exec`, `entry step`, ...).

| Row | What it counts |
|---|---|
| `page faults` | Faults the kernel handled: copy-on-write faults on snapshot pages, and demand faults that mapped memory. The time is from the handler's start to the page mapped, so exception entry and exit are not in it. |
| `copy-on-write` | Of those, the copy-on-write ones. |
| `pages mapped` | Pages the demand faults mapped. Pages a system call maps up front (`mmap` with `MAP_POPULATE`) are not faults and are not here. A system call that writes into fresh memory (a hostfs `read` into a new buffer) faults like the program would, and those faults are here and in the call's time. |
| `system calls` | Binary system calls that returned (a successful `execve`, and `exit`, never do). The time is the time in the call less the time its thread was switched out (blocked, or yielding to another thread). Host calls the system call makes, such as hostfs reads, are in it. |
| `syscall NAME` | The ten system calls with the most time, all entries together. An entry that made more than about 130 different system calls reports only the first ones by number; the totals above still count every call. |

From the library, `Profile::guest()` returns the totals and `Profile::guest_by_entry()` the counters per entry, as `GuestCounters`.

Times are read in the guest from the CPU's counter: `CNTVCT_EL0` on arm64, which runs at 24 MHz on Apple silicon (about 42 ns a tick), and the TSC on x86_64. A single short call can read as 0 or one tick. Totals over many calls are what to look at.

The embedded kernel is built with the counters (`CONFIG_HYPERLIGHT_PROFILE`) on both architectures, and they are off until the host asks. Off, each system call costs one load and a branch, a page fault one or two (the copy-on-write handler's and ukvmem's), a thread switch two, and an entry one call that returns at once. On, each system call and thread switch reads the counter twice, a page fault two or three times, and every entry that counted anything makes one more host call, `GuestProfile`, to report. That call is shown as `host GuestProfile` and is not counted in `exits`. A kernel without the counters reports nothing, and the guest side says so.

The host turns the counters on with `hyperlight.profile=1` on the command line of a guest it boots. A guest restored from a snapshot follows its new host instead, so a snapshot taken with the counters on restores without them, and the other way round. After a restore, and on the first entry after the sandbox takes a snapshot of itself, the counters start over, and a system call that was in progress then is not counted.

For anything else, Unikraft's tracepoints (`UK_TRACEPOINT`, `CONFIG_LIBUKDEBUG_TRACEPOINTS`) or sampling the guest with `perf kvm --guest` against `kernel/.build/elfloader_hyperlight-<arch>.dbg` are the tools.
