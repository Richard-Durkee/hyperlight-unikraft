// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 The Hyperlight Authors.
mod common;

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

use common::require_rootfs;
use hyperlight_unikraft::{DirEntry, FileStat, FsBackend, FsFuture, Mount, SandboxBuilder};

type ReadHook = Arc<dyn Fn(&str, u64) -> FsFuture<'static, ()> + Send + Sync>;

/// A filesystem in host memory that holds at most `quota` bytes: what an
/// embedder that accounts for every write would serve.
struct Memory {
    quota: u64,
    /// Path → contents; `None` for a directory.  The root is implicit.
    nodes: Mutex<BTreeMap<String, Option<Vec<u8>>>>,
    read_hook: Mutex<Option<ReadHook>>,
    /// At most this many bytes per read: a backend that returns short
    /// reads in the middle of a file, as a pipe or FUSE file can.
    read_cap: Mutex<Option<usize>>,
}

impl Memory {
    fn new(quota: u64) -> Arc<Self> {
        Arc::new(Self {
            quota,
            nodes: Mutex::default(),
            read_hook: Mutex::default(),
            read_cap: Mutex::default(),
        })
    }

    fn used(nodes: &BTreeMap<String, Option<Vec<u8>>>) -> u64 {
        nodes.values().flatten().map(|d| d.len() as u64).sum()
    }

    fn file(&self, path: &str) -> io::Result<Vec<u8>> {
        match self.nodes.lock().unwrap().get(path) {
            Some(Some(data)) => Ok(data.clone()),
            Some(None) => Err(io::ErrorKind::IsADirectory.into()),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }
}

impl FsBackend for Memory {
    fn stat<'a>(&'a self, path: &'a str) -> FsFuture<'a, FileStat> {
        Box::pin(async move {
            if path.is_empty() {
                return Ok(FileStat::dir(0o755));
            }
            match self.nodes.lock().unwrap().get(path) {
                Some(Some(data)) => Ok(FileStat::file(data.len() as u64, 0o644)),
                Some(None) => Ok(FileStat::dir(0o755)),
                None => Err(io::ErrorKind::NotFound.into()),
            }
        })
    }

