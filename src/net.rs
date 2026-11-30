use std::collections::HashSet;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

pub fn magic_packet(mac: &[u8; 6]) -> [u8; 102] {
    let mut packet = [0xff; 102];
    for i in 0..16 {
        packet[6 + i * 6..12 + i * 6].copy_from_slice(mac);
    }
    packet
}

/// Sends the packet a few times: it is a single unacknowledged UDP datagram.
pub fn send_magic_packet(mac: &[u8; 6], dest: SocketAddrV4) -> io::Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    let packet = magic_packet(mac);
    for attempt in 0..3 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(50));
        }
        let sent = socket.send_to(&packet, dest)?;
        if sent != packet.len() {
            return Err(io::Error::other(format!(
                "short send: {sent} of {} bytes",
                packet.len()
            )));
        }
    }
    Ok(())
}

pub fn probe(addr: SocketAddrV4, timeout: Duration) -> io::Result<()> {
    TcpStream::connect_timeout(&SocketAddr::V4(addr), timeout).map(drop)
}

/// Polls `addr`, retrying the wake burst every two seconds until it answers.
pub fn wait_until_up(
    addr: SocketAddrV4,
    timeout: Duration,
    resend: impl FnMut(),
) -> Result<Duration, String> {
    wait_with_retry(timeout, |budget| probe(addr, budget), resend)
}

fn wait_with_retry(
    timeout: Duration,
    mut check: impl FnMut(Duration) -> io::Result<()>,
    mut resend: impl FnMut(),
) -> Result<Duration, String> {
    let retry_interval = Duration::from_secs(2);
    let start = Instant::now();
    let mut next_retry = start + retry_interval;
    let mut last_error = String::from("no answer");
    loop {
        if start.elapsed() >= timeout {
            return Err(last_error);
        }
        if Instant::now() >= next_retry {
            resend();
            next_retry = Instant::now() + retry_interval;
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(last_error);
        }
        let attempt = Instant::now();
        let budget = remaining
            .min(Duration::from_secs(1))
            .min(next_retry.saturating_duration_since(attempt));
        if budget.is_zero() {
            continue;
        }
        match check(budget) {
            Ok(()) => return Ok(start.elapsed()),
            Err(e) => last_error = e.to_string(),
        }
        // Refused/unreachable errors return at once; don't spin on them.
        let pause = Duration::from_millis(500)
            .saturating_sub(attempt.elapsed())
            .min(next_retry.saturating_duration_since(Instant::now()));
        thread::sleep(pause.min(timeout.saturating_sub(start.elapsed())));
    }
}

/// MACs of this machine: its interfaces' MACs plus those of any preset whose
/// IP is assigned here (mac_address misses interfaces on some systems).
pub fn local_macs() -> HashSet<[u8; 6]> {
    let mut macs: HashSet<[u8; 6]> = mac_address::MacAddressIterator::new()
        .map(|it| it.map(|m| m.bytes()).filter(|m| *m != [0; 6]).collect())
        .unwrap_or_default();
    for p in crate::presets::PRESETS {
        if is_local_ip(p.ip) {
            macs.extend(p.macs.iter().copied());
        }
    }
    macs
}

/// Binding fails with "address not available" unless the IP is ours.
fn is_local_ip(ip: Ipv4Addr) -> bool {
    UdpSocket::bind(SocketAddrV4::new(ip, 0)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn only_assigned_ips_are_local() {
        assert!(is_local_ip(Ipv4Addr::LOCALHOST));
        assert!(!is_local_ip(Ipv4Addr::new(192, 0, 2, 1)));
    }

    #[test]
    fn packet_is_sync_stream_then_sixteen_macs() {
        let mac = [1, 2, 3, 4, 5, 6];
        let packet = magic_packet(&mac);
        assert_eq!(&packet[..6], &[0xff; 6]);
        assert!(packet[6..].chunks(6).all(|c| c == mac));
    }

    #[test]
    fn sends_packets_over_loopback() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let SocketAddr::V4(addr) = receiver.local_addr().unwrap() else {
            unreachable!()
        };
        let mac = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        send_magic_packet(&mac, addr).unwrap();
        let mut buf = [0u8; 200];
        let (len, _) = receiver.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..len], &magic_packet(&mac));
    }

    #[test]
    fn wait_reports_listening_port_and_times_out_on_closed_one() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(open) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        assert!(wait_until_up(open, Duration::from_secs(2), || panic!("already up")).is_ok());
        drop(listener);
        let start = Instant::now();
        assert!(wait_until_up(open, Duration::from_millis(700), || panic!("too soon")).is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn wait_retries_until_a_later_burst_wakes_the_target() {
        use std::cell::Cell;

        let retries = Cell::new(0);
        let start = Instant::now();
        let mut sent_at = Vec::new();
        let result = wait_with_retry(
            Duration::from_secs(7),
            |budget| {
                assert!(!budget.is_zero() && budget <= Duration::from_secs(1));
                if retries.get() == 2 {
                    Ok(())
                } else {
                    Err(io::Error::from(io::ErrorKind::ConnectionRefused))
                }
            },
            || {
                retries.set(retries.get() + 1);
                sent_at.push(start.elapsed());
            },
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(sent_at.len(), 2);
        assert!(sent_at[0] >= Duration::from_secs(2));
        assert!(sent_at[1] - sent_at[0] >= Duration::from_secs(2));
    }

    #[test]
    fn wait_stops_retrying_at_the_deadline_and_keeps_the_probe_error() {
        let mut retries = 0;
        let result = wait_with_retry(
            Duration::from_millis(2200),
            |_| Err(io::Error::new(io::ErrorKind::TimedOut, "check timed out")),
            || retries += 1,
        );
        assert_eq!(result, Err("check timed out".into()));
        assert_eq!(retries, 1);
    }
}
