use cranvr_proto::udp_pace::{is_tx_queue_full, send_with_backpressure, UdpBurstPacer};
use std::{
    io,
    net::{IpAddr, Ipv4Addr},
};

#[test]
fn backpressure_retries_transient_enobufs_and_signals_congestion() {
    let mut attempts = 0u32;
    let (res, congested) = send_with_backpressure(|| {
        attempts += 1;
        if attempts < 3 {
            Err(io::Error::from_raw_os_error(55))
        } else {
            Ok(1400usize)
        }
    });
    assert_eq!(res.expect("succeeded after ENOBUFS backoff"), 1400);
    assert!(congested);
    assert_eq!(attempts, 3);
}

#[test]
fn backpressure_passes_non_congestion_errors_immediately() {
    let mut attempts = 0u32;
    let (res, congested) = send_with_backpressure(|| -> io::Result<usize> {
        attempts += 1;
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
    });
    assert!(res.is_err());
    assert!(!congested);
    assert_eq!(attempts, 1);
    assert!(is_tx_queue_full(&io::Error::from_raw_os_error(55)));
    assert!(is_tx_queue_full(&io::Error::from_raw_os_error(105)));
    assert!(is_tx_queue_full(&io::Error::from(
        io::ErrorKind::WouldBlock
    )));
}

#[test]
fn burst_pacer_keeps_zero_delay_on_loopback_and_small_frames_and_escalates_on_congestion() {
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));

    assert_eq!(UdpBurstPacer::for_burst(loopback, 400).pace_us(), 0);
    assert_eq!(UdpBurstPacer::for_burst(lan, 24).pace_us(), 0);
    assert_eq!(UdpBurstPacer::for_burst_over(lan, 64, 64).pace_us(), 0);
    assert_eq!(UdpBurstPacer::for_burst_over(lan, 100, 64).pace_us(), 140);
    assert_eq!(UdpBurstPacer::for_burst(lan, 40).pace_us(), 75);
    assert_eq!(UdpBurstPacer::for_burst(lan, 100).pace_us(), 140);

    let mut large = UdpBurstPacer::for_burst(lan, 300);
    assert_eq!(large.pace_us(), 240);
    large.on_congestion();
    assert_eq!(large.pace_us(), 480);
    large.on_congestion();
    assert_eq!(large.pace_us(), 900);

    assert_eq!(UdpBurstPacer::for_lan_burst(loopback, 500).pace_us(), 0);
    assert_eq!(UdpBurstPacer::for_lan_burst(lan, 96).pace_us(), 0);
    assert_eq!(UdpBurstPacer::for_lan_burst(lan, 160).pace_us(), 40);
    assert_eq!(UdpBurstPacer::for_lan_burst(lan, 400).pace_us(), 90);
}