    fn read<'a>(&'a self, path: &'a str, offset: u64, buf: &'a mut [u8]) -> FsFuture<'a, usize> {
        Box::pin(async move {
            let hook = self.read_hook.lock().unwrap().clone();
            if let Some(hook) = hook {
                hook(path, offset).await?;
            }
            let data = self.file(path)?;
            let start = (offset as usize).min(data.len());
            let mut n = buf.len().min(data.len() - start);
            if let Some(cap) = *self.read_cap.lock().unwrap() {
                n = n.min(cap);
            }
            buf[..n].copy_from_slice(&data[start..start + n]);
            Ok(n)
        })
    }

    fn write<'a>(&'a self, path: &'a str, offset: Option<u64>, data: &'a [u8]) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let mut nodes = self.nodes.lock().unwrap();
            let mut file = match nodes.get(path) {
                Some(Some(file)) => file.clone(),
                Some(None) => return Err(io::ErrorKind::IsADirectory.into()),
                None => Vec::new(),
            };
            // The offset is the guest's: check it against the quota before
            // allocating anything for it.
            let at = offset.unwrap_or(file.len() as u64);
            let end = at
                .checked_add(data.len() as u64)
                .ok_or(io::ErrorKind::FileTooLarge)?;
            let size = (file.len() as u64).max(end);
            if Self::used(&nodes) - file.len() as u64 + size > self.quota {
                return Err(io::ErrorKind::QuotaExceeded.into());
            }
            let (at, end) = (at as usize, end as usize);
            if file.len() < end {
                file.resize(end, 0);
            }
            file[at..end].copy_from_slice(data);
            nodes.insert(path.to_string(), Some(file));
            Ok(())
        })
    }

    fn create_dir<'a>(&'a self, path: &'a str) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let mut nodes = self.nodes.lock().unwrap();
            if nodes.contains_key(path) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            nodes.insert(path.to_string(), None);
            Ok(())
        })
    }

    fn remove<'a>(&'a self, path: &'a str) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let mut nodes = self.nodes.lock().unwrap();
            let prefix = format!("{path}/");
            if nodes.keys().any(|k| k.starts_with(&prefix)) {
                return Err(io::ErrorKind::DirectoryNotEmpty.into());
            }
            nodes
                .remove(path)
                .map(drop)
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        })
    }

    fn truncate<'a>(&'a self, path: &'a str, len: u64) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let mut file = self.file(path)?;
            let used = Self::used(&self.nodes.lock().unwrap());
            if (used - file.len() as u64).saturating_add(len) > self.quota {
                return Err(io::ErrorKind::QuotaExceeded.into());
            }
            file.resize(len as usize, 0);
            self.nodes
                .lock()
                .unwrap()
                .insert(path.to_string(), Some(file));
            Ok(())
        })
    }

    fn list<'a>(&'a self, path: &'a str) -> FsFuture<'a, Vec<DirEntry>> {
        Box::pin(async move {
            let prefix = if path.is_empty() {
                String::new()
            } else {
                format!("{path}/")
            };
            Ok(self
                .nodes
                .lock()
                .unwrap()
                .iter()
                .filter_map(|(k, v)| {
                    let name = k.strip_prefix(&prefix)?;
                    (!name.contains('/')).then(|| DirEntry::new(name, v.is_none()))
                })
                .collect())
        })
    }

    fn rename<'a>(&'a self, from: &'a str, to: &'a str) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let mut nodes = self.nodes.lock().unwrap();
            let node = nodes.remove(from).ok_or(io::ErrorKind::NotFound)?;
            nodes.insert(to.to_string(), node);
            Ok(())
        })
    }
}

/// Python's file operations on a mount reach the backend, which serves
/// them from host memory: files and directories made, listed, renamed,
/// read back and removed.  A write past the backend's quota fails in the
/// guest with the errno it gave, `EDQUOT`, and the backend keeps nothing
/// of it; links, which the backend does not offer, are refused.
#[tokio::test]
async fn python_on_a_backend_mount() {
    let rootfs = require_rootfs("python");
    let memory = Memory::new(64 * 1024);
    let mut sandbox = SandboxBuilder::from_initrd(rootfs)
        .scratch_mb(256)
        .mount(Mount::backend(memory.clone(), "/mnt/mem", false))
        .boot()
        .unwrap();
    sandbox
        .run(concat!(
            "import errno, os\n",
            "os.mkdir('/mnt/mem/d')\n",
            "with open('/mnt/mem/d/a.txt', 'w') as f:\n",
            "    f.write('hello ' * 10000)\n",
            "os.rename('/mnt/mem/d/a.txt', '/mnt/mem/d/b.txt')\n",
            "print('listed', sorted(os.listdir('/mnt/mem/d')))\n",
            "print('size', os.path.getsize('/mnt/mem/d/b.txt'))\n",
            "print('read', open('/mnt/mem/d/b.txt').read(12))\n",
            "try:\n",
            "    with open('/mnt/mem/big.bin', 'wb') as f:\n",
            "        f.write(b'x' * 32768)\n",
            "    print('quota not enforced')\n",
            "except OSError as e:\n",
            "    print('quota', errno.errorcode.get(e.errno, e.errno))\n",
            "try:\n",
            "    with open('/mnt/mem/far.bin', 'wb') as f:\n",
            "        f.seek(2 ** 62)\n",
            "        f.write(b'x')\n",
            "    print('far write made')\n",
            "except OSError as e:\n",
            "    print('far', errno.errorcode.get(e.errno, e.errno))\n",
            "try:\n",
            "    os.symlink('d/b.txt', '/mnt/mem/link')\n",
            "    print('link made')\n",
            "except OSError:\n",
            "    print('link refused')\n",
            "os.remove('/mnt/mem/d/b.txt')\n",
            "print('after remove', os.listdir('/mnt/mem/d'))\n",
            "with open('/mnt/mem/kept.txt', 'w') as f:\n",
            "    f.write('kept')\n",
        ))
        .await
        .unwrap();
    let out = sandbox.drain_output();
    assert!(out.contains("listed ['b.txt']"), "{out:?}");
    assert!(out.contains("size 60000"), "{out:?}");
    assert!(out.contains("read hello hello"), "{out:?}");
    assert!(out.contains("quota EDQUOT"), "{out:?}");
    assert!(out.contains("far EDQUOT"), "{out:?}");
    assert!(out.contains("link refused"), "{out:?}");
    assert!(out.contains("after remove []"), "{out:?}");
    assert_eq!(memory.file("kept.txt").unwrap(), b"kept");
    assert!(memory.used_now() <= 64 * 1024);
}

