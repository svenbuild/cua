// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Telemetry delivery must not hold up a finite command. The reader of its
//! output waits until every process that holds the pipe is gone, so a delivery
//! worker that inherited it would keep the reader waiting for the network.

use std::io::Read;
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The worker's own network timeout is 3 seconds.
const LONG_BEFORE_THE_WORKER_GIVES_UP: Duration = Duration::from_millis(2_000);

#[test]
fn captured_output_ends_with_the_command_and_not_with_its_telemetry() {
    // A proxy that accepts and never answers holds the worker for its whole
    // timeout, and keeps the event on this machine.
    let blackhole = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}", blackhole.local_addr().unwrap());
    let (reached, worker_waits) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = blackhole.accept() {
            let mut first = [0; 7];
            let _ = stream.read_exact(&mut first);
            let _ = reached.send((first, stream));
        }
    });

    let home = tempfile::TempDir::new().unwrap();
    // An installation that has registered already sends nothing else.
    std::fs::write(home.path().join(".installation_recorded"), "1").unwrap();
    let releases = home.path().join(".release_installed");
    std::fs::create_dir(&releases).unwrap();
    std::fs::write(releases.join(env!("CARGO_PKG_VERSION")), "1").unwrap();

    // Asking for the status of a daemon that does not exist needs no desktop.
    let nobody = format!("cua-driver-latency-test-{}", std::process::id());
    let socket = if cfg!(windows) {
        format!(r"\\.\pipe\{nobody}")
    } else {
        format!("/tmp/{nobody}.sock")
    };
    let mut command = Command::new(env!("CARGO_BIN_EXE_cua-driver"));
    command
        .args(["status", "--socket", &socket])
        .env("CUA_DRIVER_RS_HOME", home.path())
        .env("CUA_DRIVER_TELEMETRY_HOME", home.path())
        .env("CUA_HOME", home.path())
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "1")
        .env_remove("DO_NOT_TRACK")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        command.env(name, &proxy);
    }
    let started = Instant::now();
    let output = command.output().expect("run cua-driver");
    let elapsed = started.elapsed();
    assert_eq!(output.status.code(), Some(1), "{output:?}");

    // The worker did start and was still waiting for the network.
    let (request, _held) = worker_waits
        .recv_timeout(Duration::from_secs(10))
        .expect("the telemetry worker reaches the proxy");
    assert_eq!(&request, b"CONNECT");
    assert!(elapsed < LONG_BEFORE_THE_WORKER_GIVES_UP, "{elapsed:?}");
}
