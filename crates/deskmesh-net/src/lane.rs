//! Asks the system to send DeskMesh's packets ahead of bulk traffic.
//!
//! On a busy Wi-Fi link an upload or download fills the computer's send
//! queue, and pointer packets wait behind it: on the Mac, ordinary packets
//! waited 200 ms on average and up to 1.4 s during an upload, while packets
//! marked as interactive voice went through in 3 ms. Waiting replies also make
//! the other computer hold back its own pointer packets, so the pointer lags in
//! both directions.

use std::net::UdpSocket;

/// Marks the socket as interactive voice traffic, so macOS sends its packets
/// in the low-delay Wi-Fi queue. DeskMesh sends only small packets, so this
/// takes nothing from other apps. Returns false if the system refused.
#[cfg(target_os = "macos")]
pub(crate) fn use_fast_lane(socket: &UdpSocket) -> bool {
    use std::os::fd::AsRawFd;

    let value = NET_SERVICE_TYPE_VO;
    // SAFETY: the descriptor belongs to a live socket, and the pointer and
    // length describe `value`, which outlives the call.
    let done = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_NET_SERVICE_TYPE,
            (&raw const value).cast(),
            size_of_val(&value) as libc::socklen_t,
        )
    };
    done == 0
}

/// Only the Mac needs this so far; elsewhere the socket is left as it is.
#[cfg(not(target_os = "macos"))]
pub(crate) fn use_fast_lane(_socket: &UdpSocket) -> bool {
    false
}

/// From the macOS SDK's `sys/socket.h`.
#[cfg(target_os = "macos")]
const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
#[cfg(target_os = "macos")]
const NET_SERVICE_TYPE_VO: libc::c_int = 4;

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn the_socket_is_marked_as_voice() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(use_fast_lane(&socket));

        let mut value: libc::c_int = -1;
        let mut len = size_of_val(&value) as libc::socklen_t;
        // SAFETY: as above, with `value` and `len` both outliving the call.
        let done = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                SO_NET_SERVICE_TYPE,
                (&raw mut value).cast(),
                &mut len,
            )
        };
        assert_eq!(done, 0);
        assert_eq!(value, NET_SERVICE_TYPE_VO);
    }
}