/// A read-only backend mount is never asked to write: the guest is told
/// `EROFS` first.
#[tokio::test]
async fn read_only_backend_mount_is_not_asked_to_write() {
    let rootfs = require_rootfs("python");
    let memory = Memory::new(1024);
    memory
        .write("given.txt", None, b"from the host")
        .await
        .unwrap();
    let mut sandbox = SandboxBuilder::from_initrd(rootfs)
        .scratch_mb(256)
        .mount(Mount::backend(memory.clone(), "/mnt/mem", true))
        .boot()
        .unwrap();
    sandbox
        .run(concat!(
            "import errno\n",
            "print('read', open('/mnt/mem/given.txt').read())\n",
            "try:\n",
            "    open('/mnt/mem/new.txt', 'w').write('x')\n",
            "    print('written')\n",
            "except OSError as e:\n",
            "    print('write', errno.errorcode.get(e.errno, e.errno))\n",
        ))
        .await
        .unwrap();
    let out = sandbox.drain_output();
    assert!(out.contains("read from the host"), "{out:?}");
    assert!(out.contains("write EROFS"), "{out:?}");
    assert!(memory.file("new.txt").is_err());
}

/// A backend that panics on one path and lists names no directory has.
struct Unruly;

impl FsBackend for Unruly {
    fn stat<'a>(&'a self, path: &'a str) -> FsFuture<'a, FileStat> {
        if path == "factory-panic" {
            panic!("backend future construction failed");
        }
        Box::pin(async move {
            tokio::task::yield_now().await;
            match path {
                "" => Ok(FileStat::dir(0o755)),
                "boom" => panic!("the backend's own bug"),
                _ => Ok(FileStat::file(0, 0o644)),
            }
        })
    }
    fn read<'a>(&'a self, _: &'a str, _: u64, _: &'a mut [u8]) -> FsFuture<'a, usize> {
        Box::pin(async { Ok(0) })
    }
    fn write<'a>(&'a self, _: &'a str, _: Option<u64>, _: &'a [u8]) -> FsFuture<'a, ()> {
        Box::pin(async { Err(io::Error::from_raw_os_error(0)) })
    }
    fn create_dir<'a>(&'a self, _: &'a str) -> FsFuture<'a, ()> {
        Box::pin(async { Err(io::Error::from_raw_os_error(0)) })
    }
    fn remove<'a>(&'a self, _: &'a str) -> FsFuture<'a, ()> {
        Box::pin(async { Err(io::Error::from_raw_os_error(0)) })
    }
    fn truncate<'a>(&'a self, _: &'a str, _: u64) -> FsFuture<'a, ()> {
        Box::pin(async { Err(io::Error::from_raw_os_error(0)) })
    }
    fn list<'a>(&'a self, _: &'a str) -> FsFuture<'a, Vec<DirEntry>> {
        Box::pin(async {
            Ok([
                "ok",
                "a/b",
                "",
                ".",
                "..",
                "nul\0",
                &"x".repeat(256),
                "last",
            ]
            .into_iter()
            .map(|name| DirEntry::new(name, false))
            .collect())
        })
    }
    fn rename<'a>(&'a self, _: &'a str, _: &'a str) -> FsFuture<'a, ()> {
        Box::pin(async { Err(io::Error::from_raw_os_error(0)) })
    }
}

