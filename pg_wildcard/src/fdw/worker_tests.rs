// SPDX-License-Identifier: Apache-2.0
use super::super::{Producer, Session, Stream};
use super::{PENDING, Pending, Worker};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn session(token: &str) -> Session {
    Session::from_options(&std::collections::HashMap::from([(
        "bearer_token".into(),
        token.into(),
    )]))
    .unwrap()
}

#[test]
fn overdue_drop_keeps_join_across_identities_until_destruction() {
    // Don't drive this runtime until after admission has been tried again.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let owner = session("first-test-token");
    let other = session("second-test-token");
    let (producer, rx, terminal) =
        Producer::channel(Some(owner.limiter.clone().try_acquire_owned().unwrap()));
    let task = runtime.spawn(async move {
        std::future::pending::<()>().await;
        producer.finish(Ok(()));
    });
    let mut task = Worker::new(task, owner.pending.clone());
    task.deadline = Some(Instant::now());
    let stream = Stream {
        rx,
        terminal,
        task,
        metrics: Arc::default(),
    };
    drop(stream);
    drop(owner);
    assert_eq!(other.limiter.available_permits(), 3);
    assert_eq!(other.start("SELECT 1", None).err(), Some(PENDING));
    assert_eq!(other.pending.0.lock().unwrap().len(), 1);
    drop(runtime);
    assert_eq!(other.pending.check(), Ok(()));
    assert!(other.pending.0.lock().unwrap().is_empty());
    assert_eq!(other.limiter.available_permits(), 4);
}

#[test]
fn runtime_shutdown_cannot_confirm_a_published_success() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let (producer, rx, terminal) = Producer::channel(None);
    let (published, ready) = tokio::sync::oneshot::channel();
    let task = runtime.spawn(async move {
        producer.finish(Ok(()));
        published.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    runtime.block_on(ready).unwrap();
    assert!(!task.is_finished());
    let mut stream = Stream {
        rx,
        terminal,
        task: Worker::new(task, Arc::default()),
        metrics: Arc::default(),
    };
    drop(runtime);
    assert!(matches!(
        stream.receive(|| {}),
        Err(antalya_rs::Error::Unconfirmed)
    ));
    assert_eq!(stream.close(|| {}), Ok(()));
}

#[test]
fn deferred_panic_is_reported_once_and_the_handle_is_consumed() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let pending = Arc::new(Pending::default());
    struct PanicOnCancel;
    impl Drop for PanicOnCancel {
        fn drop(&mut self) {
            panic!("injected cancellation panic");
        }
    }
    let guard = PanicOnCancel;
    let task = runtime.spawn(async move {
        let _guard = guard;
        std::future::pending::<()>().await;
    });
    let mut worker = Worker::new(task, pending.clone());
    worker.deadline = Some(Instant::now());
    assert_eq!(worker.cancel(|| {}), Err(PENDING));
    drop(worker);
    drop(runtime);
    assert_eq!(
        pending.check(),
        Err("previous Antalya scan worker panicked during cancellation")
    );
    assert_eq!(pending.check(), Ok(()));
}

#[test]
fn normal_completion_waits_for_worker_return_with_interrupt_checks() {
    let owner = session("test-token");
    let (producer, rx, terminal) = Producer::channel(None);
    let (published, ready) = std::sync::mpsc::channel();
    let (resume, gate) = tokio::sync::oneshot::channel();
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let marker = finished.clone();
    let task = owner.runtime.spawn(async move {
        producer.finish(Ok(()));
        published.send(()).unwrap();
        gate.await.unwrap();
        marker.store(true, std::sync::atomic::Ordering::Release);
    });
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    let mut stream = Stream {
        rx,
        terminal,
        task: Worker::new(task, owner.pending.clone()),
        metrics: Arc::default(),
    };
    let mut checks = 0;
    let mut resume = Some(resume);
    let result = stream.receive(|| {
        checks += 1;
        if checks == 2 {
            resume.take().unwrap().send(()).unwrap();
        }
    });
    assert!(matches!(result, Ok(super::super::Poll::Complete)));
    assert!(finished.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(stream.close(|| {}), Ok(()));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "opt-in standalone harness only, aborts an isolated no-core child"]
fn worker_process_abort() {
    use std::{
        io::Write,
        os::unix::process::ExitStatusExt,
        process::{Command, Stdio},
    };

    const CHILD: &str = "WILDCARD_TEST_ABORT_CHILD";
    const MARKER: &[u8] = b"worker armed with producer and permit\n";
    const ARGS: [&str; 5] = [
        "--exact",
        "transport::worker::tests::worker_process_abort",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ];
    assert_eq!(env!("CARGO_PKG_NAME"), "wildcard-fdw-transport-tests");
    // A piped core handler can ignore RLIMIT_CORE. Never run with one.
    assert_eq!(
        std::fs::read_to_string("/proc/sys/kernel/core_pattern")
            .unwrap()
            .trim(),
        "core"
    );
    if std::env::var_os(CHILD).is_some() {
        assert_eq!(std::env::var(CHILD).unwrap(), "armed");
        assert!(std::env::args().skip(1).eq(ARGS));
        let limits = std::fs::read_to_string("/proc/self/limits").unwrap();
        assert!(limits.lines().any(|line| {
            line.split_whitespace()
                .eq(["Max", "core", "file", "size", "0", "0", "bytes"])
        }));
        let owner = session("abort-test-token");
        let limiter = owner.limiter.clone();
        let (producer, _rx, _terminal) =
            Producer::channel(Some(limiter.clone().try_acquire_owned().unwrap()));
        let task = owner.runtime.spawn(async move {
            let _live = producer;
            assert_eq!(limiter.available_permits(), 3);
            let mut err = std::io::stderr().lock();
            err.write_all(MARKER).unwrap();
            err.flush().unwrap();
            std::process::abort();
        });
        let result = owner.runtime.block_on(task);
        panic!("worker returned unexpectedly: {result:?}");
    }

    let mut child = Command::new("/bin/sh")
        .args(["-c", "ulimit -c 0 && exec \"$@\"", "worker-test"])
        .arg(std::env::current_exe().unwrap())
        .args(ARGS)
        .env(CHILD, "armed")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            result => {
                let _ = child.kill();
                child.wait().unwrap();
                panic!("worker child failed to exit in time: {result:?}");
            }
        }
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.stderr, MARKER);
    assert_eq!(out.status.signal(), Some(libc::SIGABRT));
    assert!(!out.status.core_dumped());
}

