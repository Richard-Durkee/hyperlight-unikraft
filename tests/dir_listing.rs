// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.

//! A guest lists a directory on a mount a page at a time (`fs_list_page`):
//! a host call per page, not one per entry, and a directory of any size.
mod common;

use std::path::Path;
use std::sync::Arc;

use common::{require_rootfs, temp_dir};
use hyperlight_unikraft::{AppSandbox, Mount, SandboxBuilder};

/// What one page holds of 100-byte names: a reply of 69,615 bytes (a host
/// call's 69,616 less the byte a reply that waits goes behind), 12 of them
/// the page's header and 103 each entry.  69,616 is the library's `HOST_CALL_MAX`,
/// which a test cannot name: change both together.
const PER_PAGE: usize = (69_615 - 12) / 103;

fn python(mounts: Vec<Mount>) -> AppSandbox {
    SandboxBuilder::from_initrd(require_rootfs("python"))
        .scratch_mb(256)
        .mounts(mounts)
        .profile(true)
        .boot()
        .unwrap()
}

/// `n` empty files named with 100 bytes each, in `dir`.
fn fill(dir: &Path, n: usize) {
    std::fs::create_dir_all(dir).unwrap();
    for i in 0..n {
        std::fs::write(dir.join(format!("{i:0100}")), "").unwrap();
    }
}

/// How many times the guest called host function `name` since the profile
/// was last reset, answered at once or kept waiting (`_try`).
fn calls(sandbox: &AppSandbox, name: &str) -> u64 {
    sandbox
        .profile()
        .report()
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("host")).then_some(())?;
            let function = words.next()?;
            (function == name || function == format!("{name}_try"))
                .then(|| words.next()?.parse::<u64>().ok())?
        })
        .sum()
}

/// Run `code` and return what it printed.
async fn run(sandbox: &mut AppSandbox, code: &str) -> String {
    sandbox.run(code).await.unwrap();
    sandbox.drain_output()
}

/// Directories of 0 and 1 entries, of exactly a page and one past it, and
/// of 5,000 long names, list whole and in order, a call per page.  The
/// 5,000 names are about 500 KB: past what one reply holds, which `fs_list`
/// refused with `EOVERFLOW`.
#[tokio::test]
async fn a_directory_of_any_size_lists_in_pages() {
    let tmp = temp_dir("list-pages");
    let sizes = [0, 1, PER_PAGE, PER_PAGE + 1, 5000];
    for n in sizes {
        fill(&tmp.path().join(format!("d{n}")), n);
    }
    let mut sandbox = python(vec![Mount::ro(tmp.path(), "/mnt/share")]);
    for n in sizes {
        sandbox.profile().reset();
        let out = run(
            &mut sandbox,
            &format!(
                "import os\n\
                 names = os.listdir('/mnt/share/d{n}')\n\
                 want = ['%0100d' % i for i in range({n})]\n\
                 print('listed', len(names), sorted(names) == want)\n"
            ),
        )
        .await;
        assert!(out.contains(&format!("listed {n} True")), "{n}: {out:?}");
        // A page per PER_PAGE names, and one to find an empty directory
        // empty.  No more: the end is known from the last page.
        let pages = n.div_ceil(PER_PAGE).max(1) as u64;
        assert_eq!(calls(&sandbox, "fs_list_page"), pages, "{n} entries");
        assert_eq!(calls(&sandbox, "fs_list"), 0, "{n} entries");
    }
}

/// An entry that stays in the directory while it is listed comes once,
/// whatever is removed and added meanwhile, across pages: the next page
/// starts after the last name of the one before.
#[tokio::test]
async fn entries_kept_during_a_listing_come_once() {
    let tmp = temp_dir("list-changes");
    fill(&tmp.path().join("d"), 2000);
    let mut sandbox = python(vec![Mount::rw(tmp.path(), "/mnt/share")]);
    let out = run(
        &mut sandbox,
        "import os\n\
         d = '/mnt/share/d'\n\
         before = set(os.listdir(d))\n\
         gone = set()\n\
         seen = []\n\
         for i, e in enumerate(os.scandir(d)):\n\
         \x20   seen.append(e.name)\n\
         \x20   if i == 5:\n\
         \x20       for k in range(0, 2000, 7):\n\
         \x20           name = '%0100d' % k\n\
         \x20           os.remove(d + '/' + name)\n\
         \x20           gone.add(name)\n\
         \x20       for k in range(300):\n\
         \x20           open(d + '/-%03d' % k, 'w').close()\n\
         \x20           open(d + '/z%03d' % k, 'w').close()\n\
         kept = before - gone\n\
         print('once', len(seen) == len(set(seen)))\n\
         print('kept', kept <= set(seen))\n\
         print('now', len(os.listdir(d)) == len(kept) + 600)\n",
    )
    .await;
    assert!(out.contains("once True"), "{out:?}");
    assert!(out.contains("kept True"), "{out:?}");
    assert!(out.contains("now True"), "{out:?}");
}