/// What a backend gets wrong stays with the guest's call: a panic is
/// `EIO`, a "raw OS error" of 0 is no success, and names the kernel could
/// not take are left out of a listing.
#[tokio::test]
async fn a_backends_mistakes_stay_with_the_call() {
    let rootfs = require_rootfs("python");
    let mut sandbox = SandboxBuilder::from_initrd(rootfs)
        .scratch_mb(256)
        .mount(Mount::backend(Arc::new(Unruly), "/mnt/u", false))
        .boot()
        .unwrap();
    sandbox
        .run(concat!(
            "import errno, os\n",
            "for op in (lambda: os.stat('/mnt/u/boom'),\n",
            "           lambda: os.stat('/mnt/u/factory-panic'),\n",
            "           lambda: open('/mnt/u/f', 'wb').write(b'x')):\n",
            "    try:\n",
            "        op()\n",
            "        print('succeeded')\n",
            "    except OSError as e:\n",
            "        print(errno.errorcode.get(e.errno, e.errno))\n",
            "print(sorted(os.listdir('/mnt/u')))\n",
        ))
        .await
        .unwrap();
    let out = sandbox.drain_output();
    assert!(out.contains("EIO\nEIO\nEIO\n['last', 'ok']"), "{out:?}");
}

#[tokio::test]
async fn filesystem_reads_park_independently_without_blocking_the_executor() {
    use futures::StreamExt;
    use std::time::Duration;

    let memory = Memory::new(512 * 1024);
    memory
        .write("a", Some(0), &vec![b'a'; 150_000])
        .await
        .unwrap();
    memory
        .write("b", Some(0), &vec![b'b'; 150_000])
        .await
        .unwrap();
    let (entered, mut entries) = futures::channel::mpsc::unbounded();
    let (release_a, wait_a) = futures::channel::oneshot::channel();
    let (release_b, wait_b) = futures::channel::oneshot::channel();
    let waits = Mutex::new(BTreeMap::from([("a", wait_a), ("b", wait_b)]));
    let executor_thread = std::thread::current().id();
    *memory.read_hook.lock().unwrap() = Some(Arc::new(move |path, offset| {
        assert_eq!(std::thread::current().id(), executor_thread);
        if offset == 0 {
            let wait = waits.lock().unwrap().remove(path).unwrap();
            entered.unbounded_send(path.to_owned()).unwrap();
            return Box::pin(async move {
                wait.await.map_err(io::Error::other)?;
                tokio::time::sleep(Duration::from_millis(1)).await;
                Ok(())
            });
        }
        Box::pin(async { Ok(()) })
    }));
    let mut sandbox = SandboxBuilder::from_initrd(require_rootfs("python"))
        .scratch_mb(256)
        .mount(Mount::backend(memory, "/mnt/mem", false))
        .boot()
        .unwrap();
    let run = sandbox.run(
        r#"
import threading
results = []
def read(name):
    with open('/mnt/mem/' + name, 'rb') as f:
        results.append(f.read() == name.encode() * 150000)
threads = [threading.Thread(target=read, args=(name,)) for name in ('a', 'b')]
for t in threads: t.start()
for t in threads: t.join()
print('independent reads', results == [True, True])
"#,
    );
    {
        tokio::pin!(run);
        let release = async {
            let mut paths = Vec::new();
            for _ in 0..2 {
                paths.push(entries.next().await.unwrap());
            }
            paths.sort();
            assert_eq!(paths, ["a", "b"]);
            tokio::time::sleep(Duration::from_millis(5)).await;
            release_b.send(()).unwrap();
            release_a.send(()).unwrap();
        };
        tokio::select! {
            result = &mut run => panic!("guest finished before reads were released: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(2), release) => result.unwrap(),
        }
        run.await.unwrap();
    }
    assert!(
        sandbox.drain_output().contains("independent reads True"),
        "concurrent multi-chunk reads lost data"
    );
}

#[tokio::test]
async fn cancelling_a_drive_drops_the_pending_filesystem_future() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let memory = Memory::new(1024);
    memory.write("file", Some(0), b"data").await.unwrap();
    let dropped = Arc::new(AtomicBool::new(false));
    let observe_drop = dropped.clone();
    let (entered, started) = futures::channel::oneshot::channel();
    let entered = Mutex::new(Some(entered));
    *memory.read_hook.lock().unwrap() = Some(Arc::new(move |_, _| {
        let entered = entered.lock().unwrap().take().unwrap();
        let guard = Dropped(observe_drop.clone());
        Box::pin(async move {
            let _guard = guard;
            entered.send(()).unwrap();
            std::future::pending().await
        })
    }));
    let mut sandbox = SandboxBuilder::from_initrd(require_rootfs("python"))
        .scratch_mb(256)
        .mount(Mount::backend(memory, "/mnt/mem", false))
        .boot()
        .unwrap();
    {
        let run = sandbox.run("open('/mnt/mem/file', 'rb').read()");
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("read unexpectedly completed: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(2), started) => result.unwrap().unwrap(),
        }
        assert!(!dropped.load(Ordering::SeqCst));
    }
    assert!(dropped.load(Ordering::SeqCst));
    assert!(sandbox.run("print('should not run')").await.is_err());
}

