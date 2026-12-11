//! ICMP echo ("ping") over the Windows IP Helper API, IPv4 only.
//!
//! [`ping`] sends `count` echo requests of 32 bytes to one host, one at a
//! time (an echo is sent only after the previous one was answered or timed
//! out), so there is never more than one request in flight. The cadence is
//! one request per `interval_ms`, clamped to at least [`MIN_INTERVAL_MS`], so
//! it cannot flood a host.
//!
//! **Round-trip time.** The reply's own `RoundTripTime` field has whole
//! millisecond resolution (a loopback ping reads 0). Instead the time is
//! measured with [`Instant`] around the blocking `IcmpSendEcho` call, which
//! has sub-millisecond resolution and includes only a few microseconds of
//! call overhead. A timeout, an ICMP error reply (unreachable, TTL expired)
//! or a failed send all count as lost (`None`).
//!
//! The only network use of this module is these echo requests, sent to hosts
//! the user listed or asked for. Nothing is downloaded.

use std::io;
use std::net::{Ipv4Addr, ToSocketAddrs};
use std::time::{Duration, Instant};

use p0und_core::netcfg::validate_host;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GetBestInterface, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho,
    GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, ICMP_ECHO_REPLY, IP_ADAPTER_ADDRESSES_LH, IP_SUCCESS,
};
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

/// Shortest allowed gap between two echo requests.
pub const MIN_INTERVAL_MS: u32 = 200;
/// Most echoes one [`ping`] call sends.
pub const MAX_COUNT: u32 = 1000;
/// How long to wait for each reply.
pub const TIMEOUT_MS: u32 = 1000;
/// Bytes of payload in each echo request.
pub const PAYLOAD_BYTES: usize = 32;

/// Something that can ping a host. The real one is [`IcmpPinger`]; tests
/// inject scripted fakes.
pub trait Pinger {
    /// Round-trip times in ms for `count` echoes, `None` for a lost one.
    fn ping(&self, host: &str, count: u32, interval_ms: u32) -> io::Result<Vec<Option<f64>>>;
}

/// [`Pinger`] over [`ping`].
#[derive(Debug, Clone, Copy, Default)]
pub struct IcmpPinger;

impl Pinger for IcmpPinger {
    fn ping(&self, host: &str, count: u32, interval_ms: u32) -> io::Result<Vec<Option<f64>>> {
        ping(host, count, interval_ms)
    }
}

/// An open ICMP handle; closed on drop.
struct IcmpHandle(HANDLE);

impl IcmpHandle {
    fn open() -> io::Result<IcmpHandle> {
        // SAFETY: no arguments; on success the handle is ours to close.
        unsafe { IcmpCreateFile() }
            .map(IcmpHandle)
            .map_err(|e| io::Error::other(format!("IcmpCreateFile failed: {e}")))
    }
}

impl Drop for IcmpHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from IcmpCreateFile and is closed once.
        let _ = unsafe { IcmpCloseHandle(self.0) };
    }
}

/// Resolve `host` once to its first IPv4 address.
fn resolve_v4(host: &str) -> io::Result<Ipv4Addr> {
    let addrs = (host, 0u16)
        .to_socket_addrs()
        .map_err(|e| io::Error::new(e.kind(), format!("cannot resolve {host}: {e}")))?;
    addrs
        .into_iter()
        .find_map(|a| match a {
            std::net::SocketAddr::V4(v4) => Some(*v4.ip()),
            std::net::SocketAddr::V6(_) => None,
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{host} has no IPv4 address"),
            )
        })
}

/// One echo; the round-trip time in ms, or `None` when lost.
fn echo_once(handle: &IcmpHandle, dest: Ipv4Addr, buf: &mut [u64]) -> Option<f64> {
    let payload = [0x61u8; PAYLOAD_BYTES];
    let t0 = Instant::now();
    // SAFETY: `payload` and `buf` are valid for the sizes passed; `buf` is
    // 8-byte aligned and larger than ICMP_ECHO_REPLY + payload + 8 (ICMP
    // error data) + an IO_STATUS_BLOCK, as IcmpSendEcho requires. The call is
    // synchronous, so the buffers outlive it.
    let replies = unsafe {
        IcmpSendEcho(
            handle.0,
            u32::from_ne_bytes(dest.octets()),
            payload.as_ptr().cast(),
            PAYLOAD_BYTES as u16,
            None,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(buf) as u32,
            TIMEOUT_MS,
        )
    };
    let elapsed = t0.elapsed();
    if replies == 0 {
        return None;
    }
    // SAFETY: at least one reply was written at the start of the aligned
    // buffer.
    let reply = unsafe { &*(buf.as_ptr().cast::<ICMP_ECHO_REPLY>()) };
    (reply.Status == IP_SUCCESS).then_some(elapsed.as_secs_f64() * 1000.0)
}

