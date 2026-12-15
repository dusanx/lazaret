//! Guest networking. There is no network card: the loopback interface carries a local
//! proxy port, and each proxy connection is forwarded to the host gateway over vsock.

use std::fs::File;
use std::io::{self, Read};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown as TcpShutdown, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use lazaret_proto::GATEWAY_PORT;
use rustix::net::netlink::SocketAddrNetlink;
use rustix::net::{
    AddressFamily, RecvFlags, SendFlags, Shutdown, SocketFlags, SocketType, recv, sendto, shutdown,
    socket_with,
};

use crate::{Context, Res, vsock};

/// Must match http_proxy in the base image (crates/lazaret-cli/src/build/guest/customize-base.sh).
pub const PROXY_ADDR: &str = lazaret_proto::GUEST_PROXY;
/// After a failed accept (out of descriptors, say): don't spin.
pub const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// Sets the loopback interface up with one netlink RTM_NEWLINK request.
pub fn loopback_up() -> Res<()> {
    const RTM_NEWLINK: u16 = 16;
    const NLMSG_ERROR: u16 = 2;
    const NLM_F_REQUEST_ACK: u16 = 0x1 | 0x4;
    const IFF_UP: u32 = 0x1;
    // The kernel always gives loopback interface index 1.
    const LOOPBACK: i32 = 1;

    let fd = socket_with(
        AddressFamily::NETLINK,
        SocketType::RAW,
        SocketFlags::CLOEXEC,
        None,
    )
    .ctx("netlink socket")?;
    // struct nlmsghdr, then struct ifinfomsg.
    let mut msg = Vec::with_capacity(32);
    msg.extend(32u32.to_ne_bytes());
    msg.extend(RTM_NEWLINK.to_ne_bytes());
    msg.extend(NLM_F_REQUEST_ACK.to_ne_bytes());
    msg.extend(1u32.to_ne_bytes()); // sequence
    msg.extend(0u32.to_ne_bytes()); // port id: the kernel fills it in
    msg.extend([0u8, 0]); // family AF_UNSPEC, padding
    msg.extend(0u16.to_ne_bytes()); // device type
    msg.extend(LOOPBACK.to_ne_bytes());
    msg.extend(IFF_UP.to_ne_bytes()); // flags
    msg.extend(IFF_UP.to_ne_bytes()); // change mask
    sendto(&fd, &msg, SendFlags::empty(), &SocketAddrNetlink::new(0, 0)).ctx("netlink send")?;

    let mut reply = [0u8; 256];
    let (n, _) = recv(&fd, &mut reply, RecvFlags::empty()).ctx("netlink reply")?;
    let kind = u16::from_ne_bytes([reply[4], reply[5]]);
    if n < 20 || kind != NLMSG_ERROR {
        return Err("loopback up: unexpected netlink reply".into());
    }
    match i32::from_ne_bytes([reply[16], reply[17], reply[18], reply[19]]) {
        0 => Ok(()),
        e => Err(format!("loopback up: {}", io::Error::from_raw_os_error(-e))),
    }
}

/// Any guest process can connect; each connection costs two threads and four descriptors.
const MAX_CONNECTIONS: usize = 128;

/// Accepts proxy connections forever and forwards each to the host gateway.
pub fn serve_proxy(listener: TcpListener) {
    let active = Arc::new(AtomicUsize::new(0));
    for conn in listener.incoming() {
        let tcp = match conn {
            Ok(tcp) => tcp,
            Err(e) => {
                println!("lazaret-init: proxy accept: {e}");
                thread::sleep(ACCEPT_PAUSE);
                continue;
            }
        };
        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let done = Arc::clone(&active);
        let spawned = thread::Builder::new().spawn(move || {
            forward(tcp);
            done.fetch_sub(1, Ordering::SeqCst);
        });
        if spawned.is_err() {
            active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Host connections to guest TCP ports (machine.toml `ports`): the host names the port,
/// we connect to it on loopback. Only the host can connect here.
pub fn serve_forward(listener: OwnedFd) {
    let active = Arc::new(AtomicUsize::new(0));
    loop {
        let host = match vsock::accept(&listener) {
            Ok(c) => c,
            Err(e) => {
                println!("lazaret-init: forward accept: {e}");
                thread::sleep(ACCEPT_PAUSE);
                continue;
            }
        };
        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let done = Arc::clone(&active);
        let spawned = thread::Builder::new().spawn(move || {
            to_guest_port(host);
            done.fetch_sub(1, Ordering::SeqCst);
        });
        if spawned.is_err() {
            active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn to_guest_port(mut host: File) {
    let mut port = [0u8; 2];
    if host.read_exact(&mut port).is_err() {
        return;
    }
    let port = u16::from_be_bytes(port);
    // A server may listen on IPv4 or IPv6 loopback only.
    let Ok(tcp) = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .or_else(|_| TcpStream::connect((Ipv6Addr::LOCALHOST, port)))
    else {
        return;
    };
    copy_both(host, tcp);
}

pub fn listen_proxy() -> Res<TcpListener> {
    TcpListener::bind(PROXY_ADDR).ctx(&format!("listen on {PROXY_ADDR}"))
}

/// Lets a gateway in this guest (a nested machine's) send its connections to ours.
pub fn mark_guest() {
    let path = std::path::Path::new(lazaret_proto::GUEST_MARKER);
    let res = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, format!("proxy {PROXY_ADDR}\n")));
    if let Err(e) = res {
        println!("lazaret-init: write {}: {e}", path.display());
    }
}

fn forward(tcp: TcpStream) {
    let host = match vsock::connect_host(GATEWAY_PORT) {
        Ok(host) => host,
        Err(e) => {
            println!("lazaret-init: proxy: {e}");
            return;
        }
    };
    copy_both(host, tcp);
}

/// Copies both ways until both directions end.
fn copy_both(host: File, tcp: TcpStream) {
    let (Ok(mut tcp_read), Ok(mut host_write)) = (tcp.try_clone(), host.try_clone()) else {
        return;
    };
    let upload = thread::Builder::new().spawn(move || {
        let _ = io::copy(&mut tcp_read, &mut host_write);
        let _ = shutdown(&host_write, Shutdown::Write);
    });
    let Ok(upload) = upload else { return };
    download(host, tcp);
    let _ = upload.join();
}

fn download(mut host: File, mut tcp: TcpStream) {
    let _ = io::copy(&mut host, &mut tcp);
    let _ = tcp.shutdown(TcpShutdown::Write);
}