#[tokio::test]
async fn snapshot_does_not_replay_a_pending_read_against_the_original_backend() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let memory = Memory::new(1024);
    memory.write("file", Some(0), b"original").await.unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    *memory.read_hook.lock().unwrap() = Some(Arc::new(move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }));
    let mut original = SandboxBuilder::from_initrd(require_rootfs("python"))
        .scratch_mb(256)
        .mount(Mount::backend(memory.clone(), "/mnt/mem", false))
        .boot()
        .unwrap();
    original
        .run("f = open('/mnt/mem/file', 'rb', buffering=0)")
        .await
        .unwrap();
    original.submit("print('read', f.read(1))").unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    let snapshot = original.snapshot().unwrap();
    let replacement = Memory::new(1024);
    replacement
        .write("file", Some(0), b"replacement")
        .await
        .unwrap();
    let replacement_reads = Arc::new(AtomicUsize::new(0));
    let count = replacement_reads.clone();
    *replacement.read_hook.lock().unwrap() = Some(Arc::new(move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }));
    let mut restored = SandboxBuilder::from_snapshot(snapshot)
        .mount(Mount::backend(replacement, "/mnt/mem", false))
        .boot()
        .unwrap();
    loop {
        match restored.step().await.unwrap() {
            hyperlight_unikraft::Yield::CallDone => break,
            hyperlight_unikraft::Yield::Blocked { .. } => {}
            other => panic!("unexpected restore result: {other:?}"),
        }
    }
    assert_eq!(reads.load(Ordering::SeqCst), 0, "restore ran the old read");
    // Python retries EINTR itself, submitting fresh work to the replacement.
    assert_eq!(replacement_reads.load(Ordering::SeqCst), 1);
    assert!(restored.drain_output().contains("read b'r'"));
    drop(original);
    assert_eq!(reads.load(Ordering::SeqCst), 0, "drop ran the queued read");
}

impl Memory {
    fn used_now(&self) -> u64 {
        Self::used(&self.nodes.lock().unwrap())
    }
}

/// The bytes the test files hold, as `PATTERN_PY` rebuilds them in the guest.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 7 % 251) as u8).collect()
}

const PATTERN_PY: &str = "def pattern(n):\n    return bytes(i * 7 % 251 for i in range(n))\n";

