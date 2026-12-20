//! Control messages from the host: shutdown, and questions about the guest.

use std::os::fd::OwnedFd;

use lazaret_proto::{Frame, read_frame, write_frame};

use crate::{maps, power, setup, shell, vsock};

/// Accepts control connections forever, one at a time.
pub fn serve(listener: OwnedFd) {
    loop {
        let mut conn = match vsock::accept(&listener) {
            Ok(conn) => conn,
            Err(e) => {
                println!("lazaret-init: {e}");
                std::thread::sleep(crate::net::ACCEPT_PAUSE);
                continue;
            }
        };
        match read_frame(&mut conn) {
            Ok(Some(Frame::Shutdown)) => {
                maps::flush();
                power::power_off();
            }
            Ok(Some(Frame::ListSessions)) => {
                let _ = write_frame(&mut conn, &Frame::Sessions(shell::tmux_sessions()));
            }
            Ok(Some(Frame::Boot)) => {
                let _ = write_frame(&mut conn, &Frame::Booted(shell::boot_script()));
            }
            Ok(Some(Frame::Setup(items))) => {
                setup::apply(items);
                let _ = write_frame(&mut conn, &Frame::SetupDone);
            }
            Ok(Some(other)) => println!("lazaret-init: control: unexpected {other:?}"),
            Ok(None) => {}
            Err(e) => println!("lazaret-init: control: {e}"),
        }
    }
}