// The loopback peer holds the first response open and rejects the control.
// A second request with the right ID, marker and user proves an attempt.
fn held_request(probe: bool) {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    fn request(server: &TcpListener) -> (TcpStream, String) {
        let until = Instant::now() + Duration::from_secs(4);
        let mut socket = loop {
            match server.accept() {
                Ok((s, _)) => break s,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < until, "missing HTTP request");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(err) => panic!("fixture accept: {err}"),
            }
        };
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut bytes = Vec::new();
        loop {
            let mut chunk = [0; 4096];
            let n = socket.read(&mut chunk).unwrap();
            assert!(n > 0 && bytes.len() + n <= 32768);
            bytes.extend_from_slice(&chunk[..n]);
            if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                let size = headers
                    .lines()
                    .find_map(|h| h.strip_prefix("content-length:"))
                    .map_or(0, |s| s.trim().parse::<usize>().unwrap());
                if bytes.len() >= end + 4 + size {
                    return (socket, String::from_utf8(bytes).unwrap());
                }
            }
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let owner = Session::from_options(&std::collections::HashMap::from([
        (
            "url".into(),
            format!("http://{}", listener.local_addr().unwrap()),
        ),
        ("bearer_token".into(), "fixture-test".into()),
        ("timeout_ms".into(), "8000".into()),
    ]))
    .unwrap();
    let mut stream = owner
        .start_selected("SELECT 17", probe.then_some("SELECT 18"), None)
        .unwrap();
    let (_socket, first) = request(&listener);
    fn parameter<'a>(request: &'a str, name: &str) -> &'a str {
        let target = request.split_ascii_whitespace().nth(1).unwrap();
        let mut values = target
            .split_once('?')
            .unwrap()
            .1
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .filter_map(|(key, value)| (key == name).then_some(value));
        let value = values.next().unwrap();
        assert!(values.next().is_none());
        value
    }
    let id = parameter(&first, "query_id");
    let nonce = parameter(&first, "log_comment");
    assert!(uuid::Uuid::parse_str(id.strip_prefix("wildcard-").unwrap()).is_ok());
    assert!(uuid::Uuid::parse_str(nonce).is_ok());
    assert_eq!(first.contains("EXPLAIN"), probe);
    let peer = std::thread::spawn(move || {
        let (mut second, cancel) = request(&listener);
        // Even a denied control must not be retried on repeated close.
        second
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        (listener, cancel)
    });
    let _ = stream.close(|| {});
    let _ = stream.close(|| {});
    assert!(stream.receive(|| {}).is_err());
    drop(stream);
    let (listener, cancel) = peer.join().unwrap();
    assert!(cancel.contains("KILL QUERY"));
    assert!(parameter(&cancel, "param_id") == id);
    assert!(parameter(&cancel, "param_nonce") == nonce);
    assert!(cancel.contains("log_comment") && cancel.contains("currentUser"));
    assert_eq!(owner.limiter.available_permits(), 4);
    assert_eq!(owner.pending.check(), Ok(()));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn cancel_pending_data_once() {
    held_request(false);
}

#[test]
fn cancel_pending_plan_probe_once() {
    held_request(true);
}

#[test]
fn closed_before_first_poll_never_dispatches() {
    use super::super::until_closed;
    use tokio::sync::mpsc;

    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let (tx, mut rx) = mpsc::channel::<u8>(1);
    let mut dispatched = false;
    let work = async {
        dispatched = true;
        Ok(())
    };
    rx.close();
    assert!(matches!(
        rt.block_on(until_closed(&tx, work)),
        Err(antalya_rs::Error::Unconfirmed)
    ));
    assert!(!dispatched);
}

#[test]
fn cooperative_wait_falls_back_to_abort_once_the_budget_is_spent() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let pending = Arc::new(Pending::default());
    let owner = session("test-token");
    let permit = owner.limiter.clone().try_acquire_owned().unwrap();
    let task = rt.spawn(async move {
        let _held = permit;
        std::future::pending::<()>().await;
    });
    let mut worker = Worker::new(task, pending.clone()).cooperative();
    worker.deadline = Some(Instant::now());
    assert_eq!(worker.cancel(|| {}), Err(PENDING));
    drop(worker);
    assert_eq!(pending.check(), Err(PENDING));
    assert_eq!(owner.limiter.available_permits(), 3);
    rt.block_on(tokio::task::yield_now());
    assert_eq!(pending.check(), Ok(()));
    assert_eq!(pending.check(), Ok(()));
    assert_eq!(owner.limiter.available_permits(), 4);
}