/// Hold every read on the host until `hold` after the first arrives, so the
/// reads a guest has in flight are outstanding together, and count the
/// most held at once: 1 for a read that sends one chunk at a time.
fn hold_reads(memory: &Memory, hold: std::time::Duration) -> Arc<std::sync::atomic::AtomicUsize> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let held = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(std::sync::OnceLock::<tokio::time::Instant>::new());
    let peak = most.clone();
    *memory.read_hook.lock().unwrap() = Some(Arc::new(move |_, _| {
        let (held, most) = (held.clone(), peak.clone());
        let at = *release.get_or_init(|| tokio::time::Instant::now() + hold);
        Box::pin(async move {
            most.fetch_max(held.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            tokio::time::sleep_until(at).await;
            held.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        })
    }));
    most
}

/// A guest with `overlap_host_io` and the backend mounted read-only.
fn overlap_sandbox(memory: Arc<Memory>, scratch_mb: usize) -> hyperlight_unikraft::AppSandbox {
    SandboxBuilder::from_initrd(require_rootfs("python"))
        .scratch_mb(scratch_mb)
        .overlap_host_io(true)
        .mount(Mount::backend(memory, "/mnt/mem", true))
        .boot()
        .unwrap()
}

/// A backend that returns fewer bytes than asked for in the middle of a
/// file, while the pipelined read has later chunks in flight.  read()
/// returns the bytes up to the short chunk and leaves the rest of the
/// caller's buffer alone; reading on gets the whole file.
#[tokio::test]
async fn pipelined_read_stops_at_a_short_chunk() {
    use std::sync::atomic::Ordering;
    let memory = Memory::new(1 << 20);
    memory.write("f", Some(0), &pattern(300_000)).await.unwrap();
    *memory.read_cap.lock().unwrap() = Some(40_000);
    let most = hold_reads(&memory, std::time::Duration::from_millis(200));
    let mut sandbox = overlap_sandbox(memory, 256);
    let script = PATTERN_PY.to_owned()
        + r#"
import os
want = pattern(300000)
fd = os.open('/mnt/mem/f', os.O_RDONLY)
buf = bytearray(b'\xaa' * 300000)
n = os.readv(fd, [buf])
print('first', n, bytes(buf[:n]) == want[:n], buf[n:] == bytearray(b'\xaa' * (300000 - n)))
os.lseek(fd, 0, 0)
got = b''
while True:
    c = os.read(fd, 1 << 20)
    if not c:
        break
    got += c
print('whole', got == want)
"#;
    sandbox.run(script).await.unwrap();
    let out = sandbox.drain_output();
    assert!(out.contains("first 40000 True True"), "{out:?}");
    assert!(out.contains("whole True"), "{out:?}");
    let most = most.load(Ordering::SeqCst);
    assert!(
        most > 1,
        "the read was not pipelined: {most} chunk(s) in flight"
    );
}

/// End of file partway through a window: full chunks, then a short one or
/// an empty one.  read() returns exactly the file's bytes, leaves the rest
/// of the buffer alone, and the next read() returns 0.
#[tokio::test]
async fn pipelined_read_stops_at_end_of_file_inside_a_window() {
    use std::sync::atomic::Ordering;
    const CHUNK: usize = 64 * 1024;
    let memory = Memory::new(4 << 20);
    // Three full chunks and a short fourth; exactly three full chunks.
    memory
        .write("short", Some(0), &pattern(3 * CHUNK + 1000))
        .await
        .unwrap();
    memory
        .write("even", Some(0), &pattern(3 * CHUNK))
        .await
        .unwrap();
    let most = hold_reads(&memory, std::time::Duration::from_millis(200));
    let mut sandbox = overlap_sandbox(memory, 256);
    let script = PATTERN_PY.to_owned()
        + r#"
import os
for name, size in (('short', 3 * 65536 + 1000), ('even', 3 * 65536)):
    want = pattern(size)
    fd = os.open('/mnt/mem/' + name, os.O_RDONLY)
    buf = bytearray(b'\xaa' * (1 << 20))
    n = os.readv(fd, [buf])
    rest = buf[n:] == bytearray(b'\xaa' * ((1 << 20) - n))
    print(name, n == size, bytes(buf[:n]) == want, rest, len(os.read(fd, 1 << 20)))
    os.close(fd)
"#;
    sandbox.run(script).await.unwrap();
    let out = sandbox.drain_output();
    assert!(out.contains("short True True True 0"), "{out:?}");
    assert!(out.contains("even True True True 0"), "{out:?}");
    let most = most.load(Ordering::SeqCst);
    assert!(
        most > 1,
        "the read was not pipelined: {most} chunk(s) in flight"
    );
}

