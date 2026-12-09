//! The panadapter's axis does not move when the transmitter is keyed.
//!
//! A zero-IF front end parks its receive LO away from the dial
//! (`IqSource::lo_offset_hz`), and a full-duplex radio keeps receiving through
//! an over — so the analyser holds received samples on the receive centre and
//! transmit samples on the transmit LO at the same time. The frame is labelled
//! with one centre, and the transmitted samples are shifted onto it
//! ([`sdrcrow_radio`]'s `TxDisplay`); this holds that down, because getting it
//! wrong is invisible in a code review and plainly visible on the air: the
//! operator's own trace was drawn a LO offset below the dial and the whole
//! received picture moved by that much on every key-down (Brown #776 — "the
//! 2T trace at about 143.69 MHz" on a 144.000 MHz dial, 310 kHz low at
//! 2.5 Msps with CTR on, where the LO sits half the quarter-span off).
//!
//! The carrier here is the *receiver's* view of a signal on the dial: what a
//! full-duplex radio hears while it transmits is exactly this, and it is the
//! trace the operator watches.

use std::time::Duration;

use sdrcrow_radio::{Complex32, EngineConfig, EngineHandles, IqSource, Result, start_engine};
use sdrcrow_types::{Command, DeviceCaps, Mode, SpectrumConfig, SpectrumFrame, Vfo};

const RATE: f64 = 2_500_000.0;
const DIAL: f64 = 144_000_000.0;
/// A quarter span, the same rule `lo_offset_for` applies to any zero-IF front
/// end streaming this fast.
const LO_OFFSET: f64 = RATE * 0.25;
/// How far the peak may be from the dial and still count as "on the dial":
/// one column of a 2048-column full-span frame is 1.2 kHz wide.
const TOLERANCE_HZ: f64 = 3_000.0;

/// A zero-IF, full-duplex front end with a carrier on the dial: the receive LO
/// is whatever the engine tuned it to, and the carrier is generated relative to
/// that, exactly as a real front end would deliver it.
struct ZeroIf {
    center: f64,
    phase: f64,
    /// Full scale of the carrier on the dial. Zero is a quiet receiver, which
    /// is what leaves the transmitter's own trace as the only thing to find.
    level: f32,
}

impl IqSource for ZeroIf {
    fn sample_rate(&self) -> f64 {
        RATE
    }
    fn center_hz(&self) -> f64 {
        self.center
    }
    fn lo_offset_hz(&self) -> f64 {
        LO_OFFSET
    }
    fn set_center_hz(&mut self, hz: f64) -> Result<()> {
        self.center = hz;
        Ok(())
    }
    fn read(&mut self, buf: &mut [Complex32]) -> Result<usize> {
        std::thread::sleep(Duration::from_millis(1));
        let n = buf.len().min(4096);
        let inc = std::f64::consts::TAU * (DIAL - self.center) / RATE;
        for b in buf[..n].iter_mut() {
            *b = Complex32::new(
                (f64::from(self.level) * self.phase.cos()) as f32,
                (f64::from(self.level) * self.phase.sin()) as f32,
            );
            self.phase += inc;
        }
        Ok(n)
    }
    fn describe(&self) -> String {
        "zero-IF, full-duplex test front end".into()
    }
    fn tx_begin(&mut self, _center_hz: f64, rate: f64) -> Result<f64> {
        Ok(rate)
    }
    fn tx_write(&mut self, _samples: &[Complex32]) -> Result<()> {
        Ok(())
    }
    fn tx_end(&mut self) -> Result<()> {
        Ok(())
    }
}

fn caps() -> DeviceCaps {
    DeviceCaps {
        driver: "test".into(),
        label: "test".into(),
        rx_channels: 1,
        tx_channels: 1,
        sample_rates: vec![RATE],
        freq_ranges_rx: vec![(0.0, 1_000_000_000.0)],
        freq_ranges_tx: vec![(0.0, 1_000_000_000.0)],
        full_duplex: true,
        ..DeviceCaps::default()
    }
}

/// A window wide enough that nothing clips, so the strongest column is the
/// strongest signal rather than the first one to hit the ceiling.
fn spectrum_cfg() -> SpectrumConfig {
    SpectrumConfig { db_floor: -140.0, db_ceil: 0.0, avg_tc: 0.05, ..SpectrumConfig::default() }
}

/// The strongest column of a frame, as a frequency.
fn peak_hz(f: &SpectrumFrame) -> f64 {
    let (idx, _) = f.bins.iter().enumerate().max_by_key(|(_, b)| **b).expect("no bins");
    // `make_frame` rotates the transform so column 0 is the *low* end of the
    // span (natural bin `n/2`, the top half comes first — see
    // `SpectrumAnalyzer::make_frame`).
    let lo = f.center_hz - f.span_hz / 2.0;
    lo + (idx as f64 + 0.5) / f.bins.len() as f64 * f.span_hz
}

