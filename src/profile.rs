// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! Where a sandbox's time goes, seen from the host: each VM entry, split
//! into time in the guest and time in the host functions it calls (one VM
//! exit each), each host function, and Hyperlight's own restore and boot.
//!
//! Off unless `HLUK_PROFILE` is set (to anything but `0`) or
//! [`SandboxBuilder::profile`](crate::SandboxBuilder::profile) asks for it;
//! off, it costs one atomic load per entry and host function.
//!
//! With guest counters on as well (`HLUK_PROFILE=guest`,
//! [`SandboxBuilder::profile_guest`](crate::SandboxBuilder::profile_guest)),
//! the kernel also counts its page faults and system calls and reports them
//! at the end of each entry ([`GuestCounters`]), when it was built with
//! them (`CONFIG_HYPERLIGHT_PROFILE`).

use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The label guest counters reported outside any entry go under: during
/// the cold boot (`evolve`), which runs an entry-point program to its end.
const BOOT: &str = "boot";

/// How many system calls the guest side of the report lists.
const TOP_SYSCALLS: usize = 10;

/// A sandbox's profile: [`report`](Self::report) prints it,
/// [`reset`](Self::reset) starts it over (after a warm-up, say).
pub struct Profile {
    enabled: AtomicBool,
    guest: AtomicBool,
    data: Mutex<Data>,
}

#[derive(Default)]
struct Data {
    rows: BTreeMap<String, Row>,
    /// VM exits (host function calls) per entry kind.
    exits: BTreeMap<String, u64>,
    /// Host function time and exits within the entry in progress.
    entry_host: Duration,
    entry_exits: u64,
    /// The entry in progress (`entry NAME`), if any.
    entry: Option<String>,
    /// What the guest counted, per entry kind (and [`BOOT`]).
    guest: BTreeMap<String, GuestCounters>,
}

/// What the guest kernel counted, from its reports at the end of each VM
/// entry: page faults and system calls.  Times are measured in the guest,
/// on the CPU's counter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct GuestCounters {
    /// Reports added in: one per entry that counted anything.
    pub reports: u64,
    /// Page faults the kernel handled: copy-on-write faults on snapshot
    /// pages and demand faults that mapped memory.
    pub page_faults: u64,
    /// Their time, from the fault handler's start to the page mapped
    /// (exception entry and exit not included).
    pub page_fault_time: Duration,
    /// Of the page faults, the copy-on-write ones.
    pub cow_faults: u64,
    /// Their time.
    pub cow_time: Duration,
    /// Pages the demand faults mapped.
    pub pages_mapped: u64,
    /// System calls the program made (binary system calls).
    pub syscalls: u64,
    /// Their time: in the call, less the time its thread was switched
    /// out (blocked, or yielding to another thread).  Host calls a system
    /// call makes (hostfs reads, say) are in it.
    pub syscall_time: Duration,
    /// System calls by name (`#NR` for one the kernel has no name for).
    /// An entry that made more than about 130 different system calls
    /// lists only the first ones by number; `syscalls` counts them all.
    pub by_syscall: BTreeMap<String, SyscallCounters>,
}

/// One system call's share of [`GuestCounters`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SyscallCounters {
    /// Its number, in the guest architecture's Linux ABI.
    pub number: u32,
    /// How many calls.
    pub count: u64,
    /// Their time, as [`GuestCounters::syscall_time`].
    pub time: Duration,
}

impl GuestCounters {
    fn add(&mut self, other: &GuestCounters) {
        self.reports += other.reports;
        self.page_faults += other.page_faults;
        self.page_fault_time += other.page_fault_time;
        self.cow_faults += other.cow_faults;
        self.cow_time += other.cow_time;
        self.pages_mapped += other.pages_mapped;
        self.syscalls += other.syscalls;
        self.syscall_time += other.syscall_time;
        for (name, call) in &other.by_syscall {
            let mine = self.by_syscall.entry(name.clone()).or_default();
            mine.number = call.number;
            mine.count += call.count;
            mine.time += call.time;
        }
    }