/// A directory's offset counts its entries: `lseek` to one (as `seekdir`
/// does) lists on from that entry, in the page held or another, and back
/// to 0 (as `rewinddir` does) reads the directory afresh.
#[tokio::test]
async fn seek_and_rewind_in_a_listing() {
    let tmp = temp_dir("list-seek");
    let n = 2 * PER_PAGE + 10;
    fill(&tmp.path().join("d"), n);
    let mut sandbox = python(vec![Mount::rw(tmp.path(), "/mnt/share")]);
    let late = PER_PAGE + 6;
    let out = run(
        &mut sandbox,
        &format!(
            "import os\n\
             fd = os.open('/mnt/share/d', os.O_RDONLY | os.O_DIRECTORY)\n\
             def at(k):\n\
             \x20   os.lseek(fd, k, os.SEEK_SET)\n\
             \x20   return os.listdir(fd)\n\
             first = at(0)\n\
             print('first', len(first))\n\
             print('late', at({late}) == first[{late}:])\n\
             print('early', at(5) == first[5:])\n\
             print('late again', at({late}) == first[{late}:])\n\
             print('end', at({n}) == [], at({n} + 1000) == [])\n\
             open('/mnt/share/d/' + '0' * 99 + 'x', 'w').close()\n\
             print('fresh', len(at(0)) == len(first) + 1)\n\
             os.close(fd)\n"
        ),
    )
    .await;
    assert!(out.contains(&format!("first {n}")), "{out:?}");
    for line in [
        "late True",
        "early True",
        "late again True",
        "end True True",
        "fresh True",
    ] {
        assert!(out.contains(line), "{line}: {out:?}");
    }
}

/// A guest saved part way through a listing lists on where it was once
/// restored: the host keeps nothing between pages.
#[tokio::test]
async fn a_listing_goes_on_across_a_restore() {
    let tmp = temp_dir("list-restore");
    let n = 3 * PER_PAGE;
    fill(&tmp.path().join("d"), n);
    let mut saved = python(vec![Mount::ro(tmp.path(), "/mnt/share")]);
    run(
        &mut saved,
        "import os\n\
         it = os.scandir('/mnt/share/d')\n\
         first = [next(it).name for _ in range(10)]\n",
    )
    .await;
    let snap = saved.snapshot().unwrap();
    drop(saved);

    let mut sandbox = SandboxBuilder::from_snapshot(snap)
        .mount(Mount::ro(tmp.path(), "/mnt/share"))
        .profile(true)
        .boot()
        .unwrap();
    let out = run(
        &mut sandbox,
        "names = first + [e.name for e in it]\n\
         print('listed', len(names), len(set(names)), names == sorted(names))\n",
    )
    .await;
    assert!(out.contains(&format!("listed {n} {n} True")), "{out:?}");
    assert!(calls(&sandbox, "fs_list_page") <= 3, "{out:?}");
}

