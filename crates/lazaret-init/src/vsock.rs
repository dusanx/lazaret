//! Listening and connecting on vsock. rustix knows the address family but has no vsock address type,
//! so we supply `struct sockaddr_vm` ourselves.

use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};

use rustix::net::addr::{SocketAddrArg, SocketAddrLen, SocketAddrOpaque};
use rustix::net::{
    AddressFamily, SocketFlags, SocketType, accept_with, bind, connect, listen, socket_with,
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

/// Waits for the next connection.
pub fn accept(listener: impl AsFd) -> Res<File> {
    let fd = accept_with(listener, SocketFlags::CLOEXEC).ctx("vsock accept")?;
    Ok(File::from(fd))
}