    /// Decode one report of the kernel's (plat/hyperlight/profile.c), all
    /// little-endian: a version (1) and the number of system call records,
    /// u32 each; demand faults, the pages they mapped and their ns,
    /// copy-on-write faults and their ns, system calls and their ns, u64
    /// each; then per system call a u32 number, a u64 count, a u64 ns and
    /// a name of a u8 length.
    pub(crate) fn decode(mut bytes: &[u8]) -> Result<Self, String> {
        fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8], String> {
            if bytes.len() < n {
                return Err("guest profile report cut short".into());
            }
            let (head, rest) = bytes.split_at(n);
            *bytes = rest;
            Ok(head)
        }
        fn u32(bytes: &mut &[u8]) -> Result<u32, String> {
            Ok(u32::from_le_bytes(take(bytes, 4)?.try_into().unwrap()))
        }
        fn u64(bytes: &mut &[u8]) -> Result<u64, String> {
            Ok(u64::from_le_bytes(take(bytes, 8)?.try_into().unwrap()))
        }
        let version = u32(&mut bytes)?;
        if version != 1 {
            return Err(format!("guest profile report version {version}"));
        }
        let records = u32(&mut bytes)?;
        let (demand, pages, demand_ns) = (u64(&mut bytes)?, u64(&mut bytes)?, u64(&mut bytes)?);
        let (cow, cow_ns) = (u64(&mut bytes)?, u64(&mut bytes)?);
        let (syscalls, syscall_ns) = (u64(&mut bytes)?, u64(&mut bytes)?);
        let mut counters = GuestCounters {
            reports: 1,
            page_faults: demand.saturating_add(cow),
            page_fault_time: Duration::from_nanos(demand_ns.saturating_add(cow_ns)),
            cow_faults: cow,
            cow_time: Duration::from_nanos(cow_ns),
            pages_mapped: pages,
            syscalls,
            syscall_time: Duration::from_nanos(syscall_ns),
            by_syscall: BTreeMap::new(),
        };
        for _ in 0..records {
            let number = u32(&mut bytes)?;
            let count = u64(&mut bytes)?;
            let time = Duration::from_nanos(u64(&mut bytes)?);
            let len = take(&mut bytes, 1)?[0] as usize;
            let name = String::from_utf8_lossy(take(&mut bytes, len)?);
            let name = if name.is_empty() {
                format!("#{number}")
            } else {
                name.into_owned()
            };
            let call = counters.by_syscall.entry(name).or_default();
            call.number = number;
            call.count += count;
            call.time += time;
        }
        if !bytes.is_empty() {
            return Err("guest profile report has trailing bytes".into());
        }
        Ok(counters)
    }
}

#[derive(Default, Clone, Copy)]
struct Row {
    count: u64,
    total: Duration,
    max: Duration,
}

impl Row {
    fn add(&mut self, d: Duration) {
        self.count += 1;
        self.total += d;
        self.max = self.max.max(d);
    }
}

impl Profile {
    pub(crate) fn new() -> Arc<Self> {
        let (on, guest) = from_env();
        Arc::new(Self {
            enabled: AtomicBool::new(on),
            guest: AtomicBool::new(guest),
            data: Mutex::new(Data::default()),
        })
    }

    pub(crate) fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    pub(crate) fn set_guest(&self, on: bool) {
        self.guest.store(on, Ordering::Relaxed);
    }

    /// Whether this sandbox is being profiled.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Whether the guest is asked for its counters too (it sends them only
    /// if its kernel was built with them).
    pub fn guest_enabled(&self) -> bool {
        self.enabled() && self.guest.load(Ordering::Relaxed)
    }

    /// Add one of the guest's reports, to the entry in progress (or to
    /// `boot` outside one).  Ignored unless guest counters are on.
    pub(crate) fn add_guest_report(&self, bytes: &[u8]) -> Result<(), String> {
        if !self.guest_enabled() {
            return Ok(());
        }
        let counters = GuestCounters::decode(bytes)?;
        let mut data = self.data.lock().unwrap();
        let label = data.entry.clone().unwrap_or_else(|| BOOT.to_string());
        data.guest.entry(label).or_default().add(&counters);
        Ok(())
    }