/// A listing tells files from directories by the host's directory entries,
/// with no stat of its own, and a symbolic link is not a directory there
/// whatever it leads to: a walk by the kinds a listing gives (as
/// `os.walk` makes) must not follow it into another tree.
#[cfg(unix)]
#[tokio::test]
async fn a_listing_gives_kinds_without_following_links() {
    let tmp = temp_dir("list-kinds");
    let dir = tmp.path().join("d");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("file"), "x").unwrap();
    std::os::unix::fs::symlink("sub", dir.join("to-sub")).unwrap();
    std::os::unix::fs::symlink("file", dir.join("to-file")).unwrap();
    std::os::unix::fs::symlink("nowhere", dir.join("dangling")).unwrap();
    std::os::unix::fs::symlink("/", dir.join("outside")).unwrap();
    // A tree to walk, with a link to a directory outside it.
    std::fs::create_dir_all(tmp.path().join("keep")).unwrap();
    std::fs::write(tmp.path().join("keep/kept"), "x").unwrap();
    std::fs::create_dir_all(tmp.path().join("gone")).unwrap();
    std::os::unix::fs::symlink("../keep", tmp.path().join("gone/to-keep")).unwrap();
    let mut sandbox = python(vec![Mount::rw(tmp.path(), "/mnt/share")]);
    sandbox.profile().reset();
    let out = run(
        &mut sandbox,
        "import os\n\
         for e in sorted(os.scandir('/mnt/share/d'), key=lambda e: e.name):\n\
         \x20   print('kind', e.name, e.is_dir(), e.is_file())\n",
    )
    .await;
    for line in [
        "kind dangling False True",
        "kind file False True",
        "kind outside False True",
        "kind sub True False",
        "kind to-file False True",
        "kind to-sub False True",
    ] {
        assert!(out.contains(line), "{line}: {out:?}");
    }
    // The kinds came with the listing: the guest stat'ed the directory it
    // opened (a lookup and an fstat), and none of its six entries.
    assert!(
        calls(&sandbox, "fs_stat") <= 2,
        "{}",
        sandbox.profile().report()
    );
    let out = run(
        &mut sandbox,
        "import os\n\
         print('walked', sorted(f for _, _, fs in os.walk('/mnt/share/gone') for f in fs))\n",
    )
    .await;
    assert!(out.contains("walked ['to-keep']"), "{out:?}");
}

/// A mount served by a backend pages the same way: its `list` (the
/// default `list_after`) sorted and cut on the host, a call per page.
#[tokio::test]
async fn a_backend_mount_lists_in_pages() {
    use std::io;

    use hyperlight_unikraft::{DirEntry, FileStat, FsBackend, FsFuture};

    struct Names(usize);
    impl FsBackend for Names {
        fn stat<'a>(&'a self, path: &'a str) -> FsFuture<'a, FileStat> {
            Box::pin(async move {
                Ok(if path.is_empty() {
                    FileStat::dir(0o755)
                } else {
                    FileStat::file(0, 0o644)
                })
            })
        }
        fn read<'a>(&'a self, _: &'a str, _: u64, _: &'a mut [u8]) -> FsFuture<'a, usize> {
            Box::pin(async { Ok(0) })
        }
        fn write<'a>(&'a self, _: &'a str, _: Option<u64>, _: &'a [u8]) -> FsFuture<'a, ()> {
            Box::pin(async { Err(io::ErrorKind::PermissionDenied.into()) })
        }
        fn create_dir<'a>(&'a self, _: &'a str) -> FsFuture<'a, ()> {
            Box::pin(async { Err(io::ErrorKind::PermissionDenied.into()) })
        }
        fn remove<'a>(&'a self, _: &'a str) -> FsFuture<'a, ()> {
            Box::pin(async { Err(io::ErrorKind::PermissionDenied.into()) })
        }
        fn truncate<'a>(&'a self, _: &'a str, _: u64) -> FsFuture<'a, ()> {
            Box::pin(async { Err(io::ErrorKind::PermissionDenied.into()) })
        }
        fn list<'a>(&'a self, _: &'a str) -> FsFuture<'a, Vec<DirEntry>> {
            let n = self.0;
            Box::pin(async move {
                // Backwards, so the host's sort is what orders them.
                Ok((0..n)
                    .rev()
                    .map(|i| DirEntry::new(format!("{i:0100}"), i % 2 == 0))
                    .collect())
            })
        }
        fn rename<'a>(&'a self, _: &'a str, _: &'a str) -> FsFuture<'a, ()> {
            Box::pin(async { Err(io::ErrorKind::PermissionDenied.into()) })
        }
    }

    let n = 2 * PER_PAGE + 1;
    let mut sandbox = python(vec![Mount::backend(Arc::new(Names(n)), "/mnt/b", true)]);
    sandbox.profile().reset();
    let out = run(
        &mut sandbox,
        &format!(
            "import os\n\
             es = list(os.scandir('/mnt/b'))\n\
             print('listed', [e.name for e in es] == ['%0100d' % i for i in range({n})])\n\
             print('dirs', sum(e.is_dir() for e in es))\n"
        ),
    )
    .await;
    assert!(out.contains("listed True"), "{out:?}");
    assert!(out.contains(&format!("dirs {}", n.div_ceil(2))), "{out:?}");
    assert_eq!(calls(&sandbox, "fs_list_page"), 3, "{out:?}");
}