/// Many threads reading different files at once (reads of one file are
/// serialized), each read held on the host, so their calls are outstanding
/// together: more than the guest's 1024 async calls if every read queued
/// all its chunks.  All reads return the right bytes, console output still
/// gets through, and each reader had more than one chunk in flight.
#[tokio::test]
async fn concurrent_readers_near_the_async_call_limit() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let memory = Memory::new(100 << 20);
    let data = pattern(2 << 20);
    for i in 0..40 {
        memory
            .write(&format!("f{i}"), Some(0), &data)
            .await
            .unwrap();
    }
    let most = hold_reads(&memory, Duration::from_secs(1));
    let mut sandbox = overlap_sandbox(memory, 512);
    let script = PATTERN_PY.to_owned()
        + r#"
import os, threading
want = pattern(2 << 20)
results = []
def read(i):
    fd = os.open('/mnt/mem/f%d' % i, os.O_RDONLY)
    got = b''
    while len(got) < len(want):
        c = os.pread(fd, len(want) - len(got), len(got))
        if not c:
            break
        got += c
    os.close(fd)
    print('reader', i, 'done', flush=True)
    results.append(got == want)
threads = [threading.Thread(target=read, args=(i,)) for i in range(40)]
for t in threads: t.start()
for t in threads: t.join()
print('readers', len(results), all(results))
"#;
    tokio::time::timeout(Duration::from_secs(300), sandbox.run(script))
        .await
        .unwrap()
        .unwrap();
    let out = sandbox.drain_output();
    assert!(out.contains("readers 40 True"), "{out:?}");
    assert_eq!(out.matches(" done").count(), 40, "{out:?}");
    let most = most.load(Ordering::SeqCst);
    eprintln!("most reads held at once: {most}");
    assert!(
        most > 40,
        "reads were not pipelined: {most} held at once for 40 readers"
    );
}

/// Window readers plus calls that are not windows: 48 threads printing 50
/// lines each and one opening and closing a file 500 times.  Every window completes at
/// once when the host releases the reads, and readers queue new windows in
/// the same entries as those completions arrive, while the other calls go
/// on.  Nothing pushes the host past its outstanding-call limit: no crash,
/// all bytes right, every line printed.
#[tokio::test]
async fn window_readers_and_other_calls_share_the_async_limit() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let memory = Memory::new(100 << 20);
    let data = pattern(1 << 20);
    for i in 0..96 {
        memory
            .write(&format!("f{i}"), Some(0), &data)
            .await
            .unwrap();
    }
    let most = hold_reads(&memory, Duration::from_millis(500));
    let mut sandbox = overlap_sandbox(memory, 512);
    let script = PATTERN_PY.to_owned()
        + r#"
import os, threading
want = pattern(1 << 20)
results = []
def read(i):
    for _ in range(3):
        fd = os.open('/mnt/mem/f%d' % i, os.O_RDONLY)
        got = b''
        while len(got) < len(want):
            # 1 MiB preads: 16-chunk windows, queued again as others
            # complete.  96 readers want more chunks than there are calls,
            # so some read one chunk at a time, outside any window.
            c = os.pread(fd, len(want) - len(got), len(got))
            if not c:
                break
            got += c
        os.close(fd)
        results.append(got == want)
