//! Listening and connecting on vsock. rustix knows the address family but has no vsock address type,
//! so we supply `struct sockaddr_vm` ourselves.

use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};

use rustix::net::addr::{SocketAddrArg, SocketAddrLen, SocketAddrOpaque};
use rustix::net::{
    AddressFamily, SocketAddrAny, SocketFlags, SocketType, acceptfrom_with, bind, connect, listen,
    socket_with,
};

use crate::{Context, Res};

/// VMADDR_CID_ANY: accept connections addressed to any of our CIDs.
const CID_ANY: u32 = u32::MAX;
/// VMADDR_CID_HOST.
const CID_HOST: u32 = 2;
const BACKLOG: i32 = 8;

/// `struct sockaddr_vm` from `<linux/vm_sockets.h>`.
#[repr(C)]
struct SockaddrVm {
    family: u16,
    reserved1: u16,
    port: u32,
    cid: u32,
    flags: u8,
    zero: [u8; 3],
}

struct VsockAddr {
    cid: u32,
    port: u32,
}

// SAFETY: `f` receives a pointer to a fully initialized `sockaddr_vm` that lives on
// this stack frame for the whole call, together with its exact size.
#[allow(unsafe_code)]
unsafe impl SocketAddrArg for VsockAddr {
    unsafe fn with_sockaddr<R>(
        &self,
        f: impl FnOnce(*const SocketAddrOpaque, SocketAddrLen) -> R,
    ) -> R {
        let addr = SockaddrVm {
            family: AddressFamily::VSOCK.as_raw(),
            reserved1: 0,
            port: self.port,
            cid: self.cid,
            flags: 0,
            zero: [0; 3],
        };
        f(
            (&raw const addr).cast(),
            size_of::<SockaddrVm>() as SocketAddrLen,
        )
    }
}

/// A listening vsock stream socket on `port`.
pub fn listen_on(port: u32) -> Res<OwnedFd> {
    let what = format!("listen on vsock port {port}");
    let fd = socket_with(
        AddressFamily::VSOCK,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .ctx(&what)?;
    bind(&fd, &VsockAddr { cid: CID_ANY, port }).ctx(&what)?;
    listen(&fd, BACKLOG).ctx(&what)?;
    Ok(fd)
}

/// Connects to `port` on the host.
pub fn connect_host(port: u32) -> Res<File> {
    let what = format!("connect to host vsock port {port}");
    let fd = socket_with(
        AddressFamily::VSOCK,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .ctx(&what)?;
    connect(
        &fd,
        &VsockAddr {
            cid: CID_HOST,
            port,
        },
    )
    .ctx(&what)?;
    Ok(File::from(fd))
}

/// Waits for the next connection from the host; others (a guest program through vsock
/// loopback) are closed at once.
pub fn accept(listener: impl AsFd) -> Res<File> {
    loop {
        let (fd, peer) = acceptfrom_with(&listener, SocketFlags::CLOEXEC).ctx("vsock accept")?;
        match peer.as_ref().and_then(peer_cid) {
            Some(CID_HOST) => return Ok(File::from(fd)),
            cid => println!("lazaret-init: refused a vsock connection from {cid:?}, not the host"),
        }
    }
}

/// The CID in a `sockaddr_vm`.
fn peer_cid(addr: &SocketAddrAny) -> Option<u32> {
    if addr.address_family() != AddressFamily::VSOCK
        || (addr.addr_len() as usize) < size_of::<SockaddrVm>()
    {
        return None;
    }
    // SAFETY: the address is a sockaddr_vm of at least that size, checked above; the
    // storage it points into is aligned for any socket address.
    #[allow(unsafe_code)]
    let vm = unsafe { &*addr.as_ptr().cast::<SockaddrVm>() };
    Some(vm.cid)
}