    /// What the guest counted, all entries together.
    pub fn guest(&self) -> GuestCounters {
        let data = self.data.lock().unwrap();
        let mut total = GuestCounters::default();
        for counters in data.guest.values() {
            total.add(counters);
        }
        total
    }

    /// What the guest counted, per entry kind (`entry NAME`, as in the
    /// report), and `boot` for the cold boot.
    pub fn guest_by_entry(&self) -> BTreeMap<String, GuestCounters> {
        self.data.lock().unwrap().guest.clone()
    }

    /// Time `f` under `label` when enabled.
    pub(crate) fn time<T>(&self, label: &str, f: impl FnOnce() -> T) -> T {
        if !self.enabled() {
            return f();
        }
        let start = Instant::now();
        let out = f();
        self.record(label, start.elapsed());
        out
    }

    pub(crate) fn record(&self, label: &str, d: Duration) {
        if !self.enabled() {
            return;
        }
        self.data
            .lock()
            .unwrap()
            .rows
            .entry(label.to_string())
            .or_default()
            .add(d);
    }

    /// A guard timing one host function call, which is one VM exit.
    pub(crate) fn host(self: &Arc<Self>, name: &'static str) -> Option<HostGuard> {
        self.enabled().then(|| HostGuard {
            profile: self.clone(),
            name,
            start: Instant::now(),
            exit: true,
        })
    }

    /// As [`host`](Self::host), for a host function the profiler itself
    /// adds (the guest's report): its time is host function time, but it
    /// is not counted as one of the entry's exits.
    pub(crate) fn host_uncounted(self: &Arc<Self>, name: &'static str) -> Option<HostGuard> {
        self.enabled().then(|| HostGuard {
            profile: self.clone(),
            name,
            start: Instant::now(),
            exit: false,
        })
    }

    /// Run one VM entry (`f`) as `name`: its wall time, and within it the
    /// host function time, the rest being the guest's (VM exits and entry
    /// included).
    pub(crate) fn entry<T>(&self, name: &str, f: impl FnOnce() -> T) -> T {
        if !self.enabled() {
            return f();
        }
        {
            let mut data = self.data.lock().unwrap();
            data.entry_host = Duration::ZERO;
            data.entry_exits = 0;
            data.entry = Some(format!("entry {name}"));
        }
        let start = Instant::now();
        let out = f();
        let total = start.elapsed();
        let mut data = self.data.lock().unwrap();
        data.entry = None;
        let (host, exits) = (data.entry_host, data.entry_exits);
        data.rows
            .entry(format!("entry {name}"))
            .or_default()
            .add(total);
        data.rows
            .entry(format!("entry {name} / guest"))
            .or_default()
            .add(total.saturating_sub(host));
        data.rows
            .entry(format!("entry {name} / host functions"))
            .or_default()
            .add(host);
        *data.exits.entry(format!("entry {name}")).or_default() += exits;
        out
    }

    /// Start over.
    pub fn reset(&self) {
        let mut data = self.data.lock().unwrap();
        // An entry in progress (on another thread) is still one.
        let entry = data.entry.take();
        *data = Data {
            entry,
            ..Data::default()
        };
    }

