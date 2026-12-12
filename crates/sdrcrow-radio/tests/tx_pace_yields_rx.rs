//! The transmitter keeps its block rate when the receiver cannot keep up.
//!
//! A full-duplex over reads the receiver between transmit blocks, and on
//! 2.5 Msps with a second receive channel and PureSignal those reads do not fit
//! in the 10 ms the transmitter allows. The loop used to run them anyway, so one
//! block went out per 11 ms and the Pluto was fed 2274 of 2500 ksps (Brown #776) —
//! heard as breaks, and seen as dark lines through the transmit trace in the
//! waterfall, because each row of the picture is fed from the block that went
//! out in it.
//!
//! So the reads give way to the block: [`rx_yields_to_tx`] stops them when the
//! next block is due. What this test pins is the consequence — the *block rate*
//! does not depend on how long a receive read takes. The two runs differ only in
//! that cost, so a loaded machine slows both and the comparison still holds.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use sdrcrow_radio::{Complex32, EngineConfig, IqSource, Result, start_engine};
use sdrcrow_types::{Command, DeviceCaps, Mode, RxId};

/// A transmit-capable stand-in whose receive read costs what it is told to.
struct Paced {
    rate: f64,
    /// Time one `read_available` spends, as a stand-in for decimation, the
    /// panadapter FFT and the audio chain on a real receiver.
    read_cost: Duration,
    blocks: Arc<AtomicUsize>,
}

impl IqSource for Paced {
    fn sample_rate(&self) -> f64 {
        self.rate
    }
    fn center_hz(&self) -> f64 {
        14_074_000.0
    }
    fn set_center_hz(&mut self, _hz: f64) -> Result<()> {
        Ok(())
    }
    /// Paced like hardware: the read blocks for as long as the samples take to
    /// arrive, which is what makes the engine's loop tick.
    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        let n = buf.len().min(4096);
        std::thread::sleep(Duration::from_secs_f64(n as f64 / self.rate));
        for b in buf.iter_mut().take(n) {
            *b = Complex32::new(0.0, 0.0);
        }
        Ok(n)
    }
    fn read_available(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        if !self.read_cost.is_zero() {
            std::thread::sleep(self.read_cost);
        }
        // A full buffer, so the loop keeps reading while there is anything to
        // read and the four rounds are really attempted: a short read would end
        // the tick after one, which is not the case this test is about.
        let n = buf.len();
        for b in buf.iter_mut().take(n) {
            *b = Complex32::new(0.0, 0.0);
        }
        Ok(n)
    }
    /// Four reads a tick is what a fast front end offers, and what makes an
    /// expensive read able to overrun the block period four times over.
    fn full_duplex_reads_per_tick(&self) -> usize {
        4
    }
    fn describe(&self) -> String {
        "paced receiver".into()
    }
    fn tx_begin(&mut self, _center_hz: f64, rate: f64) -> Result<f64> {
        Ok(rate)
    }
    fn tx_write(&mut self, _samples: &[Complex32]) -> Result<()> {
        self.blocks.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn tx_end(&mut self) -> Result<()> {
        Ok(())
    }
}

fn caps(rate: f64) -> DeviceCaps {
    DeviceCaps {
        driver: "paced".into(),
        label: "paced".into(),
        rx_channels: 1,
        tx_channels: 1,
        full_duplex: true,
        sample_rates: vec![rate],
        freq_ranges_rx: vec![(0.0, 1_000_000_000.0)],
        freq_ranges_tx: vec![(0.0, 1_000_000_000.0)],
        ..DeviceCaps::default()
    }
}

/// Blocks the transmitter got out in `over` while the over lasted.
fn block_rate(read_cost: Duration, over: Duration) -> (usize, Duration) {
    let rate = 768_000.0;
    let blocks = Arc::new(AtomicUsize::new(0));
    let src = Paced { rate, read_cost, blocks: Arc::clone(&blocks) };
    let cfg = EngineConfig { tx_bands_open: true, tx_ham_only: false, ..Default::default() };
    let mut h = start_engine(Box::new(src), caps(rate), cfg);
    let thread = h.thread.take();

    h.cmd_tx.send(Command::SetMode { rx: RxId::Main, mode: Mode::Usb }).unwrap();
    std::thread::sleep(Duration::from_millis(250));
    let before = blocks.load(Ordering::Relaxed);
    h.cmd_tx.send(Command::SetPtt(true)).unwrap();
    let start = Instant::now();
    std::thread::sleep(over);
    let counted = blocks.load(Ordering::Relaxed) - before;
    let took = start.elapsed();
    h.cmd_tx.send(Command::SetPtt(false)).unwrap();
    std::thread::sleep(Duration::from_millis(150));

    drop(h.cmd_tx);
    if let Some(t) = thread {
        let _ = t.join();
    }
    (counted, took)
}

/// 3 ms a read, four reads a tick: 12 ms of receive work in a 10 ms block
/// period. The block rate must not pay for it.
#[test]
fn a_slow_receiver_does_not_slow_the_transmitter() {
    let over = Duration::from_millis(1200);
    let (fast, fast_took) = block_rate(Duration::ZERO, over);
    let (slow, slow_took) = block_rate(Duration::from_millis(3), over);

    let fast_per_s = fast as f64 / fast_took.as_secs_f64();
    let slow_per_s = slow as f64 / slow_took.as_secs_f64();

    // The test is only worth anything if the cheap run really transmitted.
    assert!(fast_per_s > 60.0, "the cheap receiver only fed {fast_per_s:.0} blocks/s");
    assert!(
        slow_per_s >= fast_per_s * 0.92,
        "an expensive receive read cost the transmitter its rate: \
         {slow_per_s:.0} blocks/s against {fast_per_s:.0}"
    );
}
