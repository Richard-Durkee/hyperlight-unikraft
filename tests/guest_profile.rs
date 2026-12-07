// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! The guest counters of `--profile=guest`: the kernel reports its page
//! faults and system calls per entry, across snapshots and restores, and
//! nothing changes without them.

mod common;

use common::{require_rootfs, temp_dir};
use hyperlight_unikraft::{AppSandbox, SandboxBuilder};

const SCRATCH_MB: usize = 64;

/// Writes, reads the clock, and touches about 4 MiB of fresh memory.
const WORK: &str = "var a = new Uint8Array(4 << 20); \
    for (let i = 0; i < a.length; i += 4096) a[i] = 1; \
    for (let i = 0; i < 100; i++) Date.now(); \
    console.log('done', a.length)";

fn builder() -> SandboxBuilder {
    SandboxBuilder::from_initrd(require_rootfs("quickjs"))
        .scratch_mb(SCRATCH_MB)
        .echo_output(false)
}

async fn work(sandbox: &mut AppSandbox) {
    sandbox.run(WORK).await.unwrap();
    assert_eq!(sandbox.drain_output().trim(), "done 4194304");
}

/// What a run of [`WORK`] must have counted: the output (musl writes it
/// with `writev`), the 100 clock reads, and the 4 MiB of fresh pages.
fn assert_counted_work(sandbox: &AppSandbox) {
    let g = sandbox.profile().guest();
    assert!(g.reports >= 1, "{g:?}");
    assert!(g.by_syscall.contains_key("writev"), "{g:?}");
    assert!(g.by_syscall["clock_gettime"].count >= 100, "{g:?}");
    let listed: u64 = g.by_syscall.values().map(|c| c.count).sum();
    assert_eq!(g.syscalls, listed, "{g:?}");
    assert!(g.pages_mapped >= 1024, "{g:?}");
    assert!(
        g.page_faults >= 1 && g.page_faults <= g.pages_mapped + g.cow_faults,
        "{g:?}"
    );
    assert!(
        !g.syscall_time.is_zero() && !g.page_fault_time.is_zero(),
        "{g:?}"
    );
    let report = sandbox.profile().report();
    assert!(report.contains("hluk profile (guest side)"), "{report}");
    assert!(report.contains("syscall clock_gettime"), "{report}");
}

#[tokio::test]
async fn guest_counters_count_an_entrys_faults_and_system_calls() {
    let mut sandbox = builder().profile_guest(true).boot().unwrap();
    assert!(sandbox.profile().guest_enabled());
    // The boot is reported under its own name.
    assert!(sandbox.profile().guest_by_entry().contains_key("boot"));
    sandbox.profile().reset();
    work(&mut sandbox).await;
    assert_counted_work(&sandbox);
    let by_entry = sandbox.profile().guest_by_entry();
    assert!(
        by_entry.keys().all(|k| k.starts_with("entry ")),
        "{:?}",
        by_entry.keys()
    );
}

#[tokio::test]
async fn guest_counters_carry_on_across_snapshots_and_restores() {
    let mut sandbox = builder().profile_guest(true).boot().unwrap();
    let snapshot = sandbox.snapshot().unwrap();
    // The entries after taking a snapshot, and after restoring one, run
    // with the counters' pages copy-on-write again.
    for _ in 0..2 {
        sandbox.profile().reset();
        work(&mut sandbox).await;
        assert_counted_work(&sandbox);
        sandbox.restore(snapshot.clone()).unwrap();
    }
    sandbox.profile().reset();
    work(&mut sandbox).await;
    assert_counted_work(&sandbox);
}

#[tokio::test]
async fn a_restored_guest_counts_as_its_new_host_asks() {
    let counted = temp_dir("guest-profile-on");
    let uncounted = temp_dir("guest-profile-off");
    builder()
        .profile_guest(true)
        .boot()
        .unwrap()
        .snapshot_to(&counted)
        .unwrap();
    builder()
        .profile_guest(false)
        .boot()
        .unwrap()
        .snapshot_to(&uncounted)
        .unwrap();

    // Off in the snapshot, on in the new host: the resume turns it on.
    let mut on = SandboxBuilder::from_snapshot_dir(&uncounted)
        .unwrap()
        .echo_output(false)
        .profile_guest(true)
        .boot()
        .unwrap();
    on.profile().reset();
    work(&mut on).await;
    assert_counted_work(&on);

    // On in the snapshot, off in the new host: nothing is reported.
    let mut off = SandboxBuilder::from_snapshot_dir(&counted)
        .unwrap()
        .echo_output(false)
        .profile(true)
        .profile_guest(false)
        .boot()
        .unwrap();
    work(&mut off).await;
    let report = off.profile().report();
    assert!(!report.contains("guest side"), "{report}");
    assert!(!report.contains("GuestProfile"), "{report}");
}

#[tokio::test]
async fn without_guest_counters_the_profile_is_the_host_side_alone() {
    let mut sandbox = builder().profile(true).profile_guest(false).boot().unwrap();
    work(&mut sandbox).await;
    assert!(!sandbox.profile().guest_enabled());
    assert_eq!(sandbox.profile().guest(), Default::default());
    let report = sandbox.profile().report();
    assert!(report.contains("hluk profile (host side)"), "{report}");
    assert!(!report.contains("guest side"), "{report}");
    assert!(!report.contains("GuestProfile"), "{report}");
}
