//! Live tests for ICMP ping. Ignored by default and a no-op unless
//! `P0UND_LIVE=1`. Loopback only: nothing is sent to the Internet.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use p0und_win::icmp::{default_gateway, ping};

fn live() -> bool {
    std::env::var("P0UND_LIVE").as_deref() == Ok("1")
}

#[test]
#[ignore = "live: pings 127.0.0.1; set P0UND_LIVE=1"]
fn loopback_ping_answers_every_echo_quickly() {
    if !live() {
        return;
    }
    let t = Instant::now();
    let r = ping("127.0.0.1", 5, 200).unwrap();
    println!("{r:?} in {:?}", t.elapsed());
    assert_eq!(r.len(), 5);
    for (i, rtt) in r.iter().enumerate() {
        let ms = rtt.unwrap_or_else(|| panic!("echo {i} was lost"));
        assert!((0.0..50.0).contains(&ms), "echo {i}: {ms} ms");
    }
    // Four 200 ms gaps: the cadence is honoured.
    assert!(
        t.elapsed() >= Duration::from_millis(800),
        "{:?}",
        t.elapsed()
    );
}

#[test]
#[ignore = "live: pings 127.0.0.1; set P0UND_LIVE=1"]
fn interval_below_200_ms_is_clamped_up() {
    if !live() {
        return;
    }
    let t = Instant::now();
    let r = ping("127.0.0.1", 3, 1).unwrap();
    assert_eq!(r.len(), 3);
    assert!(
        t.elapsed() >= Duration::from_millis(400),
        "{:?}",
        t.elapsed()
    );
}

#[test]
#[ignore = "live: pings 127.0.0.1; set P0UND_LIVE=1"]
fn bad_hosts_are_errors_not_pings() {
    if !live() {
        return;
    }
    assert!(ping("", 1, 200).is_err());
    assert!(ping("has space", 1, 200).is_err());
    assert!(ping("https://127.0.0.1", 1, 200).is_err());
}

#[test]
#[ignore = "live: reads the routing table; set P0UND_LIVE=1"]
fn default_gateway_is_none_or_an_ipv4() {
    if !live() {
        return;
    }
    let g = default_gateway();
    println!("default gateway: {g:?}");
    if let Some(text) = g {
        assert!(text.parse::<Ipv4Addr>().is_ok(), "{text}");
    }
}
