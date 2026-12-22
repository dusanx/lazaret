//! Control messages from the host: shutdown, the clock, and questions about the guest.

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
            Ok(Some(Frame::Time(ns))) => set_clock(ns),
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

/// Sets the guest's clock to the host's, when it is off by more than a moment.
fn set_clock(ns: u64) {
    use rustix::time::{ClockId, Timespec, clock_gettime, clock_settime};
    let host = Timespec {
        tv_sec: (ns / 1_000_000_000) as i64,
        tv_nsec: (ns % 1_000_000_000) as _,
    };
    let now = clock_gettime(ClockId::Realtime);
    let now_ns = i128::from(now.tv_sec) * 1_000_000_000 + i128::from(now.tv_nsec);
    let off = ((now_ns - i128::from(ns)) / 1_000_000) as i64;
    if off.abs() < 100 {
        return;
    }
    match clock_settime(ClockId::Realtime, host) {
        // Under a second is the boot's RTC, which counts whole seconds; not worth a line.
        Ok(()) if off.abs() < 1000 => {}
        Ok(()) => println!("lazaret-init: clock set from the host, it was {off} ms off"),
        Err(e) => println!("lazaret-init: set clock: {e}"),
    }
}
