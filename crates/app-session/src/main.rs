//! `fenestra-session.exe`: one process per Share or Watch (spec §3.E).
//!
//! Spawned by the launcher with stdin/stdout pipes (`docs/IPC.md`). Owns the
//! signaling WebSocket, capture, D3D11, the hardware MFT, (Phase 3) str0m and
//! all peers, and the frameless session window. Exits when the session ends;
//! process exit returns every byte of driver / Media Foundation state.

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod engine;
mod render;
mod target;
mod ui;

use std::sync::mpsc;
use std::time::Duration;

use fenestra_ipc::{self as ipc, EndReason, ToChild, ToLauncher};

use engine::{Engine, Ev};

fn main() {
    let (tx, rx) = mpsc::channel::<Ev>();
    // stdin reader: the launcher's commands. EOF = launcher gone -> stop.
    let rtx = tx.clone();
    std::thread::Builder::new()
        .name("fenestra-ipc-in".into())
        .spawn(move || {
            let mut r = std::io::stdin().lock();
            loop {
                match ipc::read_line::<ToChild>(&mut r) {
                    Ok(Some(m)) => {
                        if rtx.send(Ev::Ipc(Some(m))).is_err() {
                            return;
                        }
                    }
                    Ok(None) | Err(_) => {
                        let _ = rtx.send(Ev::Ipc(None));
                        return;
                    }
                }
            }
        })
        .expect("spawn ipc reader");

    let start = match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ev::Ipc(Some(ToChild::Start(s)))) if s.v == ipc::VERSION => s,
        other => {
            eprintln!("session: expected start (v{}), got {:?}", ipc::VERSION, other.map(|e| e.name()));
            std::process::exit(2);
        }
    };
    let _ = ipc::write_line(&mut std::io::stdout(), &ToLauncher::Hello { v: ipc::VERSION, pid: std::process::id() });

    let mode = start.mode;
    let engine = Engine::new(start, tx.clone(), rx);
    let worker = std::thread::Builder::new().name("fenestra-engine".into()).spawn(move || engine.run()).expect("spawn engine");
    ui::run(mode, move |c| {
        let _ = tx.send(Ev::Ui(c));
    });
    let (reason, message) = worker.join().unwrap_or((EndReason::Error, "engine panicked".into()));
    let _ = ipc::write_line(&mut std::io::stdout(), &ToLauncher::Ended { reason, message });
    std::process::exit(if reason == EndReason::Error { ipc::EXIT_REPORTED_ERROR } else { ipc::EXIT_OK });
}
