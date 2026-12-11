//! DPC and interrupt time sampling through PDH (Performance Data Helper).
//!
//! [`PdhSampler`] polls three counters of `\Processor Information(_Total)`:
//! `% DPC Time`, `% Interrupt Time` and `DPCs Queued/sec`. The counters are
//! added by their English names (`PdhAddEnglishCounterW`), so this works on
//! any Windows display language. `_Total` is an average over all logical
//! processors, so the percentages are at most 100.
//!
//! **Limits.** This is a coarse proxy. It tells you that deferred procedure
//! calls or interrupts took a large share of CPU time during the run; it
//! cannot name the driver responsible. If a number looks high, cross-check
//! manually with LatencyMon (the run sheets mention it), which attributes DPC
//! and ISR time to individual drivers.
//!
//! **Threading.** The PDH query is opened, polled and closed on one private
//! thread (the raw handle never crosses threads). The query is closed by a
//! guard on every path, including a failed start and a panic. [`stop`]
//! signals the thread over a channel, so it returns promptly instead of
//! waiting out the sampling interval.
//!
//! [`stop`]: PdhSampler::stop

use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use p0und_core::netstats::{summarize_sys_latency, SysLatencySeries, SysLatencySummary};
use windows::core::PCWSTR;
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterValue,
    PdhOpenQueryW, PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE,
    PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
};

/// Shortest and longest sampling interval; requests are clamped into this.
pub const MIN_INTERVAL_MS: u32 = 100;
pub const MAX_INTERVAL_MS: u32 = 10_000;

const DPC_TIME: &str = r"\Processor Information(_Total)\% DPC Time";
const INTERRUPT_TIME: &str = r"\Processor Information(_Total)\% Interrupt Time";
const DPCS_QUEUED: &str = r"\Processor Information(_Total)\DPCs Queued/sec";

fn pdh_error(what: &str, status: u32) -> io::Error {
    io::Error::other(format!("PDH {what} failed: status 0x{status:08X}"))
}

/// An open PDH query; closed on drop.
struct Query(PDH_HQUERY);

impl Query {
    fn open() -> io::Result<Query> {
        let mut h = PDH_HQUERY::default();
        // SAFETY: a null data source means the live system; `h` is a valid
        // out pointer.
        let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut h) };
        if status != 0 {
            return Err(pdh_error("PdhOpenQuery", status));
        }
        Ok(Query(h))
    }

    fn add(&self, path: &str) -> io::Result<PDH_HCOUNTER> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let mut c = PDH_HCOUNTER::default();
        // SAFETY: `wide` is NUL-terminated and outlives the call; the query
        // handle is open; `c` is a valid out pointer.
        let status = unsafe { PdhAddEnglishCounterW(self.0, PCWSTR(wide.as_ptr()), 0, &mut c) };
        if status != 0 {
            return Err(io::Error::other(format!(
                "PDH counter {path} could not be added: status 0x{status:08X}"
            )));
        }
        Ok(c)
    }

    fn collect(&self) -> u32 {
        // SAFETY: the query handle is open.
        unsafe { PdhCollectQueryData(self.0) }
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        // SAFETY: the handle came from PdhOpenQueryW and is closed exactly
        // once, here. Closing the query also releases its counters.
        unsafe { PdhCloseQuery(self.0) };
    }
}

/// The current value of a counter, or `None` when PDH has no valid sample.
fn read(counter: PDH_HCOUNTER) -> Option<f64> {
    let mut v = PDH_FMT_COUNTERVALUE::default();
    // SAFETY: `counter` belongs to a query that is still open (the caller
    // holds the `Query`); `v` is a valid out pointer.
    let status = unsafe { PdhGetFormattedCounterValue(counter, PDH_FMT_DOUBLE, None, &mut v) };
    if status != 0 || !(v.CStatus == PDH_CSTATUS_VALID_DATA || v.CStatus == PDH_CSTATUS_NEW_DATA) {
        return None;
    }
    // SAFETY: PDH_FMT_DOUBLE was requested and the status is valid.
    let x = unsafe { v.Anonymous.doubleValue };
    (x.is_finite() && x >= 0.0).then_some(x)
}

struct Counters {
    query: Query,
    dpc: PDH_HCOUNTER,
    interrupt: PDH_HCOUNTER,
    queued: PDH_HCOUNTER,
}

impl Counters {
    fn open() -> io::Result<Counters> {
        let query = Query::open()?;
        let dpc = query.add(DPC_TIME)?;
        let interrupt = query.add(INTERRUPT_TIME)?;
        let queued = query.add(DPCS_QUEUED)?;
        // Rate counters need two samples: this is the baseline.
        let status = query.collect();
        if status != 0 {
            return Err(pdh_error("PdhCollectQueryData", status));
        }
        Ok(Counters {
            query,
            dpc,
            interrupt,
            queued,
        })
    }

    fn sample_into(&self, series: &mut SysLatencySeries) {
        if self.query.collect() != 0 {
            return;
        }
        if let Some(x) = read(self.dpc) {
            series.dpc_time_pct.push(x);
        }
        if let Some(x) = read(self.interrupt) {
            series.interrupt_time_pct.push(x);
        }
        if let Some(x) = read(self.queued) {
            series.dpcs_queued_per_sec.push(x);
        }
    }
}

fn sampling_thread(
    interval: Duration,
    ready: Sender<io::Result<()>>,
    stop: Receiver<()>,
) -> SysLatencySeries {
    let mut series = SysLatencySeries::default();
    let counters = match Counters::open() {
        Ok(c) => {
            let _ = ready.send(Ok(()));
            c
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return series;
        }
    };
    // A message or a dropped sender both mean "stop"; only a timeout means
    // "take the next sample".
    while let Err(RecvTimeoutError::Timeout) = stop.recv_timeout(interval) {
        counters.sample_into(&mut series);
    }
    series
}

/// A running DPC/interrupt sampler. Dropping it without [`stop`] ends the
/// thread too (the stop channel disconnects) but discards the samples.
///
/// [`stop`]: PdhSampler::stop
pub struct PdhSampler {
    stop: Sender<()>,
    thread: JoinHandle<SysLatencySeries>,
}

impl PdhSampler {
    /// Start sampling every `interval_ms` (clamped to 100..=10000 ms). Fails
    /// when a counter is missing or PDH reports an error; the message carries
    /// the PDH status.
    pub fn start(interval_ms: u32) -> io::Result<PdhSampler> {
        let interval = Duration::from_millis(u64::from(
            interval_ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS),
        ));
        let (stop_tx, stop_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("p0und-pdh".to_string())
            .spawn(move || sampling_thread(interval, ready_tx, stop_rx))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(PdhSampler {
                stop: stop_tx,
                thread,
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                // The thread died before reporting (a panic).
                let _ = thread.join();
                Err(io::Error::other("the PDH sampling thread failed to start"))
            }
        }
    }

    /// Stop sampling and summarise. `None` when no valid DPC sample was
    /// collected (for example `stop` right after `start`).
    pub fn stop(self) -> Option<SysLatencySummary> {
        let _ = self.stop.send(());
        let series = self.thread.join().unwrap_or_default();
        summarize_sys_latency(&series)
    }
}