/// Wait for the next frame and return where its strongest column is, with the
/// centre the frame was labelled with.
fn next_peak(h: &mut EngineHandles) -> (f64, f64) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        while h.event_rx.try_recv().is_ok() {}
        if h.spectrum_out.update() {
            let f = h.spectrum_out.output_buffer().clone();
            if f.bins.is_empty() {
                continue;
            }
            return (peak_hz(&f), f.center_hz);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("no spectrum frame arrived");
}

#[test]
fn the_received_trace_does_not_move_when_the_transmitter_is_keyed() {
    let src = ZeroIf { center: DIAL + LO_OFFSET, phase: 0.0, level: 0.5 };
    let cfg = EngineConfig { tx_bands_open: true, tx_ham_only: false, ..Default::default() };
    let mut h = start_engine(Box::new(src), caps(), cfg);
    let thread = h.thread.take();

    std::thread::sleep(Duration::from_millis(200));
    h.cmd_tx.send(Command::SetSpectrumCfg(spectrum_cfg())).unwrap();
    h.cmd_tx.send(Command::SetMode { rx: sdrcrow_types::RxId::Main, mode: Mode::Usb }).unwrap();
    h.cmd_tx.send(Command::SetVfo { vfo: Vfo::A, hz: DIAL }).unwrap();
    std::thread::sleep(Duration::from_millis(400));

    // Where the carrier sits before the over: on the dial, as it should be.
    let (rx_peak, _) = next_peak(&mut h);
    assert!(
        (rx_peak - DIAL).abs() <= TOLERANCE_HZ,
        "the carrier is on {:.6} MHz but is drawn at {:.6} MHz while receiving",
        DIAL / 1e6,
        rx_peak / 1e6
    );

    // Key up. The receive keeps running (full duplex), so the same carrier has
    // to stay exactly where it was — one frame axis, and the transmitter's own
    // samples moved onto it, not the other way round.
    h.cmd_tx.send(Command::SetTune(true)).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let (tx_peak, center) = next_peak(&mut h);

    h.cmd_tx.send(Command::SetTune(false)).unwrap();
    drop(h.cmd_tx);
    if let Some(t) = thread {
        let _ = t.join();
    }

    assert!(
        (tx_peak - DIAL).abs() <= TOLERANCE_HZ,
        "the carrier is on {:.6} MHz but is drawn at {:.6} MHz during the over \
         (frame centred {:.6} MHz): the receive side of the picture moved by the \
         LO offset when the transmitter was keyed",
        DIAL / 1e6,
        tx_peak / 1e6,
        center / 1e6
    );
}

/// The other half of the same rule: the transmitter's own samples are moved
/// *onto* the panadapter's axis, so with the receiver quiet the over's trace is
/// on the dial and not a LO offset above it.
#[test]
fn the_transmitter_trace_is_drawn_on_the_dial() {
    let src = ZeroIf { center: DIAL + LO_OFFSET, phase: 0.0, level: 0.0 };
    let cfg = EngineConfig { tx_bands_open: true, tx_ham_only: false, ..Default::default() };
    let mut h = start_engine(Box::new(src), caps(), cfg);
    let thread = h.thread.take();

    std::thread::sleep(Duration::from_millis(200));
    h.cmd_tx.send(Command::SetSpectrumCfg(spectrum_cfg())).unwrap();
    h.cmd_tx.send(Command::SetMode { rx: sdrcrow_types::RxId::Main, mode: Mode::Usb }).unwrap();
    h.cmd_tx.send(Command::SetVfo { vfo: Vfo::A, hz: DIAL }).unwrap();
    h.cmd_tx.send(Command::SetTuneDrive(0.5)).unwrap();
    std::thread::sleep(Duration::from_millis(300));

    h.cmd_tx.send(Command::SetTune(true)).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let (peak, center) = next_peak(&mut h);

    h.cmd_tx.send(Command::SetTune(false)).unwrap();
    drop(h.cmd_tx);
    if let Some(t) = thread {
        let _ = t.join();
    }

    assert!(
        (peak - DIAL).abs() <= TOLERANCE_HZ,
        "TUNE is on {:.6} MHz but its trace is drawn at {:.6} MHz (frame centred \
         {:.6} MHz): the transmit samples were not moved onto the frame's axis",
        DIAL / 1e6,
        peak / 1e6,
        center / 1e6
    );
}