def talk(t):
    for n in range(50):
        print('tick', t, n, flush=True)
def churn():
    for n in range(500):
        os.close(os.open('/mnt/mem/f0', os.O_RDONLY))
    print('opens done', flush=True)
threads = [threading.Thread(target=talk, args=(t,)) for t in range(48)]
threads.append(threading.Thread(target=churn))
threads += [threading.Thread(target=read, args=(i,)) for i in range(96)]
for t in threads: t.start()
for t in threads: t.join()
print('reads', len(results), all(results))
"#;
    tokio::time::timeout(Duration::from_secs(300), sandbox.run(script))
        .await
        .unwrap()
        .unwrap();
    let out = sandbox.drain_output();
    assert!(out.contains("reads 288 True"), "{out:?}");
    for t in 0..48 {
        for n in 0..50 {
            assert!(
                out.contains(&format!("tick {t} {n}\n")),
                "lost console line {t} {n}"
            );
        }
    }
    assert!(out.contains("opens done"), "{out:?}");
    let most = most.load(Ordering::SeqCst);
    eprintln!("most reads held at once: {most}");
    assert!(
        most > 96,
        "reads were not pipelined: {most} held at once for 96 readers"
    );
}

/// The chunks queued after a short one are cancelled, not awaited: the
/// backend never answers them, and read() returns anyway.
#[tokio::test]
async fn pipelined_read_cancels_chunks_after_a_short_one() {
    use std::time::Duration;
    const CHUNK: u64 = 64 * 1024;
    let memory = Memory::new(1 << 20);
    memory.write("f", Some(0), &pattern(300_000)).await.unwrap();
    *memory.read_cap.lock().unwrap() = Some(40_000);
    *memory.read_hook.lock().unwrap() = Some(Arc::new(|_, offset| {
        if offset >= CHUNK {
            Box::pin(std::future::pending())
        } else {
            Box::pin(async { Ok(()) })
        }
    }));
    let mut sandbox = overlap_sandbox(memory, 256);
    let script = r#"
import os
fd = os.open('/mnt/mem/f', os.O_RDONLY)
buf = bytearray(300000)
print('first', os.readv(fd, [buf]))
"#;
    tokio::time::timeout(Duration::from_secs(60), sandbox.run(script))
        .await
        .expect("read() waited for chunks past the short one")
        .unwrap();
    let out = sandbox.drain_output();
    assert!(out.contains("first 40000"), "{out:?}");
}

/// An error partway through a window fails the read() with that error, and
/// the chunks after it are cancelled, not awaited.
#[tokio::test]
async fn pipelined_read_error_mid_window() {
    use std::time::Duration;
    const CHUNK: u64 = 64 * 1024;
    let memory = Memory::new(1 << 20);
    memory.write("f", Some(0), &pattern(600_000)).await.unwrap();
    *memory.read_hook.lock().unwrap() = Some(Arc::new(|_, offset| {
        if offset == 2 * CHUNK {
            Box::pin(async { Err(io::ErrorKind::PermissionDenied.into()) })
        } else if offset > 2 * CHUNK {
            Box::pin(std::future::pending())
        } else {
            Box::pin(async { Ok(()) })
        }
    }));
    let mut sandbox = overlap_sandbox(memory, 256);
    let script = r#"
import errno, os
fd = os.open('/mnt/mem/f', os.O_RDONLY)
buf = bytearray(600000)
try:
    print('read', os.readv(fd, [buf]))
except OSError as e:
    print('error', errno.errorcode.get(e.errno, e.errno))
"#;
    tokio::time::timeout(Duration::from_secs(60), sandbox.run(script))
        .await
        .expect("read() waited for chunks past the failed one")
        .unwrap();
    let out = sandbox.drain_output();
    assert!(out.contains("error EACCES"), "{out:?}");
}