    /// The profile as a table: entries (with their guest and host function
    /// time and exits per entry), then the rest by total time.
    pub fn report(&self) -> String {
        let data = self.data.lock().unwrap();
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{:<40} {:>8} {:>11} {:>10} {:>10} {:>8}",
            "hluk profile (host side)", "count", "total ms", "mean µs", "max µs", "exits"
        );
        let line = |out: &mut String, label: &str, row: &Row, exits: Option<f64>| {
            let mean = row.total.as_secs_f64() * 1e6 / row.count.max(1) as f64;
            let _ = writeln!(
                out,
                "{:<40} {:>8} {:>11.3} {:>10.1} {:>10.1} {:>8}",
                label,
                row.count,
                row.total.as_secs_f64() * 1e3,
                mean,
                row.max.as_secs_f64() * 1e6,
                exits.map_or(String::new(), |e| format!("{e:.1}")),
            );
        };
        let mut entries: Vec<_> = data
            .rows
            .iter()
            .filter(|(k, _)| k.starts_with("entry ") && !k.contains(" / "))
            .collect();
        entries.sort_by_key(|(_, row)| std::cmp::Reverse(row.total));
        for (label, row) in entries {
            let exits = data
                .exits
                .get(label)
                .map(|&e| e as f64 / row.count.max(1) as f64);
            line(&mut out, label, row, exits);
            for part in ["guest", "host functions"] {
                if let Some(r) = data.rows.get(&format!("{label} / {part}")) {
                    line(&mut out, &format!("  {part}"), r, None);
                }
            }
        }
        let mut rest: Vec<_> = data
            .rows
            .iter()
            .filter(|(k, _)| !k.starts_with("entry "))
            .collect();
        rest.sort_by_key(|(_, row)| std::cmp::Reverse(row.total));
        for (label, row) in rest {
            line(&mut out, label, row, None);
        }
        if self.guest_enabled() || !data.guest.is_empty() {
            guest_report(&mut out, &data);
        }
        out
    }
}

/// Whether `HLUK_PROFILE` asks for a profile, and for guest counters with
/// it (`HLUK_PROFILE=guest`).
pub(crate) fn from_env() -> (bool, bool) {
    match std::env::var_os("HLUK_PROFILE") {
        Some(v) if v == "guest" => (true, true),
        Some(v) => (v != "0", false),
        None => (false, false),
    }
}

/// The guest side of the report: per entry kind its page faults and system
/// calls, then the system calls that took longest, all entries together.
fn guest_report(out: &mut String, data: &Data) {
    let _ = writeln!(
        out,
        "{:<40} {:>8} {:>11} {:>10}",
        "hluk profile (guest side)", "count", "total ms", "mean µs"
    );
    if data.guest.is_empty() {
        let _ = writeln!(
            out,
            "  (nothing reported: the guest counted nothing, or its kernel has no CONFIG_HYPERLIGHT_PROFILE)"
        );
        return;
    }
    let line = |out: &mut String, label: &str, count: u64, total: Option<Duration>| {
        let _ = match total {
            Some(t) => writeln!(
                out,
                "{:<40} {:>8} {:>11.3} {:>10.1}",
                label,
                count,
                t.as_secs_f64() * 1e3,
                t.as_secs_f64() * 1e6 / count.max(1) as f64,
            ),
            None => writeln!(out, "{label:<40} {count:>8}"),
        };
    };
    // Boot first, then the entries as the host side lists them.
    let host_total = |label: &str| data.rows.get(label).map_or(Duration::ZERO, |r| r.total);
    let mut labels: Vec<&String> = data.guest.keys().collect();
    labels.sort_by_key(|l| (l.as_str() != BOOT, std::cmp::Reverse(host_total(l))));
    let mut total = GuestCounters::default();
    for label in labels {
        let g = &data.guest[label];
        total.add(g);
        let _ = writeln!(out, "{label}");
        line(out, "  page faults", g.page_faults, Some(g.page_fault_time));
        line(out, "    copy-on-write", g.cow_faults, Some(g.cow_time));
        line(out, "  pages mapped", g.pages_mapped, None);
        line(out, "  system calls", g.syscalls, Some(g.syscall_time));
    }
    let mut calls: Vec<_> = total.by_syscall.iter().collect();
    calls.sort_by_key(|(name, c)| (std::cmp::Reverse(c.time), std::cmp::Reverse(c.count), *name));
    for (name, c) in calls.into_iter().take(TOP_SYSCALLS) {
        line(out, &format!("syscall {name}"), c.count, Some(c.time));
    }
}