/// Ping `host` (a hostname or IPv4 literal) `count` times (clamped to
/// 1..=1000), one echo every `interval_ms` (clamped to at least 200 ms).
/// Returns one entry per echo: the round-trip time in ms, or `None` if lost.
/// Errors only when the host name is invalid or does not resolve to an IPv4
/// address, or the ICMP handle cannot be created.
pub fn ping(host: &str, count: u32, interval_ms: u32) -> io::Result<Vec<Option<f64>>> {
    validate_host(host).map_err(|m| io::Error::new(io::ErrorKind::InvalidInput, m))?;
    let count = count.clamp(1, MAX_COUNT);
    let interval = Duration::from_millis(u64::from(interval_ms.max(MIN_INTERVAL_MS)));
    let dest = resolve_v4(host)?;
    let handle = IcmpHandle::open()?;
    let mut buf = vec![0u64; 64]; // 512 bytes, 8-byte aligned
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let sent_at = Instant::now();
        out.push(echo_once(&handle, dest, &mut buf));
        if i + 1 < count {
            if let Some(rest) = interval.checked_sub(sent_at.elapsed()) {
                std::thread::sleep(rest);
            }
        }
    }
    Ok(out)
}

/// The IPv4 default gateway of the adapter Windows would use to reach
/// `1.1.1.1` (`GetBestInterface`), or `None` when there is none or it cannot
/// be determined. Nothing is sent to 1.1.1.1; this only consults the routing
/// table.
pub fn default_gateway() -> Option<String> {
    let probe = u32::from_ne_bytes([1, 1, 1, 1]);
    let mut if_index = 0u32;
    // SAFETY: `if_index` is a valid out pointer.
    if unsafe { GetBestInterface(probe, &mut if_index) } != 0 {
        return None;
    }

    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    for _ in 0..4 {
        // u64 elements keep the buffer 8-byte aligned for the structs.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let first = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: `first` points to `size` writable bytes; `size` is updated
        // with the needed length on overflow.
        let status = unsafe {
            GetAdaptersAddresses(u32::from(AF_INET.0), flags, None, Some(first), &mut size)
        };
        if status == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if status != 0 {
            return None;
        }
        // SAFETY: the call succeeded, so `first` heads a valid linked list
        // inside `buf`, which stays alive for the walk.
        return unsafe { gateway_of(first, if_index) };
    }
    None
}

/// Walk the adapter list for `if_index` and return its first IPv4 gateway.
///
/// # Safety
/// `first` must head a valid `IP_ADAPTER_ADDRESSES_LH` list that outlives
/// the call (as filled in by `GetAdaptersAddresses`).
unsafe fn gateway_of(first: *const IP_ADAPTER_ADDRESSES_LH, if_index: u32) -> Option<String> {
    let mut adapter = first;
    while !adapter.is_null() {
        // SAFETY: per the function contract.
        let a = unsafe { &*adapter };
        // SAFETY: IfIndex is the active member of this union on IPv4 lists.
        let index = unsafe { a.Anonymous1.Anonymous.IfIndex };
        if index == if_index {
            let mut gw = a.FirstGatewayAddress;
            while !gw.is_null() {
                // SAFETY: a non-null link in the list is valid.
                let g = unsafe { &*gw };
                let sa = g.Address.lpSockaddr;
                if !sa.is_null() && g.Address.iSockaddrLength as usize >= size_of::<SOCKADDR_IN>() {
                    // SAFETY: the socket address is at least a SOCKADDR_IN
                    // long; the family is read before interpreting it.
                    let v4 = unsafe { &*(sa.cast::<SOCKADDR_IN>()) };
                    if v4.sin_family == AF_INET {
                        // SAFETY: S_addr is the full 4-byte view of an IPv4
                        // address.
                        let raw = unsafe { v4.sin_addr.S_un.S_addr };
                        return Some(Ipv4Addr::from(raw.to_ne_bytes()).to_string());
                    }
                }
                gw = g.Next;
            }
        }
        adapter = a.Next;
    }
    None
}
