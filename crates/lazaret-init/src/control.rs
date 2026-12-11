//! Control messages from the host. For now only `Shutdown`.

use std::os::fd::OwnedFd;

use lazaret_proto::{Frame, read_frame};

use crate::{power, vsock};

/// Accepts control connections forever, one at a time.
pub fn serve(listener: OwnedFd) {
    loop {
        let mut conn = match vsock::accept(&listener) {
            Ok(conn) => conn,
            Err(e) => {
                println!("lazaret-init: {e}");
                continue;
            }
        };
        match read_frame(&mut conn) {
            Ok(Some(Frame::Shutdown)) => {
                println!("lazaret-init: shutdown requested");
                power::power_off();
            }
            Ok(Some(other)) => println!("lazaret-init: control: unexpected {other:?}"),
            Ok(None) => {}
            Err(e) => println!("lazaret-init: control: {e}"),
        }
    }
}