/// Times one host function call; recorded when dropped.
pub(crate) struct HostGuard {
    profile: Arc<Profile>,
    name: &'static str,
    start: Instant,
    /// Whether it counts as one of the entry's exits.
    exit: bool,
}

impl Drop for HostGuard {
    fn drop(&mut self) {
        let d = self.start.elapsed();
        let mut data = self.profile.data.lock().unwrap();
        data.entry_host += d;
        data.entry_exits += u64::from(self.exit);
        data.rows
            .entry(format!("host {}", self.name))
            .or_default()
            .add(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On, host side only, whatever HLUK_PROFILE says.
    fn on() -> Arc<Profile> {
        let p = Profile::new();
        p.set_enabled(true);
        p.set_guest(false);
        p
    }

    fn position(report: &str, label: &str) -> usize {
        report
            .lines()
            .position(|l| l.starts_with(label))
            .unwrap_or_else(|| panic!("no {label:?} in\n{report}"))
    }

    #[test]
    fn off_records_nothing() {
        let p = on();
        p.set_enabled(false);
        p.record("restore: hyperlight", Duration::from_millis(1));
        assert!(p.host("GetTscHz").is_none());
        assert_eq!(p.entry("Call", || 7), 7);
        assert_eq!(p.time("boot", || 8), 8);
        assert_eq!(p.report().lines().count(), 1, "only the header");
    }

    #[test]
    fn an_entry_splits_guest_and_host_time_and_counts_its_exits() {
        let p = on();
        for _ in 0..2 {
            p.entry("Call", || {
                drop(p.host("Yield"));
                drop(p.host("GetEnvVars"));
                drop(p.host("Yield"));
            });
        }
        let data = p.data.lock().unwrap();
        let (entry, guest, host) = (
            data.rows["entry Call"],
            data.rows["entry Call / guest"],
            data.rows["entry Call / host functions"],
        );
        assert_eq!((entry.count, guest.count, host.count), (2, 2, 2));
        assert_eq!(guest.total + host.total, entry.total);
        assert_eq!(data.exits["entry Call"], 6);
        assert_eq!(data.rows["host Yield"].count, 4);
        assert_eq!(data.rows["host GetEnvVars"].count, 2);
        drop(data);
        let report = p.report();
        let call = report
            .lines()
            .find(|l| l.starts_with("entry Call"))
            .unwrap();
        assert!(call.ends_with("3.0"), "3 exits per entry: {call}");
    }

    #[test]
    fn the_report_lists_entries_first_then_the_rest_by_total() {
        let p = on();
        p.entry("resume", || drop(p.host("GetResumeState")));
        p.record("entry Exec", Duration::from_secs(5));
        p.record("host A", Duration::from_millis(1));
        p.record("host B", Duration::from_millis(9));
        let report = p.report();
        assert!(position(&report, "entry Exec") < position(&report, "entry resume"));
        assert_eq!(
            position(&report, "  guest"),
            position(&report, "entry resume") + 1
        );
        assert!(position(&report, "entry resume") < position(&report, "host B"));
        assert!(position(&report, "host B") < position(&report, "host A"));
    }

    /// A report as the kernel sends it: demand faults, pages and ns, CoW
    /// faults and ns, system calls and ns, then per call number, count,
    /// ns and name.
    fn guest_report(
        fault: [u64; 5],
        calls: (u64, u64),
        records: &[(u32, u64, u64, &str)],
    ) -> Vec<u8> {
        let mut b = 1u32.to_le_bytes().to_vec();
        b.extend_from_slice(&(records.len() as u32).to_le_bytes());
        for v in fault.into_iter().chain([calls.0, calls.1]) {
            b.extend_from_slice(&v.to_le_bytes());
        }
        for (nr, count, ns, name) in records {
            b.extend_from_slice(&nr.to_le_bytes());
            b.extend_from_slice(&count.to_le_bytes());
            b.extend_from_slice(&ns.to_le_bytes());
            b.push(name.len() as u8);
            b.extend_from_slice(name.as_bytes());
        }
        b
    }

    fn guest_on() -> Arc<Profile> {
        let p = on();
        p.set_guest(true);
        p
    }

    #[test]
    fn a_guest_report_decodes_and_rejects_what_is_malformed() {
        let bytes = guest_report(
            [3, 5, 3_000, 2, 1_000],
            (7, 70_000),
            &[(113, 6, 60_000, "clock_gettime"), (400, 1, 10_000, "")],
        );
        let g = GuestCounters::decode(&bytes).unwrap();
        assert_eq!(
            (g.page_faults, g.cow_faults, g.pages_mapped, g.syscalls),
            (5, 2, 5, 7)
        );
        assert_eq!(g.page_fault_time, Duration::from_micros(4));
        assert_eq!(g.cow_time, Duration::from_micros(1));
        assert_eq!(g.syscall_time, Duration::from_micros(70));
        assert_eq!(g.by_syscall["clock_gettime"].count, 6);
        assert_eq!(g.by_syscall["clock_gettime"].number, 113);
        assert_eq!(g.by_syscall["#400"].time, Duration::from_micros(10));
        for end in 0..bytes.len() {
            assert!(
                GuestCounters::decode(&bytes[..end]).is_err(),
                "cut at {end}"
            );
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(GuestCounters::decode(&longer).is_err());
        let mut v2 = bytes;
        v2[0] = 2;
        assert!(GuestCounters::decode(&v2).is_err());
    }

    #[test]
    fn guest_reports_add_up_per_entry_and_boot() {
        let p = guest_on();
        let one = guest_report([1, 1, 1_000, 0, 0], (2, 2_000), &[(63, 2, 2_000, "read")]);
        p.add_guest_report(&one).unwrap();
        for _ in 0..2 {
            p.entry("Call", || {
                let _report = p.host_uncounted("GuestProfile");
                p.add_guest_report(&one).unwrap();
            });
        }
        let by_entry = p.guest_by_entry();
        assert_eq!(by_entry["boot"].syscalls, 2);
        assert_eq!(by_entry["entry Call"].reports, 2);
        assert_eq!(by_entry["entry Call"].by_syscall["read"].count, 4);
        assert_eq!(p.guest().syscalls, 6);
        assert_eq!(p.guest().page_faults, 3);
        // The report's host call is host time, not one of the entry's
        // exits.
        assert_eq!(p.data.lock().unwrap().exits["entry Call"], 0);
        assert_eq!(p.data.lock().unwrap().rows["host GuestProfile"].count, 2);

        let report = p.report();
        let guest = position(&report, "hluk profile (guest side)");
        let guest_side = report.lines().skip(guest).collect::<Vec<_>>().join("\n");
        assert_eq!(position(&guest_side, "boot"), 1);
        assert_eq!(position(&guest_side, "entry Call"), 6);
        let read = report
            .lines()
            .find(|l| l.starts_with("syscall read"))
            .unwrap();
        assert!(read.split_whitespace().nth(2) == Some("6"), "{read}");
        p.reset();
        assert_eq!(p.guest(), GuestCounters::default());
    }

    #[test]
    fn guest_reports_are_ignored_unless_asked_for() {
        let p = on();
        let bytes = guest_report([1, 1, 1, 0, 0], (0, 0), &[]);
        p.add_guest_report(&bytes).unwrap();
        assert_eq!(p.guest(), GuestCounters::default());
        assert!(!p.report().contains("guest side"));
        // Asked for, but the kernel sent nothing: the report says so.
        p.set_guest(true);
        assert!(p.report().contains("nothing reported"));
        // And guest counters need the profile itself on.
        p.set_enabled(false);
        assert!(!p.guest_enabled());
    }

    #[test]
    fn reset_starts_over() {
        let p = on();
        p.record("restore: hyperlight", Duration::from_millis(1));
        p.reset();
        assert_eq!(p.report().lines().count(), 1);
        p.record("restore: hyperlight", Duration::from_millis(1));
        assert_eq!(p.report().lines().count(), 2);
    }
}
