//! Guest TCP ports on the host's 127.0.0.1 (machine.toml `ports`): each host connection
//! becomes a vsock connection to init, which connects to the guest port.

use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use lazaret_proto::FORWARD_PORT;

use crate::config::PortMap;
use crate::hybrid_vsock;
use crate::start::say;

/// All ports together; each connection costs two threads and four descriptors.
const MAX_CONNECTIONS: usize = 128;
/// After a failed accept (out of descriptors, say): don't spin.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// Listens on each port; returns the ones that work. Runs until the process ends.
pub fn start(socket: &Path, ports: &[PortMap]) -> Vec<PortMap> {
    let active = Arc::new(AtomicUsize::new(0));
    let mut open = Vec::new();
    for &p in ports {
        let listener = match TcpListener::bind(("127.0.0.1", p.host)) {
            Ok(l) => l,
            Err(e) => {
                say(&format!(
                    "\x1b[33mport {}: can't listen on 127.0.0.1:{} ({e}); skipped\x1b[0m",
                    p.guest, p.host
                ));
                continue;
            }
        };
        let (socket, active) = (socket.to_path_buf(), Arc::clone(&active));
        thread::spawn(move || serve(listener, socket, p.guest, active));
        open.push(p);
    }
    open
}

fn serve(listener: TcpListener, socket: PathBuf, guest: u16, active: Arc<AtomicUsize>) {
    for conn in listener.incoming() {
        let tcp = match conn {
            Ok(tcp) => tcp,
            Err(_) => {
                thread::sleep(ACCEPT_PAUSE);
                continue;
            }
        };
        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let (socket, done) = (socket.clone(), Arc::clone(&active));
        let spawned = thread::Builder::new().spawn(move || {
            if let Err(e) = forward(tcp, &socket, guest) {
                say(&format!("port {guest}: {e}"));
            }
            done.fetch_sub(1, Ordering::SeqCst);
        });
        if spawned.is_err() {
            active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn forward(tcp: TcpStream, socket: &Path, guest: u16) -> Result<(), String> {
    let mut vm = hybrid_vsock::connect(socket, FORWARD_PORT)?;
    io::Write::write_all(&mut vm, &guest.to_be_bytes()).map_err(|e| e.to_string())?;
    let (mut tcp_read, mut vm_write) = (
        tcp.try_clone().map_err(|e| e.to_string())?,
        vm.try_clone().map_err(|e| e.to_string())?,
    );
    let upload = thread::Builder::new()
        .spawn(move || {
            let _ = io::copy(&mut tcp_read, &mut vm_write);
            let _ = vm_write.shutdown(Shutdown::Write);
        })
        .map_err(|e| e.to_string())?;
    download(vm, tcp);
    let _ = upload.join();
    Ok(())
}

fn download(mut vm: UnixStream, mut tcp: TcpStream) {
    let _ = io::copy(&mut vm, &mut tcp);
    let _ = tcp.shutdown(Shutdown::Write);
}
