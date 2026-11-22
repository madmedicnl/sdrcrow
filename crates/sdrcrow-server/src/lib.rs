//! Server mode: HTTP (static WASM client) + a WebSocket session per radio,
//! speaking `sdrcrow-proto`.
//!
//! One session per radio, and one client per session: `/ws` is the station's
//! first radio — all a single-radio station has, and all a client that knows
//! nothing of a roster ever asks for — while `/ws/<id>` names any of them.
//! `/radios` lists what is on offer.
//!
//! Lanes into the socket (per the project plan):
//! - control/state/memories/meters: reliable queue, never intentionally dropped
//! - spectrum: latest-wins watch channel (slow socket → lower fps, no lag)
//! - audio: small bounded queue, drops blocks when the socket can't keep up
//!
//! A pump thread bridges the engine's sync endpoints (crossbeam events,
//! triple-buffered spectrum, rtrb audio) into those async lanes and caches
//! the latest state/caps/memories so a new session can be greeted instantly.

mod aircraft;
mod auth;
mod broadcast_schedule;
mod history;
mod probe;
mod programs_state;
mod session;
mod session_cookie;
mod signin;
mod solar;
mod sonde_live;
mod sonde_online;

/// The parts of the live feed the committed probe
/// (`examples/sonde_live_probe.rs`) drives: the same code the station runs, so
/// what it prints is what the station's clients would be told.
#[doc(hidden)]
pub mod sonde_live_probe {
    pub use crate::sonde_live::Live;

    /// How many sondes the feed is holding, through a private accessor.
    pub fn held(live: &Live) -> usize {
        live.held_len()
    }
}
mod watchlist;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use sdrcrow_proto::solar::SolarServerMsg;
use sdrcrow_proto::{AudioCodec, ServerMsg};
use sdrcrow_types::{
    Command, DeviceCaps, DigiStatus, MemoryChannel, RadioEvent, RadioState, RdsData, SpectrumFrame,
};

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    /// A station with no radio has nothing to serve, and `/ws` would have
    /// nothing to answer with. The roster on disk always has at least one, so
    /// this is a caller bug rather than something an operator can configure.
    #[error("the server was given no radios to serve")]
    NoRadios,
}

/// How the server finds out who may connect.
///
/// A function rather than a value because it is called afresh for every
/// connection and every sign-in attempt: the credentials are a file on this
/// machine, and an operator who changes their password — by hand, or from the
/// settings dialog of a GUI running beside the server — expects that to hold
/// without restarting the server and dropping whoever is on it.
///
/// `None`, or a [`RemoteAccess`](sdrcrow_types::RemoteAccess) with both fields
/// empty, leaves the server open to anyone who can reach the port.
pub type AccessFn = Box<dyn Fn() -> sdrcrow_types::RemoteAccess + Send + Sync>;

pub use aircraft::{ENV_SWITCH as AIRCRAFT_ONLINE_ENV, forced_by as aircraft_online_forced_by};
pub use probe::ProbeFn;

/// How this station puts another radio in its roster: create the radio's
/// configuration scope, start an engine on it, and hand back the endpoints the
/// server serves it through.
///
/// A callback for the same reason as [`ProbeFn`] and `ReopenFn`: only the
/// binary knows how to build a backend, and the engine a new radio needs is
/// exactly the one the binary already builds for every radio in the roster at
/// startup. `None` leaves the station's roster fixed for the life of the
/// process, and clients are told so ([`ServerMsg::Radios`]'s `editable`) rather
/// than left pressing a button that does nothing.
///
/// The `name` is the operator's name for the radio, empty for one that will be
/// named after whatever interface it ends up configured as.
pub type AddRadioFn = Box<dyn Fn(&str) -> Result<RadioParams, String> + Send + Sync>;

/// How this station takes a radio out of its roster — the roster file only:
/// the engine stops by itself once the server has let go of its command
/// channel, and the radio's configuration stays on disk, because closing a
/// radio is not a request to destroy what it was set up as.
pub type RemoveRadioFn = Box<dyn Fn(u32) -> Result<(), String> + Send + Sync>;

/// How this station records the operator's name for one of its radios. Empty
/// puts it back on the interface-derived default.
pub type RenameRadioFn = Box<dyn Fn(u32, &str) -> Result<(), String> + Send + Sync>;

/// Where this station keeps its radios' power switches — its roster file, which
/// is the host's, not the server's.
///
/// One callback for both directions: `None` asks where the switch stands,
/// `Some(on)` throws it, and either way what comes back is the position it is
/// now in. A switch a client could throw but not read — or read but not throw —
/// would be half a switch, and the client would have to guess the other half.
///
/// `None` for the whole hook leaves the station's radios as they were started
/// and clients are told so ([`sdrcrow_proto::RadioInfo::enabled`] is then
/// `None`), rather than left pressing a button that does nothing.
pub type RadioPowerFn = Box<dyn Fn(u32, Option<bool>) -> Result<bool, String> + Send + Sync>;

/// One radio's engine endpoints. A station hands the server one of these per
/// radio in its roster, and each gets an address of its own on the socket —
/// see [`ServerParams::radios`].
pub struct RadioParams {
    /// This radio's id in the station roster (`radios.json`), which is also
    /// what addresses it on the wire: `/ws/<id>`. The roster id rather than a
    /// position in the list, so that deleting one radio cannot renumber the
    /// others under whatever a client bookmarked.
    pub id: u32,
    /// The operator's name for it. Often empty — the roster leaves it so the
    /// GUI can name the tab after whatever interface the radio turns out to
    /// have — in which case the listing falls back to what the front end calls
    /// itself.
    pub name: String,
    pub cmd_tx: crossbeam_channel::Sender<Command>,
    pub event_rx: crossbeam_channel::Receiver<RadioEvent>,
    pub spectrum_out: triple_buffer::Output<SpectrumFrame>,
    pub wide_spectrum_out: triple_buffer::Output<SpectrumFrame>,
    /// The zoom window's own waterfall (`Command::SetZoomView`). A lane of its
    /// own beside `spectrum_out`, not a replacement for it: empty until a client
    /// opens the window.
    pub zoom_spectrum_out: triple_buffer::Output<SpectrumFrame>,
    /// Interleaved stereo 48 kHz demod audio from the engine.
    pub audio_rx: rtrb::Consumer<f32>,
    /// Mono 48 kHz mic samples into the engine.
    pub mic_tx: rtrb::Producer<f32>,
}

pub struct ServerParams {
    /// Every radio this station serves, in roster order. The first one is what
    /// `/ws` reaches — the whole of what a single-radio station ever offered,
    /// and what every client that knows nothing of a roster still gets — and
    /// each radio is also addressable in its own right at `/ws/<id>`.
    pub radios: Vec<RadioParams>,
    pub bind: String,
    pub port: u16,
    /// Directory with the built web client; `None` uses embedded assets
    /// (feature `embed-web`) or a plain info page.
    pub web_root: Option<PathBuf>,
    /// Who may connect. `None` leaves the server open — see [`AccessFn`].
    pub access: Option<AccessFn>,
    /// How this machine answers a remote client's device questions — what is on
    /// its USB bus, which serial ports it has, whether an address answers from
    /// here. `None` refuses them all, and the client greys out the controls
    /// that ask rather than showing an empty list as if there were no radios.
    ///
    /// Supplied by the caller because only the binary knows how to reach each
    /// backend; see [`ProbeFn`].
    pub probe: Option<ProbeFn>,
    /// How a client adds a radio to this station, and how one is taken out
    /// again or renamed. All three `None` — the default for anything that just
    /// wants to serve the radios it was given — leaves the roster fixed, and
    /// the client shows no controls for it.
    ///
    /// Wired together rather than one at a time: a client that could add a
    /// radio but never remove one would be a trap, and the operator would have
    /// to go to the station to undo a mistake made from away.
    pub add_radio: Option<AddRadioFn>,
    pub remove_radio: Option<RemoveRadioFn>,
    pub rename_radio: Option<RenameRadioFn>,
    /// How a client switches one of this station's radios off and on again —
    /// the switch the station's own tab strip carries. `None` leaves it off
    /// every client's, which for a headless station means nobody has one at
    /// all. See [`RadioPowerFn`].
    pub radio_power: Option<RadioPowerFn>,
    /// Whether this station answers `/aircraft-info` — the AIRCRAFT window's
    /// online type, operator, route and photo credit, got from adsbdb and
    /// Planespotters on the clients' behalf. `None` is the default: on, with the
    /// operator's "En ligne" switch in the AIRCRAFT window able to turn it off
    /// and the choice kept across restarts. `Some(true)` / `Some(false)` hold it
    /// on / off whatever the window says (see [`aircraft_online_forced_by`]).
    pub aircraft_online: Option<bool>,
}

/// How many receive-audio packets (20 ms each) the audio lane holds before the
/// pump starts dropping the newest.
///
/// 8 was 160 ms: one large spectrum frame still being written to a slow link
/// was enough to overflow it, and every packet dropped there is a hole in the
/// audio that a digital-mode decoder cannot get back. 16 is 320 ms -- more than
/// the client's own playout ceiling covers (it plays only the newest 250 ms of
/// a backlog, see `fresh_tail` in `sdrcrow-ui`), so a longer stall is shed by
/// the client rather than heard as old audio.
pub(crate) const AUDIO_LANE_DEPTH: usize = 16;

pub(crate) struct SessionTx {
    pub reliable: mpsc::Sender<ServerMsg>,
    pub audio: mpsc::Sender<ServerMsg>,
    pub rx_codec: AudioCodec,
}

#[derive(Default, Clone)]
pub(crate) struct Latest {
    pub caps: DeviceCaps,
    pub state: RadioState,
    pub memories: Vec<MemoryChannel>,
    /// The memory folders, cached and replayed on connect for the same reason
    /// as `memories`.
    pub mem_folders: Vec<sdrcrow_types::MemoryFolder>,
    /// The scanner's settings, announced at startup and on every change, and
    /// replayed on connect for the same reason as `memories`: a client that
    /// attaches later would otherwise open the scanner window on defaults it
    /// would then write back over the operator's.
    pub scanner: sdrcrow_types::ScannerConfig,
    /// The engine announces the operator config (callsign, grid, templates)
    /// exactly once, at startup, so the settings editors are populated before
    /// any digital mode is selected. In server mode that happens long before
    /// anybody connects, so it has to be kept and replayed on connect — without
    /// it a client's callsign and grid stay empty *and disabled*, because the
    /// editors deliberately refuse to write until they have been seeded.
    pub digi: Option<DigiStatus>,
    /// The voice keyer's slot list, announced once at startup for the same
    /// reason as `digi` and replayed on connect so the keyer window opens
    /// populated instead of showing ten empty slots.
    pub voice: Option<sdrcrow_types::VoiceStatus>,
    /// The transmit-image presets, announced once at startup for the same
    /// reason as `digi` and `voice` and replayed on connect. Without it a
    /// browser tab opens on five empty slots beside a console showing five full
    /// ones, and nothing will announce them again.
    pub images: Option<sdrcrow_types::ImagePresets>,
    /// The standing operator notice, if any. Replayed on connect because it is
    /// a *condition*, not an event: a client that attaches while the radio is
    /// reconnecting has to be told so, and it would otherwise wait for a notice
    /// that was already sent to somebody else.
    pub notice: Option<String>,
    /// What the station is set up to do — the network cockpit, the two built-in
    /// servers, the WSJT-X broadcast and the satellite additions. Announced at
    /// startup and on every change, for the same reason as `digi`, and the only
    /// way a client on another machine can learn any of it: these are files in
    /// *this* machine's config directory.
    pub station: Option<Box<sdrcrow_types::StationConfig>>,
    /// What each TLE subscription's cached listing holds, alongside the config
    /// it annotates.
    pub tle_subs: Vec<sdrcrow_types::TleSubStatus>,
    /// The satellite lock's latest status. Replayed on connect because a lock
    /// is a *condition*: a client attaching mid-pass has to see it now, not at
    /// the next half-second tick — and above all must not offer to start a
    /// lock that is already running.
    pub sat_track: Option<Box<sdrcrow_types::SatTrackStatus>>,
    /// Which radio interface this machine has open and how its backends are
    /// configured — `radio.json`. Announced by the engine at startup and after
    /// every change, and replayed on connect for `station`'s reason: it is a
    /// file here, so a client elsewhere has no copy, and the settings panel it
    /// feeds would otherwise open on defaults and write them back.
    pub radio: Option<Box<sdrcrow_types::RadioConfig>>,
    /// The external T/R switch's health. Replayed on connect for `sat_track`'s
    /// reason and one more: it is the only thing that tells a remote operator
    /// whether the relay standing between a kilowatt and their receiver is
    /// answering, and "nothing has changed since you attached" must not read as
    /// "nothing is wrong".
    pub relay: Option<Box<sdrcrow_types::RelayStatus>>,
    /// What the RDS decoder has made of the station currently tuned. Replayed on
    /// connect for the same reason as `digi` and `voice`: which station is being
    /// listened to is a standing condition, and a client that attaches after the
    /// dial stopped moving would otherwise show nothing until the radio text next
    /// changed — which on some stations is never.
    pub rds: Option<sdrcrow_types::RdsData>,
    /// Every ISM device heard so far, and where the decoder is listening.
    ///
    /// Replayed on connect because both are *conditions*, and slow ones: a
    /// weather sensor speaks every 48 seconds and a meter every few minutes, so a
    /// client that attaches without the table would sit in front of an empty
    /// panel for a minute before the first row appeared — and would have no way
    /// to tell that from a decoder that is not running.
    pub ism_reports: Vec<sdrcrow_types::IsmReport>,
    pub ism_status: Option<sdrcrow_types::IsmStatus>,
    /// The aircraft the ADS-B decoder is tracking. Replayed on connect for the
    /// same reason the ISM table is: a target that has been overhead for five
    /// minutes is a standing condition, and a client that attaches without it
    /// would show an empty radar in front of a working decoder.
    pub adsb_status: Option<Box<sdrcrow_types::AdsbStatus>>,
    /// What the VDL2 decoder has heard. Replayed on connect for the same reason
    /// the aircraft table is: an hour of messages and a list of who is out there
    /// are standing conditions, and a client that attaches without them would
    /// show an empty panel in front of a working decoder.
    pub vdl2_status: Option<Box<sdrcrow_types::Vdl2Status>>,
    /// What the AIS decoder has heard. Replayed on connect for the same reason
    /// the aircraft table is, and rather more so: a ship at anchor reports once
    /// every three minutes, so a client that attached without the table would
    /// show an empty sea for minutes in front of a working decoder.
    pub ais_status: Option<Box<sdrcrow_types::AisStatus>>,
    /// The VOR read-out. Replayed on connect: a beacon's lock and ident are a
    /// standing condition, and a client that attached without them would show
    /// the puce empty in front of a working lane for up to half a second, or
    /// for ever when the lane only speaks on a change.
    pub vor_status: Option<Box<sdrcrow_types::VorStatus>>,
    /// The QO-100 tracker, the HFDL log and the radiosonde tracks: standing
    /// conditions like the VOR read-out, replayed on connect so a client that
    /// attached late is not blank until the decoder next speaks.
    pub qo100_status: Option<sdrcrow_types::Qo100Status>,
    pub hfdl_status: Option<sdrcrow_types::HfdlStatus>,
    pub sonde_status: Option<Box<sdrcrow_types::SondeStatus>>,
    /// The Meshtastic receiver's nodes and packet log: a whole snapshot, kept
    /// and replayed on connect like the sonde tracks.
    pub meshtastic_status: Option<Box<sdrcrow_types::MeshtasticStatus>>,
    /// The desk microphone and the pedal (issue #636): whether each is open and
    /// what the station can offer to choose from. Replayed on connect, so a
    /// settings dialog opened mid-session lists the devices at once.
    pub ptt_inputs: Option<Box<sdrcrow_types::PttInputsStatus>>,
    /// What the DRM decoder has made of the broadcast currently tuned. Replayed
    /// on connect for the same reason as `rds`: a station's label and the
    /// transmission's parameters are standing conditions, and a client that
    /// attaches after the decoder locked would otherwise show an empty panel
    /// in front of a perfectly good decode.
    pub drm: Option<sdrcrow_types::DrmStatus>,
    /// What the HD Radio decoder has made of the broadcast currently tuned.
    /// Replayed on connect for the same reason as `drm`, its neighbour in the
    /// same position: sync and multiplex facts are standing conditions, not
    /// events.
    pub hd: Option<sdrcrow_types::HdRadioStatus>,
    /// The station's saved profile names, announced at engine start and after
    /// every change, and replayed on connect for the same reason as
    /// `memories`: a client that attaches later would otherwise offer nothing.
    pub profiles: Vec<String>,
}

/// Everything the routes are served out of: the station's radios and the
/// things that belong to the station rather than to any one of them — the
/// solar feed on `/solar-ws`, the sign-in gate, the probe worker, and how the
/// roster itself is edited.
pub(crate) struct Station {
    /// In roster order; the first is what `/ws` reaches.
    ///
    /// Behind a lock because the roster is no longer fixed for the life of the
    /// process: a client may add a radio to the station and take one away
    /// again ([`Station::add_radio`]). Held only long enough to clone what is
    /// wanted out of it — never across an await, and never while an engine is
    /// being started.
    radios: std::sync::RwLock<Vec<Arc<Shared>>>,
    pub solar: Arc<solar::SolarHub>,
    pub auth: Arc<auth::AuthGate>,
    /// The relay behind `/aircraft-info`, switched on or off for the life of the process.
    pub aircraft: Arc<aircraft::AircraftHub>,
    /// The relay behind `/sonde-online`: SondeHub's list, asked once for all clients.
    pub(crate) sonde: Arc<sonde_online::SondeRelay>,
    /// **SondeHub's live feed** (`sonde_live.rs`): one MQTT-over-websocket
    /// subscription, kept while a client is looking, that `/sonde-online` is
    /// answered from. Replaces the per-minute API question SondeHub asked us to
    /// stop making (issue #745).
    pub(crate) sonde_live: Arc<sonde_live::Live>,
    /// What the station remembers of each aircraft for a day, fed by every
    /// radio and served on `/aircraft-history`. Off unless the operator
    /// switched it on.
    pub history: Arc<history::HistoryHub>,
    /// The aircraft the operator asked to be told about, served on
    /// `/aircraft-watch`. The same from every screen that connects.
    pub watch: Arc<watchlist::WatchHub>,
    /// `/programs-state`: the PROGRAMS window as the station keeps it.
    pub programs: Arc<programs_state::ProgramsHub>,
    /// The one probe worker, kept here so a radio added later shares it rather
    /// than starting a second thread that would scan the same bus.
    probes: Arc<probe::ProbeHub>,
    add: Option<AddRadioFn>,
    remove: Option<RemoveRadioFn>,
    rename: Option<RenameRadioFn>,
    power: Option<RadioPowerFn>,
    /// One roster edit at a time, across every client on the station. The
    /// callbacks below read `radios.json`, change it and write it back, so two
    /// sessions adding a radio at the same moment would each hand out the id
    /// the other was about to use — and the second write would drop the first
    /// radio out of the file it had just been put in. A session takes its edits
    /// one at a time by itself (it awaits each one); this is what makes two
    /// sessions do the same.
    edit: Mutex<()>,
}

impl Station {
    /// The radio a client asked for by id, or `None` — which the route turns
    /// into a 404 rather than quietly handing over a different radio.
    pub(crate) fn radio(&self, id: u32) -> Option<Arc<Shared>> {
        self.radios.read().unwrap().iter().find(|r| r.id == id).cloned()
    }

    /// The station's first radio: what `/ws` means, and the one radio a client
    /// that knows nothing of a roster ever asks for. Always there — a station
    /// with none is refused at startup ([`ServerError::NoRadios`]) and the
    /// first radio is the one removal will not take.
    pub(crate) fn first(&self) -> Arc<Shared> {
        self.radios.read().unwrap()[0].clone()
    }

    /// Every radio, cloned out of the lock so callers can hold them across an
    /// await without holding the roster.
    pub(crate) fn list(&self) -> Vec<Arc<Shared>> {
        self.radios.read().unwrap().clone()
    }

    /// Whether this station takes roster edits from a client. False leaves the
    /// controls off at the far end rather than offering buttons that would be
    /// quietly ignored — see [`AddRadioFn`].
    pub(crate) fn editable(&self) -> bool {
        self.add.is_some() && self.remove.is_some()
    }

    /// The roster as a client sees it.
    pub(crate) fn roster(&self) -> Vec<sdrcrow_proto::RadioInfo> {
        self.radios
            .read()
            .unwrap()
            .iter()
            .map(|r| sdrcrow_proto::RadioInfo {
                id: r.id,
                name: r.display_name(),
                named: !r.name.lock().unwrap().trim().is_empty(),
                // Read through the hook on every announcement rather than
                // cached here: the switch lives in the host's roster file, and
                // that file is the one thing both this and the factory that
                // opens the interface agree on. A radio the host cannot answer
                // for gets no switch on any client, which is the same answer as
                // a station that wired none.
                enabled: self.power.as_ref().and_then(|p| p(r.id, None).ok()),
            })
            .collect()
    }

    /// Tell one radio's client what the station now has. Also how a client is
    /// told that *its own* radio has gone: the roster it gets simply does not
    /// list `me` any more.
    pub(crate) fn tell_roster(&self, r: &Shared, list: &[sdrcrow_proto::RadioInfo]) {
        if let Some(s) = r.session.lock().unwrap().as_ref() {
            let _ = s.reliable.try_send(ServerMsg::Radios {
                me: r.id,
                radios: list.to_vec(),
                editable: self.editable(),
            });
        }
    }

    /// Tell every client what the station now has. Sent to all of them, not
    /// just to whoever asked: two operators on one station both have a tab
    /// strip, and only one of them pressed the button.
    pub(crate) fn announce_roster(&self) {
        let list = self.roster();
        for r in self.list() {
            self.tell_roster(&r, &list);
        }
    }

    /// Put another radio in the roster and serve it: the host creates its
    /// configuration scope and starts its engine ([`AddRadioFn`]), and it is
    /// on the air at `/ws/<id>` by the time this returns.
    ///
    /// Blocking — it starts an engine — so callers run it off the socket task.
    pub(crate) fn add_radio(self: &Arc<Self>, name: &str) -> Result<u32, String> {
        let Some(add) = self.add.as_ref() else {
            return Err("this station's radios cannot be changed from here".into());
        };
        let _edit = self.edit.lock().unwrap_or_else(|e| e.into_inner());
        let params = add(name)?;
        let id = params.id;
        if self.radio(id).is_some() {
            // A roster that hands out an id twice — hand-edited, or two
            // stations sharing a config directory. Refusing here drops the
            // engine the host just started with `params`, which stops by
            // itself once its command channel goes; serving it would put two
            // radios on one address instead.
            return Err(format!("this station already has a radio {id}"));
        }
        // Never primary: the station's network services belong to the radio
        // that was here first, and a radio added at runtime must not take them
        // over from a radio that is already running them.
        let shared = self.attach(params, false);
        self.radios.write().unwrap().push(shared);
        self.announce_roster();
        info!(radio = id, "radio added to the roster on /ws/{id}");
        Ok(id)
    }

    /// Take a radio out of the roster. Its configuration stays on disk: this
    /// is closing a radio, not destroying what it was set up as.
    ///
    /// The station's first radio is refused — it holds the shared network
    /// services and the legacy configuration, and `/ws` has to keep meaning
    /// something.
    pub(crate) fn remove_radio(&self, id: u32) -> Result<(), String> {
        let Some(remove) = self.remove.as_ref() else {
            return Err("this station's radios cannot be changed from here".into());
        };
        let _edit = self.edit.lock().unwrap_or_else(|e| e.into_inner());
        let gone = {
            let mut radios = self.radios.write().unwrap();
            if radios.first().is_some_and(|r| r.id == id) {
                return Err("the station's first radio cannot be closed".into());
            }
            let Some(i) = radios.iter().position(|r| r.id == id) else {
                return Err(format!("this station has no radio {id}"));
            };
            radios.remove(i)
        };
        // The one whose radio has gone hears first, and hears it while its
        // socket is still open: the roster it gets no longer lists `me`, which
        // is how its tab knows to close itself instead of trying to dial an
        // address that is now a 404. Dropping the session then closes that
        // socket — the queued message goes out ahead of the close, because a
        // dropped sender leaves what it has already queued to be drained.
        let list = self.roster();
        self.tell_roster(&gone, &list);
        *gone.session.lock().unwrap() = None;
        for r in self.list() {
            self.tell_roster(&r, &list);
        }
        // Stop the pump, which is what lets the engine stop: the engine runs
        // until its last command sender drops, that sender lives in `gone`, and
        // the pump holds a reference to `gone` of its own. So the pump goes
        // first, dropping its reference on the way out; the session's reference
        // has just been dropped with the session above, and ours goes at the
        // end of this function. The engine then finds its command channel
        // disconnected, stands down and releases the device.
        gone.stop.store(true, Ordering::Relaxed);
        // The roster file, on the host.
        remove(id)?;
        info!(radio = id, "radio removed from the roster");
        Ok(())
    }

    /// Record the operator's name for one of the station's radios.
    pub(crate) fn rename_radio(&self, id: u32, name: &str) -> Result<(), String> {
        let Some(rename) = self.rename.as_ref() else {
            return Err("this station's radios cannot be changed from here".into());
        };
        let _edit = self.edit.lock().unwrap_or_else(|e| e.into_inner());
        let Some(radio) = self.radio(id) else {
            return Err(format!("this station has no radio {id}"));
        };
        rename(id, name)?;
        *radio.name.lock().unwrap() = name.to_string();
        self.announce_roster();
        Ok(())
    }

    /// Switch one of the station's radios on or off: the host's roster records
    /// it, and the radio's engine rebuilds its front end from that roster — so
    /// switching off is a device let go, and switching on is one claimed again.
    ///
    /// The engine, its configuration scope and its address all stay: this is a
    /// radio put down, not one closed ([`Station::remove_radio`]), and the
    /// session looking at it stays connected to watch it come back.
    pub(crate) fn set_radio_power(&self, id: u32, on: bool) -> Result<(), String> {
        let Some(power) = self.power.as_ref() else {
            return Err("this station's radios cannot be switched from here".into());
        };
        let _edit = self.edit.lock().unwrap_or_else(|e| e.into_inner());
        let Some(radio) = self.radio(id) else {
            return Err(format!("this station has no radio {id}"));
        };
        power(id, Some(on))?;
        // The roster is what the interface factory reads, so the engine is
        // simply asked to run it again. Sent after the write and before the
        // announcement, so nobody is told the switch moved until the radio it
        // belongs to has been told the same.
        let _ = radio.cmd_tx.send(Command::ReopenSource);
        self.announce_roster();
        info!(radio = id, "radio switched {}", if on { "on" } else { "off" });
        Ok(())
    }

    /// Build one radio's shared state and start its pump thread. The whole of
    /// what serving a radio takes, so that a radio added at runtime is set up
    /// by exactly the same code as one the station started with.
    fn attach(self: &Arc<Self>, r: RadioParams, primary: bool) -> Arc<Shared> {
        let (spectrum_watch, spectrum_rx) = watch::channel(None);
        let (wide_watch, wide_spectrum_rx) = watch::channel(None);
        let (zoom_watch, zoom_spectrum_rx) = watch::channel(None);
        let shared = Arc::new(Shared {
            id: r.id,
            name: Mutex::new(r.name),
            primary,
            cmd_tx: r.cmd_tx,
            latest: Mutex::new(Latest::default()),
            session: Mutex::new(None),
            busy: AtomicBool::new(false),
            mic_tx: Mutex::new(r.mic_tx),
            spectrum_rx,
            wide_spectrum_rx,
            zoom_spectrum_rx,
            solar: self.solar.clone(),
            history: self.history.clone(),
            auth: self.auth.clone(),
            probes: self.probes.clone(),
            station: Arc::downgrade(self),
            stop: AtomicBool::new(false),
        });
        let pumped = shared.clone();
        // Radio 0 keeps the historical thread name, as the engine's own does:
        // it is what profiling notes and thread filters key on.
        let name = match r.id {
            0 => "sdrcrow-pump".to_string(),
            id => format!("sdrcrow-pump{id}"),
        };
        std::thread::Builder::new()
            .name(name)
            .spawn(move || {
                pump(
                    pumped,
                    r.event_rx,
                    r.spectrum_out,
                    r.wide_spectrum_out,
                    r.zoom_spectrum_out,
                    r.audio_rx,
                    spectrum_watch,
                    wide_watch,
                    zoom_watch,
                )
            })
            .expect("spawn pump thread");
        shared
    }
}

pub(crate) struct Shared {
    /// This radio's roster id, as it is addressed on the wire.
    pub id: u32,
    /// The operator's name for it, empty when they never gave one. Behind a
    /// lock because it can be changed from a client now
    /// ([`Station::rename_radio`]) — the roster file on the host is where it
    /// really lives, and this is the copy the listing is drawn from.
    pub name: Mutex<String>,
    /// The station's first radio, which is the one that relays the
    /// station-wide facts — the operating status on the solar arc, the
    /// satellite subscriptions — to the viewers on `/solar-ws`. Every radio
    /// contributes its *observations* (decodes, spots) to that feed; only this
    /// one says what the station is doing, because two radios both announcing
    /// it would take turns overwriting each other.
    pub primary: bool,
    /// The station's memory of the aircraft its decoders hear: every radio
    /// reports into the same one.
    pub history: Arc<history::HistoryHub>,
    pub cmd_tx: crossbeam_channel::Sender<Command>,
    pub latest: Mutex<Latest>,
    pub session: Mutex<Option<SessionTx>>,
    pub busy: AtomicBool,
    pub mic_tx: Mutex<rtrb::Producer<f32>>,
    pub spectrum_rx: watch::Receiver<Option<SpectrumFrame>>,
    pub wide_spectrum_rx: watch::Receiver<Option<SpectrumFrame>>,
    /// The zoom window's frames — its own span and resolution, latest wins.
    pub zoom_spectrum_rx: watch::Receiver<Option<SpectrumFrame>>,
    /// The solar-system viewers on `/solar-ws`. Independent of `busy`: they
    /// control nothing, so any number may watch alongside the one control
    /// client. See [`solar`].
    ///
    /// One feed for the station, held by every radio: it is a picture of the
    /// sky over this site, and a second radio does not put the station under a
    /// second sun.
    pub solar: Arc<solar::SolarHub>,
    /// The sign-in gate every endpoint passes through — shared, so the
    /// one-attempt-at-a-time rule and the lockout after a wrong password apply
    /// across the whole server rather than per socket, and so that a station
    /// with several radios cannot be attacked one radio at a time. See
    /// [`auth`].
    pub auth: Arc<auth::AuthGate>,
    /// The thread that answers device questions, shared by every radio: a bus
    /// scan is about this machine, and running one per radio at once is
    /// exactly what [`probe`] exists to prevent.
    pub probes: Arc<probe::ProbeHub>,
    /// The station this radio belongs to, so the pump can have the roster
    /// announced again when what this radio is *called* changes — see
    /// [`Shared::display_name`]. Weak because the station owns the radio: an
    /// `Arc` here would be a cycle, and neither would ever be dropped.
    pub station: std::sync::Weak<Station>,
    /// Set when this radio has been taken out of the roster, to stop its pump
    /// thread ([`Station::remove_radio`]).
    ///
    /// Needed because the pump holds an `Arc<Shared>` of its own, and this
    /// struct holds the engine's command sender: the engine stops when the last
    /// sender drops, and the pump stops when the engine does, so a pump that
    /// waited for the engine would be waiting for itself — and the device would
    /// stay claimed for the life of the process.
    pub stop: AtomicBool,
}

impl Shared {
    /// What to call this radio to somebody who cannot see the shack: the name
    /// the operator gave it, failing that whatever its interface calls itself
    /// — which is what the tab strip here falls back to as well — and failing
    /// both, its number, because a client still has to be able to point at it.
    pub(crate) fn display_name(&self) -> String {
        let name = self.name.lock().unwrap().clone();
        if !name.trim().is_empty() {
            return name;
        }
        let label = self.latest.lock().unwrap().caps.label.clone();
        if !label.trim().is_empty() {
            return label;
        }
        format!("Radio {}", self.id + 1)
    }
}

/// Build a tokio runtime and serve until the process exits.
pub fn run_blocking(params: ServerParams) -> Result<(), ServerError> {
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(serve(params))
}

pub async fn serve(params: ServerParams) -> Result<(), ServerError> {
    if params.radios.is_empty() {
        return Err(ServerError::NoRadios);
    }
    let station = Arc::new(Station {
        radios: std::sync::RwLock::new(Vec::new()),
        solar: Arc::new(solar::SolarHub::default()),
        auth: Arc::new(auth::AuthGate::new(params.access)),
        aircraft: Arc::new(aircraft::AircraftHub::start(params.aircraft_online)),
        sonde: Arc::new(sonde_online::SondeRelay::default()),
        sonde_live: Arc::new(sonde_live::Live::default()),
        history: Arc::new(history::HistoryHub::start()),
        watch: Arc::new(watchlist::WatchHub::start()),
        programs: Arc::new(programs_state::ProgramsHub::start()),
        probes: Arc::new(probe::ProbeHub::start(params.probe)),
        add: params.add_radio,
        remove: params.remove_radio,
        rename: params.rename_radio,
        power: params.radio_power,
        edit: Mutex::new(()),
    });

    // The roster the station started with, through the same path a radio added
    // later takes.
    for (i, r) in params.radios.into_iter().enumerate() {
        let shared = station.attach(r, i == 0);
        station.radios.write().unwrap().push(shared);
    }

    // Worth saying out loud either way. This port hands out a transmitter, and
    // an operator who forwarded it through a router without noticing that it
    // asks for nothing should find that out from the log rather than from a
    // complaint about what went out on their callsign.
    match station.auth.required() {
        Some(a) if a.username.is_empty() => info!("remote clients must give the password"),
        Some(a) => info!("remote clients must sign in as {:?}", a.username),
        None => warn!(
            "no remote-access credentials configured — anyone who can reach this port can \
             operate the radio; set [remote_access] in config.toml, or Settings → General"
        ),
    }
    // Which radio is where, because the addresses are the only way a client
    // reaches the second one and nothing else on this machine will say.
    let radios = station.list();
    if radios.len() > 1 {
        for (i, r) in radios.iter().enumerate() {
            let path =
                if i == 0 { format!("/ws (also /ws/{})", r.id) } else { format!("/ws/{}", r.id) };
            match r.name.lock().unwrap().as_str() {
                "" => info!("radio {} on {path}", r.id),
                name => info!("radio {} ({name}) on {path}", r.id),
            }
        }
    }

    let mut app = Router::new()
        .route("/ws", get(session::ws_route))
        .route("/ws/{id}", get(session::ws_route_for))
        .route("/radios", get(radios_route))
        .route("/solar-ws", get(solar::ws_route))
        .route("/sonde-online", get(sonde_online::route))
        .route("/sonde-track", get(sonde_online::track_route))
        .route("/aircraft-info/{icao}", get(aircraft::info_route))
        .route("/aircraft-photo", axum::routing::delete(aircraft::photo_release))
        .route(
            "/aircraft-photo/{icao}",
            get(aircraft::photo_route).delete(aircraft::photo_release_one),
        )
        .route(
            "/airport-photo",
            get(aircraft::airport_photo_route).delete(aircraft::airport_photo_release),
        )
        .route("/airport-weather", get(aircraft::weather_route))
        .route("/aircraft-online", get(aircraft::switch_get).post(aircraft::switch_post))
        .route("/aircraft-history", get(history::list_route))
        .route("/aircraft-history/{icao}", get(history::one_route))
        .route("/aircraft-export", get(history::export_route))
        .route("/aircraft-watch", get(watchlist::get_route).post(watchlist::post_route))
        .route("/programs-state", get(programs_state::get_route).post(programs_state::post_route))
        .route(
            "/broadcast-schedule",
            get(broadcast_schedule::get_route)
                .post(broadcast_schedule::post_import_route)
                .layer(axum::extract::DefaultBodyLimit::max(broadcast_schedule::MAX_BODY_BYTES)),
        )
        .route(
            "/broadcast-schedule/import",
            axum::routing::post(broadcast_schedule::post_import_route)
                .layer(axum::extract::DefaultBodyLimit::max(broadcast_schedule::MAX_BODY_BYTES)),
        )
        // Where a browser trades its password for a signed cookie, and gives
        // it back. Both are plain HTTP because a cookie is a response header
        // and the socket handshake's headers are spent before the sign-in
        // conversation starts — see `signin`.
        .route("/signin", axum::routing::post(signin::signin))
        .route("/signout", axum::routing::post(signin::signout))
        .with_state(station);
    app = add_static_routes(app, params.web_root);
    // Outside the router rather than inside it: this one has to run *before*
    // the path is matched against a route, and `Router::layer` runs after. See
    // `strip_proxy_prefix`.
    let app = tower::Layer::layer(&axum::middleware::from_fn(strip_prefix_layer), app);

    let addr: SocketAddr = format!("{}:{}", params.bind, params.port)
        .parse()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], params.port)));
    // TCP_NODELAY on every accepted connection. The sockets carry a steady
    // stream of small WebSocket messages (a 20 ms audio packet, meters, a
    // spectrum row), each flushed on its own; with Nagle's algorithm on, a
    // small write waits for the ACK of the previous one, and against a
    // browser's delayed ACK that is up to 40 ms (200 ms on Windows) of
    // stall followed by a burst. The client sees exactly what a lossy link
    // looks like -- audio gaps, a waterfall that stutters -- on a network
    // that is perfectly healthy.
    use axum::serve::ListenerExt as _;
    let listener = tokio::net::TcpListener::bind(addr).await?.tap_io(|tcp| {
        if let Err(e) = tcp.set_nodelay(true) {
            warn!("could not set TCP_NODELAY on a client connection: {e}");
        }
    });
    info!("server listening on http://{addr}/");
    axum::serve(listener, axum::ServiceExt::<axum::extract::Request>::into_make_service(app))
        .await?;
    Ok(())
}

/// The endpoints this server answers at the top of its host.
///
/// Named in one place because [`strip_proxy_prefix`] has to recognise one at
/// the end of a longer path, and a list that drifted from the router would
/// leave a reverse-proxied station with an endpoint that works from the root
/// and nowhere else.
fn is_root_route(path: &str) -> bool {
    match path {
        "/ws" | "/solar-ws" | "/radios" | "/aircraft-history" | "/aircraft-export"
        | "/aircraft-online" | "/aircraft-photo" | "/aircraft-watch" => true,
        // The schedule and the browser's import of a file. The second has a
        // directory in it, so without being named here it read as a file under
        // a prefix and was answered with the web page (`/import`).
        "/broadcast-schedule" | "/broadcast-schedule/import" => true,
        // Whatever follows is the question, and a bad one is the endpoint's to
        // refuse with a 400, not the static handler's to answer with a page.
        _ if path
            .strip_prefix("/aircraft-info/")
            .or_else(|| path.strip_prefix("/aircraft-photo/"))
            .or_else(|| path.strip_prefix("/aircraft-history/"))
            .is_some_and(|q| !q.is_empty() && !q.contains('/')) =>
        {
            true
        }
        _ => path
            .strip_prefix("/ws/")
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())),
    }
}

/// The path a request really names, once whatever a reverse proxy left in
/// front of it has been taken off — or `None` where there is nothing to take
/// off, which is every request to a station reached directly.
///
/// sdrcrow behind a proxy on a *subpath* is an ordinary arrangement and not
/// an exotic one: a Tailscale certificate covers a host and offers no
/// subdomains, so the only place to put a second service on it is
/// `https://host/sdrcrow/` (issue #241). Some proxies strip the prefix before
/// forwarding (Caddy's `handle_path`) and some do not (`reverse_proxy` on its
/// own); with an unstripped prefix every request arrives naming something this
/// server has never heard of, and the answer was a flat "not found" for the
/// page and everything under it.
///
/// The two shapes are answered separately because they are different questions:
///
/// * An **endpoint** is recognised by name. Anything ending in one of
///   [`is_root_route`]'s paths is that endpoint reached through a prefix, so
///   the prefix is dropped: `/sdrcrow/ws/1` is `/ws/1`.
/// * A wasm-bindgen **snippet** keeps its directory: a path below /snippets/
///   is a real module import. Only the proxy prefix before it is removed.
/// * Other **files** are flat: /sdrcrow/app.wasm becomes /app.wasm.
///   A path ending in / names the client's page and becomes /.
fn strip_proxy_prefix(path: &str) -> Option<String> {
    if is_root_route(path) {
        return None;
    }
    // An endpoint under a prefix: the longest suffix that names one wins, so a
    // station proxied under `/ws/` (which nobody should do, but which costs
    // nothing to get right) still resolves to its own `/ws`.
    for (i, _) in path.match_indices('/').skip(1) {
        if is_root_route(&path[i..]) {
            return Some(path[i..].to_string());
        }
    }
    // wasm-bindgen's inline JavaScript lives under snippets/. Flattening
    // this suffix to /inline0.js returned 404 before WASM started (#736/#738).
    if let Some((prefix, _)) = path.rsplit_once("/snippets/") {
        return if prefix.is_empty() { None } else { Some(path[prefix.len()..].to_string()) };
    }
    // Other files are flat; a directory names the page.
    let rest = path.trim_start_matches('/');
    if rest.is_empty() || !rest.contains('/') {
        // Already at the top: `/`, or a single name the static handler
        // resolves for itself.
        return None;
    }
    match rest.rsplit('/').next().filter(|f| !f.is_empty()) {
        Some(file) => Some(format!("/{file}")),
        None => Some("/".to_string()),
    }
}

/// Rewrite the request's path through [`strip_proxy_prefix`] before it is
/// matched against a route. The query string is carried across untouched — it
/// is what `?view=solar` and `?radio=N` ride in.
async fn strip_prefix_layer(
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if let Some(path) = strip_proxy_prefix(req.uri().path()) {
        let with_query = match req.uri().query() {
            Some(q) => format!("{path}?{q}"),
            None => path,
        };
        let mut parts = req.uri().clone().into_parts();
        // A path built out of one this request already carried, so it parses;
        // a failure here leaves the request exactly as it arrived, which is
        // the behaviour of every station that is not behind a proxy anyway.
        if let Ok(pq) = with_query.parse() {
            parts.path_and_query = Some(pq);
            if let Ok(uri) = axum::http::Uri::from_parts(parts) {
                *req.uri_mut() = uri;
            }
        }
    }
    next.run(req).await
}

/// The station's radios and where to reach each one, as JSON:
/// `[{"id":0,"name":"RTL-SDR","path":"/ws/0"}, …]`.
///
/// Plain HTTP rather than something on the socket, because this answers the
/// question a client has *before* it opens one — and because it is then
/// readable with a browser or curl by an operator working out why their second
/// radio is not where they expected it.
async fn radios_route(
    axum::extract::State(station): axum::extract::State<Arc<Station>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    #[derive(serde::Serialize)]
    struct Listing {
        id: u32,
        name: String,
        /// Always the explicit form, including for radio 0: `/ws` is the alias
        /// that keeps single-radio clients working, not a second identity.
        path: String,
    }

    let list: Vec<Listing> = station
        .list()
        .iter()
        .map(|r| Listing { id: r.id, name: r.display_name(), path: format!("/ws/{}", r.id) })
        .collect();
    match serde_json::to_string(&list) {
        Ok(body) => {
            ([(axum::http::header::CONTENT_TYPE, "application/json")], body).into_response()
        }
        Err(e) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// Drop the full-band frame held for late-joining clients.
///
/// The `watch` keeps the last frame so that a session opened afterwards sees
/// the strip at once. Nothing ever emptied it, so after a front end that had a
/// full-band lane (a KiwiSDR, an RX-888) was swapped for one without — a
/// panadapter receiver detached, a radio reopened on another interface — every
/// client that connected afterwards was sent the old band, frozen, for good.
/// Anything the engine had queued before the swap is discarded too, or it
/// would put the old frame straight back.
fn forget_wide_lane(
    out: &mut triple_buffer::Output<SpectrumFrame>,
    watch: &watch::Sender<Option<SpectrumFrame>>,
) {
    let _ = out.update();
    watch.send_replace(None);
}

/// Bridge thread: engine endpoints → session lanes + latest-state cache.
fn pump(
    shared: Arc<Shared>,
    event_rx: crossbeam_channel::Receiver<RadioEvent>,
    mut spectrum_out: triple_buffer::Output<SpectrumFrame>,
    mut wide_spectrum_out: triple_buffer::Output<SpectrumFrame>,
    mut zoom_spectrum_out: triple_buffer::Output<SpectrumFrame>,
    mut audio_rx: rtrb::Consumer<f32>,
    spectrum_watch: watch::Sender<Option<SpectrumFrame>>,
    wide_watch: watch::Sender<Option<SpectrumFrame>>,
    zoom_watch: watch::Sender<Option<SpectrumFrame>>,
) {
    let mut mono = Vec::<f32>::new();
    let mut opus_enc: Option<opus::Encoder> = None;
    let mut audio_seq = 0u32;
    // Packets the audio lane refused, and when that was last reported. Dropping
    // is the backpressure policy, but a silent one made "choppy audio on a good
    // network" impossible to tell from a client-side fault.
    let mut audio_dropped = 0u32;
    let mut audio_dropped_at = std::time::Instant::now();

    loop {
        // Taken out of the roster: let go of the radio, so that the engine
        // behind it can stop and hand its device back. Checked at the top of
        // the loop, which runs at ~200 Hz, so "closed" and "the dongle is free
        // again" are the same moment to anybody watching.
        if shared.stop.load(Ordering::Relaxed) {
            info!(radio = shared.id, "radio closed; pump stopping");
            return;
        }

        // Events: block briefly so the loop runs ~200 Hz even when idle.
        match event_rx.recv_timeout(Duration::from_millis(5)) {
            Ok(ev) => {
                for ev in std::iter::once(ev).chain(event_rx.try_iter()) {
                    // A new front end: the full-band picture of the old one is
                    // not a picture of anything now, and a client connecting
                    // later would be handed it as if it were current.
                    if matches!(ev, RadioEvent::Capabilities(_)) {
                        forget_wide_lane(&mut wide_spectrum_out, &wide_watch);
                    }
                    handle_event(&shared, ev);
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                warn!("engine gone; pump stopping");
                return;
            }
        }

        // Spectrum: latest wins.
        if wide_spectrum_out.update() {
            let f = wide_spectrum_out.output_buffer();
            if !f.bins.is_empty() {
                let _ = wide_watch.send_replace(Some(f.clone()));
            }
        }
        if spectrum_out.update() {
            let f = spectrum_out.output_buffer();
            if !f.bins.is_empty() {
                let _ = spectrum_watch.send_replace(Some(f.clone()));
            }
        }
        // The zoom window's lane, latest wins like the panadapter's: a client
        // that repaints slower loses frames, never history.
        if zoom_spectrum_out.update() {
            let f = zoom_spectrum_out.output_buffer();
            if !f.bins.is_empty() {
                let _ = zoom_watch.send_replace(Some(f.clone()));
            }
        }

        // Audio: drain stereo ring → mono → 20 ms frames → encode → lane.
        let pairs = audio_rx.slots() / 2;
        for _ in 0..pairs {
            let l = audio_rx.pop().unwrap_or(0.0);
            let r = audio_rx.pop().unwrap_or(0.0);
            mono.push(0.5 * (l + r));
        }

        let session_codec = shared.session.lock().unwrap().as_ref().map(|s| s.rx_codec);
        match session_codec {
            None => mono.clear(),
            Some(codec) => {
                while mono.len() >= 960 {
                    let payload = match codec {
                        AudioCodec::Opus48kMono => {
                            let enc = opus_enc.get_or_insert_with(|| {
                                opus::Encoder::new(
                                    48_000,
                                    opus::Channels::Mono,
                                    opus::Application::Audio,
                                )
                                .expect("opus encoder")
                            });
                            match enc.encode_vec_float(&mono[..960], 1400) {
                                Ok(v) => v,
                                Err(e) => {
                                    warn!("opus encode: {e}");
                                    mono.drain(..960);
                                    continue;
                                }
                            }
                        }
                        AudioCodec::Pcm16_48k => {
                            let mut v = Vec::with_capacity(1920);
                            for &s in &mono[..960] {
                                let i = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                                v.extend_from_slice(&i.to_le_bytes());
                            }
                            v
                        }
                    };
                    audio_seq = audio_seq.wrapping_add(1);
                    if let Some(s) = shared.session.lock().unwrap().as_ref() {
                        // Bounded lane: dropping is the backpressure policy.
                        if s.audio.try_send(ServerMsg::RxAudio { seq: audio_seq, payload }).is_err()
                        {
                            audio_dropped += 1;
                        }
                    }
                    mono.drain(..960);
                }
            }
        }
        if audio_dropped > 0 && audio_dropped_at.elapsed() >= Duration::from_secs(5) {
            warn!(
                radio = shared.id,
                dropped = audio_dropped,
                "audio lane full: the client is not draining its socket fast enough"
            );
            audio_dropped = 0;
            audio_dropped_at = std::time::Instant::now();
        }
        // Bound the accumulator against pathological stalls.
        if mono.len() > 48_000 {
            let cut = mono.len() - 4_800;
            mono.drain(..cut);
        }
    }
}

/// UTC seconds now — the clock the propagation field stamps observations with.
fn now_utc() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn handle_event(shared: &Shared, ev: RadioEvent) {
    // The station remembers what the decoders hear, whatever the clients do.
    history::observe(&shared.history, &ev);
    // Two of these also feed the globe's QSO layer. Relayed unconditionally
    // rather than only while a map is open: `broadcast::send` with no receivers
    // is a no-op, and keeping the cache warm means a viewer that connects
    // mid-slot draws the current traffic instead of waiting up to 15 s for the
    // next decode.
    match &ev {
        RadioEvent::Ft8Decodes(d) => {
            shared.solar.publish(SolarServerMsg::Decodes(d.clone()));
            // …and into the propagation field, which the solar tab draws. The
            // dial and the operator's locator come from the state and config
            // this server already holds: the tab has neither.
            let (grid, mode, dial) = {
                let l = shared.latest.lock().unwrap();
                (
                    l.digi.as_ref().map(|s| s.config.my_grid.clone()).unwrap_or_default(),
                    l.state.rx[0].mode,
                    l.state.rx_freq_hz(),
                )
            };
            let src = match mode {
                sdrcrow_types::Mode::Ft8 => Some(sdrcrow_types::PropSource::Ft8),
                sdrcrow_types::Mode::Ft4 => Some(sdrcrow_types::PropSource::Ft4),
                sdrcrow_types::Mode::Ft2 => Some(sdrcrow_types::PropSource::Ft2),
                sdrcrow_types::Mode::Js8 => Some(sdrcrow_types::PropSource::Js8),
                _ => None,
            };
            if let Some(src) = src
                && !grid.trim().is_empty()
            {
                shared.solar.observe_decodes(d, src, dial, &grid, now_utc());
            }
        }
        RadioEvent::WsprSpots(spots) => {
            let grid = {
                let l = shared.latest.lock().unwrap();
                l.digi.as_ref().map(|s| s.config.my_grid.clone()).unwrap_or_default()
            };
            if !grid.trim().is_empty() {
                shared.solar.observe_wspr(spots, &grid, now_utc());
            }
        }
        RadioEvent::PropPaths(paths) => {
            // No grid needed and none asked for: these paths touch this station
            // at neither end, which is exactly why they are worth having.
            shared.solar.observe_paths(paths, sdrcrow_types::PropSource::Rbn, now_utc());
        }
        // What the station is doing right now, as against what it has heard:
        // the first radio speaks for the station here. See [`Shared::primary`].
        RadioEvent::Ft8Status(s) if shared.primary => {
            // The dial comes from the state this server holds, as it does for
            // the decodes above: the card over the arc names a band, and the
            // solar tab has no radio of its own to ask.
            let dial = shared.latest.lock().unwrap().state.rx_freq_hz();
            shared.solar.publish(SolarServerMsg::Digi {
                my_grid: s.config.my_grid.clone(),
                dx_grid: s.dx_grid.clone(),
                transmitting: s.transmitting,
                dx_call: s.dx_call.clone(),
                mode: s.mode.label().to_string(),
                freq_hz: dial,
                qso: s.qso,
            });
        }
        _ => {}
    }

    // Set by the station-config arm below, and acted on after the lock.
    let mut sat: Option<sdrcrow_types::SatConfig> = None;
    // Whether this event changed what the radio is called (see the
    // `Capabilities` arm), which is a fact about the station's roster and not
    // about this radio's session.
    let mut renamed = false;
    let msg = {
        let mut latest = shared.latest.lock().unwrap();
        match ev {
            // The station's receive plan (issue #754): a whole-list answer, so
            // it is simply passed on to every screen watching this radio.
            RadioEvent::RecordingJobs(jobs) => Some(ServerMsg::RecordingJobs(jobs)),
            RadioEvent::Capabilities(c) => {
                // Cached for the next client's `HelloAck`, and sent to whoever
                // is on now: the engine emits this when it adopts a source, so
                // it means the radio under this session has just changed —
                // either because a client switched the interface or because one
                // that was missing at startup has attached.
                //
                // A radio with no name of its own is called after its
                // interface, so this is also the moment its name in the roster
                // changes. Noted here and announced below, outside the lock: a
                // radio that has just been added is announced before its engine
                // has said what it is, and without this it would stay "Radio 2"
                // on every client's tab strip until something else changed.
                renamed = label_of(&latest.caps) != label_of(&c);
                latest.caps = c.clone();
                Some(ServerMsg::Capabilities(c))
            }
            // The same radio, revising what it said about itself. Cached like
            // the above — a client arriving after the dial crossed a band edge
            // must be told the ladder that band has, not the one the session
            // opened on — but forwarded as its own message, so nobody reads it
            // as a radio that changed underneath them. It cannot rename
            // anything: only the label does that, and a revision leaves it.
            RadioEvent::CapabilitiesUpdated(c) => {
                latest.caps = c.clone();
                Some(ServerMsg::CapabilitiesUpdated(c))
            }
            RadioEvent::State(s) => {
                latest.state = s.clone();
                Some(ServerMsg::State(s))
            }
            RadioEvent::Memories(m) => {
                latest.memories = m.clone();
                Some(ServerMsg::Memories(m))
            }
            RadioEvent::MemoryFolders(f) => {
                latest.mem_folders = f.clone();
                Some(ServerMsg::MemoryFolders(f))
            }
            RadioEvent::Scanner(c) => {
                latest.scanner = c.clone();
                Some(ServerMsg::Scanner(c))
            }
            RadioEvent::Meters(m) => Some(ServerMsg::Meters(m)),
            RadioEvent::Spectrum(_) => None, // spectrum travels via the watch lane
            // The zoom window's frames travel the same way, on their own watch lane.
            RadioEvent::ZoomSpectrum(_) => None,
            RadioEvent::WideSpectrum(_) => None, // ...and so does the full-band lane
            RadioEvent::ConnectionLost(e) => Some(ServerMsg::Error(e)),
            // Forwarded: a notice is about the radio this client is operating —
            // a refused tune, an interface reconnecting, a sound card the
            // engine could not open for it — and the operator needs it wherever
            // they happen to be sitting.
            RadioEvent::Notice(n) => {
                latest.notice = n.clone();
                Some(ServerMsg::Notice(n))
            }
            // The provider's word about the station's own name, which the
            // screen shows; the address it was sent to stays in the engine.
            RadioEvent::DyndnsAnswer { at_unix, ok, text } => {
                Some(ServerMsg::DyndnsAnswer { at_unix, ok, text })
            }
            // A plan's file for the screen that asked to save it: broadcast, the
            // asking screen is the one that keeps it.
            RadioEvent::BandPlanExport { file, json } => {
                Some(ServerMsg::BandPlanExport { file, json })
            }
            RadioEvent::Ft8Decodes(d) => Some(ServerMsg::Ft8Decodes(d)),
            RadioEvent::Ft8Status(s) => {
                latest.digi = Some(s.clone());
                Some(ServerMsg::Ft8Status(s))
            }
            RadioEvent::Ft8QsoLogged(r) => Some(ServerMsg::Ft8QsoLogged(r)),
            RadioEvent::WsprSpots(s) => Some(ServerMsg::WsprSpots(s)),
            // No propagation-map observation, unlike WSPR's: a PI4 message
            // carries no grid square, so there is nowhere on the map to
            // place a reception.
            RadioEvent::Pi4Spots(s) => Some(ServerMsg::Pi4Spots(s)),
            RadioEvent::Rds(d) => {
                // Cached without the group log: that part is a delta, and
                // replaying one batch of it to a client that joined later would
                // put a few seconds of somebody else's diagnostics at the head
                // of its own log. The station picture is what a fresh client
                // needs, and it is the part that is a condition rather than an
                // event.
                latest.rds = Some(RdsData { groups: Vec::new(), ..d.clone() });
                Some(ServerMsg::Rds(d))
            }
            RadioEvent::Drm(d) => {
                latest.drm = Some(d.clone());
                Some(ServerMsg::Drm(d))
            }
            RadioEvent::HdRadio(h) => {
                latest.hd = Some(h.clone());
                Some(ServerMsg::Hd(h))
            }
            RadioEvent::SkimmerSpots(s) => Some(ServerMsg::SkimmerSpots(s)),
            RadioEvent::IsmReports(r) => {
                latest.ism_reports = r.clone();
                Some(ServerMsg::IsmReports(r))
            }
            RadioEvent::IsmStatus(st) => {
                latest.ism_status = Some(st.clone());
                Some(ServerMsg::IsmStatus(st))
            }
            RadioEvent::AdsbStatus(st) => {
                latest.adsb_status = Some(st.clone());
                Some(ServerMsg::AdsbStatus(st))
            }
            RadioEvent::Vdl2Status(st) => {
                latest.vdl2_status = Some(st.clone());
                Some(ServerMsg::Vdl2Status(st))
            }
            RadioEvent::AisStatus(st) => {
                latest.ais_status = Some(st.clone());
                Some(ServerMsg::AisStatus(st))
            }
            RadioEvent::DabStatus(st) => Some(ServerMsg::DabStatus(st)),
            RadioEvent::Qo100Status(st) => {
                latest.qo100_status = Some(st.clone());
                Some(ServerMsg::Qo100Status(st))
            }
            RadioEvent::HfdlStatus(st) => {
                latest.hfdl_status = Some(st.clone());
                Some(ServerMsg::HfdlStatus(st))
            }
            RadioEvent::SondeStatus(st) => {
                latest.sonde_status = Some(st.clone());
                Some(ServerMsg::SondeStatus(st))
            }
            RadioEvent::MeshtasticStatus(st) => {
                latest.meshtastic_status = Some(st.clone());
                Some(ServerMsg::MeshtasticStatus(st))
            }
            // Not kept for replay: each carries only the lines new since the
            // last, so a client that attaches late picks the picture up from
            // the next ones.
            RadioEvent::WxsatStatus(st) => Some(ServerMsg::WxsatStatus(st)),
            RadioEvent::VorStatus(st) => {
                latest.vor_status = Some(st.clone());
                Some(ServerMsg::VorStatus(st))
            }
            RadioEvent::SstvLine { image_id, y, rgb } => {
                Some(ServerMsg::SstvLine { image_id, y, rgb })
            }
            RadioEvent::SstvImage { image_id, mode, w, h, png } => {
                Some(ServerMsg::SstvImage { image_id, mode, w, h, png })
            }
            RadioEvent::SstvStatus(s) => Some(ServerMsg::SstvStatus(s)),
            RadioEvent::WefaxLine { image_id, y, gray } => {
                Some(ServerMsg::WefaxLine { image_id, y, gray })
            }
            RadioEvent::WefaxImage { image_id, w, h, png } => {
                Some(ServerMsg::WefaxImage { image_id, w, h, png })
            }
            RadioEvent::WefaxStatus(s) => Some(ServerMsg::WefaxStatus(s)),
            RadioEvent::RifpRows { image_id, y, w, h, rows } => {
                Some(ServerMsg::RifpRows { image_id, y, w, h, rows })
            }
            RadioEvent::RifpImage { image_id, meta, png } => {
                Some(ServerMsg::RifpImage { image_id, meta, png })
            }
            RadioEvent::RifpStatus(s) => Some(ServerMsg::RifpStatus(s)),
            RadioEvent::DigiImage { png } => Some(ServerMsg::DigiImage { png }),
            RadioEvent::HellColumns { seq, rows, cols } => {
                Some(ServerMsg::HellColumns { seq, rows, cols })
            }
            RadioEvent::UnbvStatus(s) => Some(ServerMsg::UnbvStatus(s)),
            RadioEvent::VoiceStatus(v) => {
                latest.voice = Some(v.clone());
                Some(ServerMsg::VoiceStatus(v))
            }
            RadioEvent::Spots(s) => Some(ServerMsg::Spots(s)),
            RadioEvent::BandOpenings(o) => Some(ServerMsg::BandOpenings(o)),
            RadioEvent::NetStatus(s) => Some(ServerMsg::NetStatus(s)),
            RadioEvent::CallsignResult(c) => Some(ServerMsg::CallsignResult(c)),
            RadioEvent::Upload(r) => Some(ServerMsg::Upload(r)),
            RadioEvent::Confirmations(r) => Some(ServerMsg::Confirmations(r)),
            RadioEvent::RigctldStatus { running, addr, clients, error } => {
                Some(ServerMsg::RigctldStatus { running, addr, clients, error })
            }
            RadioEvent::TciServerStatus { running, addr, clients, error } => {
                Some(ServerMsg::TciServerStatus { running, addr, clients, error })
            }
            RadioEvent::ImagePresets(p) => {
                latest.images = Some(p.clone());
                Some(ServerMsg::ImagePresets(p))
            }
            // The other four are answers to a question this client asked.
            // Caching one would replay a page nobody wanted, and a full-size
            // chart is megabytes a fresh session has no use for.
            RadioEvent::ImageSlotSource { slot, version, png } => {
                Some(ServerMsg::ImageSlotSource { slot, version, png })
            }
            RadioEvent::ImageListing(l) => Some(ServerMsg::ImageListing(l)),
            RadioEvent::ImageFile { kind, name, png } => {
                Some(ServerMsg::ImageFile { kind, name, png })
            }
            // Unsolicited, but still not cached: a client attaching later gets
            // the store by listing it, which is the authoritative view.
            // Replaying this would stack a duplicate of the newest picture on
            // top of that listing.
            RadioEvent::ImageSaved(e) => Some(ServerMsg::ImageSaved(e)),
            // Likewise unsolicited and likewise not cached: a client that
            // attaches after the deletion lists a store the picture is already
            // out of, and replaying it would be an instruction to remove a
            // thumbnail that was never there.
            RadioEvent::ImageDeleted { kind, name } => Some(ServerMsg::ImageDeleted { kind, name }),
            // Winlink. All pass straight through: the mailbox stays on this
            // machine and the client reads it a page at a time, so there is
            // nothing to cache for replay on connect except the status, which
            // the engine re-emits whenever it changes.
            RadioEvent::WinlinkStatus(st) => Some(ServerMsg::WinlinkStatus(st)),
            RadioEvent::MailListing(l) => Some(ServerMsg::MailListing(l)),
            RadioEvent::MailMessage(m) => Some(ServerMsg::MailMessage(m)),
            RadioEvent::MailSaved(mid) => Some(ServerMsg::MailSaved(mid)),
            RadioEvent::MailDeleted { folder, mid } => Some(ServerMsg::MailDeleted { folder, mid }),
            RadioEvent::StationConfig(c) => {
                latest.station = Some(c.clone());
                // The satellite half drives the station's own tracker, which
                // there is one of: every engine announces the same file, so
                // the first radio is the one that acts on it.
                if shared.primary {
                    sat = Some(c.sat.clone());
                }
                Some(ServerMsg::StationConfig(c))
            }
            RadioEvent::TleSubStatus(s) => {
                latest.tle_subs = s.clone();
                Some(ServerMsg::TleSubStatus(s))
            }
            RadioEvent::RadioConfig(c) => {
                latest.radio = Some(c.clone());
                Some(ServerMsg::RadioConfig(c))
            }
            RadioEvent::SatTrack(t) => {
                latest.sat_track = t.clone();
                Some(ServerMsg::SatTrack(t))
            }
            RadioEvent::RotatorStatus { connected, az_deg, el_deg, error } => {
                Some(ServerMsg::RotatorStatus { connected, az_deg, el_deg, error })
            }
            RadioEvent::RelayStatus(st) => {
                latest.relay = Some(st.clone());
                Some(ServerMsg::RelayStatus(st))
            }
            RadioEvent::PttInputsStatus(st) => {
                latest.ptt_inputs = Some(st.clone());
                Some(ServerMsg::PttInputsStatus(st))
            }
            // Handled above, and deliberately not forwarded: the skimmer
            // firehose is a hundred times the spot list's traffic, and the
            // solar relay already carries what it adds up to. See
            // `RadioEvent::PropPaths`.
            RadioEvent::PropPaths(_) => None,
            // Not forwarded, and the UI hides the buttons on a remote engine to
            // match. The answer names the account the service recognised, which
            // is the station owner's business rather than every connected
            // client's, and it is only ever asked for from the machine the
            // credentials live on. Same treatment as `RadioEvent::Notice`.
            RadioEvent::LoginTest(_) => None,
            // The rest of the same answer, kept local for the same reason: the
            // engine's machine is the one that reached the server.
            RadioEvent::WavelogProbe(_) => None,
            RadioEvent::WavelogBatch(_) => None,
            // Forwarded, unlike the two above: the settings are edited from
            // whichever screen, but only the station connects, so a remote
            // screen has no other way to learn whether they work.
            RadioEvent::PictureUpload(st) => Some(ServerMsg::PictureUpload(st)),
            // Native-only: the ATS Mini's memory table is
            // answered on the machine the radio is attached to and is not on
            // the wire.
            RadioEvent::AtsMiniMemories(_) => None,
            // Native-only too: the dial-ahead-of-the-radio note belongs to the
            // machine the ATS Mini is attached to.
            RadioEvent::AtsMiniTuning(_) => None,
            RadioEvent::Profiles(p) => {
                latest.profiles = p.clone();
                Some(ServerMsg::Profiles(p))
            }
            // Client-local, and never from the engine: a stored screen is sent
            // by the session itself when a client connects, not relayed here.
            RadioEvent::ClientSettings { .. } => None,
            // Likewise the opt-in control bindings.
            RadioEvent::ClientBindings { .. } => None,
            // And the "do not ask me again" answers.
            RadioEvent::ClientAcks(_) => None,
            RadioEvent::OperatorPtt(_) => None,
            // The engine's answer to a client's question, so it is relayed like
            // any other engine event: the hash table being asked about is the
            // server's, and a client asking is asking about this station.
            RadioEvent::KnownCalls(reply) => Some(ServerMsg::KnownCalls(reply)),
            // Likewise the recordings list: the files are this station's.
            RadioEvent::Recordings(listing) => Some(ServerMsg::Recordings(listing)),
            RadioEvent::DabSlide(s) => Some(ServerMsg::DabSlide(s)),
            // The speaker feed's level: the station's audio, so a remote screen
            // has no other way to draw a meter that follows it.
            RadioEvent::AudioLevel(l) => Some(ServerMsg::AudioLevel(l)),
            RadioEvent::TxRefused(why, hz) => Some(ServerMsg::TxRefused(why, hz)),
            RadioEvent::ModeRefused(mode, band) => Some(ServerMsg::ModeRefused { mode, band }),
            // Found where the sound reaches the speakers, so a remote client
            // finds its own from the audio it is sent.
            RadioEvent::HeardFrame(_) => None,
        }
    };
    // The satellite half of the station config also drives this machine's own
    // tracker: the browser's solar view is a viewer on the feed running here,
    // so an element set the operator subscribes to has to reach that feed, not
    // just the settings dialog it was typed into. After the lock, because the
    // hub takes one of its own.
    if let Some(sat) = sat {
        shared.solar.set_sat_config(sat);
    }
    if let Some(msg) = msg {
        if let Some(s) = shared.session.lock().unwrap().as_ref() {
            if let Err(e) = s.reliable.try_send(msg) {
                // Name what was dropped. A client that falls behind sheds a
                // burst of these in well under a second, and the consequence
                // is not the same for every kind: a state or meter update is
                // re-sent on the next tick and the client catches up by
                // itself, while a notice, a decoded line or a spot exists
                // once and is simply gone. Without the discriminant in the
                // log there is no way to tell those two apart afterwards
                // (issue #443).
                let dropped = e.into_inner();
                warn!("reliable lane full; dropping {}", msg_kind(&dropped));
            }
        }
    }
    // ...and to everybody on the station, not just to this radio's client: the
    // roster is what every tab strip is drawn from, and a radio that has just
    // said what it is has just changed the name it appears under.
    if renamed && let Some(station) = shared.station.upgrade() {
        station.announce_roster();
    }
}

/// The variant name of a [`ServerMsg`], for a log line that has to say what was
/// lost. `Debug` already spells it and everything up to the first `{`, `(` or
/// space is the discriminant, so nothing here can drift from the enum.
///
/// Formatted into a sink that gives up at that first delimiter rather than
/// into a `String`: some of these messages are a whole `RadioState` or a
/// spectrum frame, and rendering kilobytes of it to read the first word would
/// make the drop path expensive exactly when the process is already behind.
fn msg_kind(msg: &ServerMsg) -> String {
    use std::fmt::Write as _;
    struct FirstWord(String);
    impl std::fmt::Write for FirstWord {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            match s.find([' ', '{', '(']) {
                Some(i) => {
                    self.0.push_str(&s[..i]);
                    Err(std::fmt::Error) // stop formatting: the name is complete
                }
                None => {
                    self.0.push_str(s);
                    Ok(())
                }
            }
        }
    }
    let mut w = FirstWord(String::new());
    let _ = write!(w, "{msg:?}");
    if w.0.is_empty() { "message".to_string() } else { w.0 }
}

/// What a radio's *interface* contributes to its name — empty when it has not
/// said yet. An operator's own name wins over it, so a change here only shows
/// on a radio that has none; announcing the roster anyway is a message a
/// second, at worst, on a radio whose front end is flapping.
fn label_of(caps: &DeviceCaps) -> String {
    caps.label.trim().to_string()
}

fn add_static_routes(app: Router, web_root: Option<PathBuf>) -> Router {
    use axum::http::HeaderValue;
    use tower_http::set_header::SetResponseHeaderLayer;

    let app = match web_root {
        Some(dir) => {
            info!("serving web client from {}", dir.display());
            app.fallback_service(tower_http::services::ServeDir::new(dir))
        }
        None => add_embedded_or_placeholder(app),
    };
    // The cache policy is decided per asset from its name (see
    // `cache_policy_for`). index.html and the hand-written JS beside it keep
    // fixed names, so a cached copy paired with a freshly fingerprinted wasm
    // disagrees about which functions exist and the client fails to start —
    // those are never stored. The fingerprinted bundle is immutable.
    let app = app.layer(axum::middleware::from_fn(cache_policy));
    // Cross-origin isolation: lets the client use SharedArrayBuffer if the
    // audio path is ever upgraded to it.
    app.layer(SetResponseHeaderLayer::if_not_present(
        axum::http::header::HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    ))
    .layer(SetResponseHeaderLayer::if_not_present(
        axum::http::header::HeaderName::from_static("cross-origin-embedder-policy"),
        HeaderValue::from_static("require-corp"),
    ))
}

/// Stamp a `Cache-Control` on the client's own assets, decided per asset from
/// its name. Routes that already set one (the aircraft/history handlers say
/// `no-store`) keep their own answer.
async fn cache_policy(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let path = req.uri().path().to_owned();
    let mut resp = next.run(req).await;
    if !resp.headers().contains_key(axum::http::header::CACHE_CONTROL) {
        resp.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static(cache_policy_for(&path)),
        );
    }
    resp
}

/// The cache policy for one client asset, from its name.
///
/// Trunk fingerprints the wasm bundle and its loader JS with a content hash in
/// the `sdrcrow-web-…` name, so a new build is a new URL and these may be
/// cached forever. index.html and the hand-written JS beside it keep fixed
/// names, so they are never stored — a stale `audio_bridge.js` paired with a
/// freshly fingerprinted wasm disagrees about which functions exist.
fn cache_policy_for(path: &str) -> &'static str {
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.ends_with(".wasm") || (name.starts_with("sdrcrow-web-") && name.ends_with(".js")) {
        "max-age=31536000, immutable"
    } else {
        "no-store"
    }
}

#[cfg(feature = "embed-web")]
fn add_embedded_or_placeholder(app: Router) -> Router {
    use axum::http::{StatusCode, Uri, header};
    use axum::response::IntoResponse;

    #[derive(rust_embed::RustEmbed)]
    #[folder = "$CARGO_MANIFEST_DIR/../sdrcrow-web/dist"]
    struct WebAssets;

    async fn serve_embedded(headers: axum::http::HeaderMap, uri: Uri) -> axum::response::Response {
        use std::fmt::Write as _;

        let path = asset_name(uri.path());
        match WebAssets::get(path) {
            Some(f) => {
                // The content hash rust-embed already computed at build time,
                // so revalidating a fixed-name asset costs a 304 and no body.
                let mut etag = String::with_capacity(66);
                etag.push('"');
                for b in f.metadata.sha256_hash() {
                    let _ = write!(etag, "{b:02x}");
                }
                etag.push('"');
                let fresh = headers
                    .get(header::IF_NONE_MATCH)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.split(',').any(|t| t.trim() == etag));
                if fresh {
                    return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
                }
                let mime = mime_guess::from_path(path).first_or_octet_stream();
                (
                    [(header::CONTENT_TYPE, mime.as_ref().to_string()), (header::ETAG, etag)],
                    f.data.into_owned(),
                )
                    .into_response()
            }
            None => (StatusCode::NOT_FOUND, "not found").into_response(),
        }
    }
    app.fallback(serve_embedded)
}

/// Which file in the client's `dist` a request path asks for.
///
/// A directory — the root, or anything ending in `/` — is the client's own
/// page. So is a name with no extension: that is a reverse-proxy prefix
/// arriving without its trailing slash (`https://host/sdrcrow`), where the
/// browser has not yet been given a page to resolve `./bundle.js` against.
/// Serving it the page is what makes the address work with or without the
/// slash, and the page's own links are relative, so the assets follow.
///
/// Anything with an extension is asked for by name and answered by name, so a
/// bundle that really is missing still says so instead of returning HTML that
/// the browser would try to run as JavaScript.
///
/// Paths arrive here already stripped of any prefix — see
/// [`strip_proxy_prefix`] — so there is nothing left to trim but the leading
/// slash.
#[cfg(feature = "embed-web")]
fn asset_name(path: &str) -> &str {
    let name = path.trim_start_matches('/');
    if name.is_empty() || name.ends_with('/') || !name.contains('.') { "index.html" } else { name }
}

#[cfg(not(feature = "embed-web"))]
fn add_embedded_or_placeholder(app: Router) -> Router {
    app.fallback(|| async {
        "sdrcrow server is running. Build the web client with `trunk build` \
         in crates/sdrcrow-web and pass --web-root, or rebuild the server \
         with the embed-web feature."
    })
}

#[cfg(test)]
mod proxy_prefix_tests {
    use super::strip_proxy_prefix;

    /// #736 added a static JS import below snippets/. Flattening it to
    /// /inline0.js makes module evaluation fail before WASM starts.
    #[test]
    fn wasm_bindgen_snippets_keep_their_directory() {
        for prefix in ["", "/sdrcrow", "/shack/sdr", "/snippets/proxy"] {
            let asset = "/snippets/sdrcrow-ui-deadbeef/inline0.js";
            let path = format!("{prefix}{asset}");
            let resolved = strip_proxy_prefix(&path).unwrap_or_else(|| path.clone());
            assert_eq!(resolved, asset, "{path}");
        }
    }

    /// Exercise the actual middleware and file response, not only the string
    /// helper. The JS body must arrive, including through a proxy prefix.
    #[tokio::test]
    async fn a_snippet_import_reaches_the_static_handler() {
        use axum::{
            Router,
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use tower::{Layer, ServiceExt};

        let root = std::env::temp_dir().join(format!("sdrcrow-snippets-{}", std::process::id()));
        let folder = root.join("snippets/sdrcrow-ui-regression");
        std::fs::create_dir_all(&folder).unwrap();
        let script = b"export const ready = true;";
        std::fs::write(folder.join("inline0.js"), script).unwrap();
        let app = super::add_static_routes(Router::new(), Some(root.clone()));
        let app = axum::middleware::from_fn(super::strip_prefix_layer).layer(app);
        for prefix in ["", "/sdrcrow", "/shack/sdr", "/snippets/proxy"] {
            let path = format!("{prefix}/snippets/sdrcrow-ui-regression/inline0.js?version=1");
            let response = app
                .clone()
                .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert!(response.headers()["content-type"].to_str().unwrap().contains("javascript"));
            assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap().as_ref(), script);
        }
        std::fs::remove_file(folder.join("inline0.js")).unwrap();
        std::fs::remove_dir(folder).unwrap();
        std::fs::remove_dir(root.join("snippets")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    /// A station reached directly is left entirely alone: every path it can be
    /// asked for already means what it says.
    #[test]
    fn nothing_in_front_means_nothing_to_strip() {
        for path in [
            "/",
            "/ws",
            "/ws/0",
            "/ws/12",
            "/radios",
            "/solar-ws",
            "/index.html",
            "/aircraft-info/484006",
        ] {
            assert_eq!(strip_proxy_prefix(path), None, "{path}");
        }
    }

    /// Behind a proxy that forwards its prefix — Caddy's plain `reverse_proxy`
    /// — every one of those arrives with the prefix still on it, and every one
    /// used to be answered with "not found" (issue #241).
    #[test]
    fn a_prefix_comes_off_the_endpoints_and_the_files() {
        let strip = |p: &str| strip_proxy_prefix(p).unwrap_or_else(|| panic!("{p} was left alone"));
        assert_eq!(strip("/sdrcrow/"), "/");
        assert_eq!(strip("/sdrcrow/index.html"), "/index.html");
        assert_eq!(strip("/sdrcrow/sdrcrow-web-abc123_bg.wasm"), "/sdrcrow-web-abc123_bg.wasm");
        assert_eq!(strip("/sdrcrow/ws"), "/ws");
        assert_eq!(strip("/sdrcrow/ws/2"), "/ws/2");
        assert_eq!(strip("/sdrcrow/solar-ws"), "/solar-ws");
        assert_eq!(strip("/sdrcrow/radios"), "/radios");
        assert_eq!(strip("/sdrcrow/aircraft-info/484006"), "/aircraft-info/484006");
        assert_eq!(strip("/shack/sdr/aircraft-info/4ca1fa"), "/aircraft-info/4ca1fa");
        // More than one level deep is the same answer: the client's dist is
        // flat, so anything above the file is somebody's routing.
        assert_eq!(strip("/shack/sdr/ws/1"), "/ws/1");
        assert_eq!(strip("/shack/sdr/audio_bridge.js"), "/audio_bridge.js");
    }

    /// `/ws/<id>` is a number, and only a number: `/ws/latest` is a file called
    /// `latest` somewhere, not radio number nothing.
    #[test]
    fn only_a_number_names_a_radio() {
        assert_eq!(strip_proxy_prefix("/ws/latest"), Some("/latest".to_string()));
        assert_eq!(strip_proxy_prefix("/sdrcrow/ws/latest"), Some("/latest".to_string()));
        // …and the real one still resolves through a prefix that is itself /ws.
        assert_eq!(strip_proxy_prefix("/ws/ws/3"), Some("/ws/3".to_string()));
    }

    /// The browser's file import posts to a two-level path. It is an endpoint,
    /// not "a file called `import` under a prefix": it was rewritten to
    /// `/import` and answered with the station's own web page.
    #[test]
    fn the_schedule_import_is_an_endpoint_not_a_file() {
        assert_eq!(strip_proxy_prefix("/broadcast-schedule"), None);
        assert_eq!(strip_proxy_prefix("/broadcast-schedule/import"), None);
        assert_eq!(
            strip_proxy_prefix("/sdrcrow/broadcast-schedule/import"),
            Some("/broadcast-schedule/import".to_string())
        );
    }

    /// The picture of the open card is an endpoint too, behind any prefix.
    #[test]
    fn the_aircraft_photo_survives_a_proxy_prefix() {
        assert_eq!(strip_proxy_prefix("/aircraft-photo/484006"), None);
        assert_eq!(strip_proxy_prefix("/aircraft-photo"), None);
        assert_eq!(
            strip_proxy_prefix("/sdrcrow/aircraft-photo/484006"),
            Some("/aircraft-photo/484006".to_string())
        );
        assert_eq!(
            strip_proxy_prefix("/shack/sdr/aircraft-photo"),
            Some("/aircraft-photo".to_string())
        );
    }

    /// `/aircraft-info/` names a question and only one: nothing under it, and
    /// nothing at all is not a question.
    #[test]
    fn the_aircraft_question_is_one_segment_after_its_name() {
        assert_eq!(strip_proxy_prefix("/aircraft-info/484006"), None);
        assert_eq!(
            strip_proxy_prefix("/aircraft-info/zz-not-hex"),
            None,
            "refused by the endpoint, not the router"
        );
        assert_ne!(strip_proxy_prefix("/aircraft-info/"), None, "no question, no endpoint");
        assert_ne!(strip_proxy_prefix("/aircraft-info/484006/x"), None);
    }

    /// `/aircraft-history` is the list and `/aircraft-history/<icao>` one
    /// aircraft: both are endpoints, whatever a reverse proxy left in front.
    #[test]
    fn the_export_endpoint_is_recognised_at_the_end_of_a_prefix() {
        assert_eq!(strip_proxy_prefix("/aircraft-export"), None);
        assert_eq!(
            strip_proxy_prefix("/shack/sdr/aircraft-export"),
            Some("/aircraft-export".to_string())
        );
        assert_ne!(strip_proxy_prefix("/aircraft-export/x"), None, "it takes no address");
    }

    #[test]
    fn the_watch_endpoint_is_recognised_at_the_end_of_a_prefix() {
        assert_eq!(strip_proxy_prefix("/aircraft-watch"), None);
        assert_eq!(
            strip_proxy_prefix("/shack/sdr/aircraft-watch"),
            Some("/aircraft-watch".to_string())
        );
        assert_ne!(strip_proxy_prefix("/aircraft-watch/x"), None, "it takes no address");
    }

    #[test]
    fn the_history_endpoints_are_recognised_at_the_end_of_a_prefix() {
        assert_eq!(strip_proxy_prefix("/aircraft-history"), None);
        assert_eq!(strip_proxy_prefix("/aircraft-history/484006"), None);
        assert_eq!(
            strip_proxy_prefix("/sdrcrow/aircraft-history"),
            Some("/aircraft-history".to_string())
        );
        assert_eq!(
            strip_proxy_prefix("/shack/sdr/aircraft-history/4ca1fa"),
            Some("/aircraft-history/4ca1fa".to_string())
        );
        assert_ne!(strip_proxy_prefix("/aircraft-history/"), None, "no address, no endpoint");
        assert_ne!(strip_proxy_prefix("/aircraft-history/484006/x"), None);
    }
}

#[cfg(test)]
mod cache_policy_tests {
    use super::cache_policy_for;

    /// The fingerprinted bundle is immutable (a new build is a new URL), and
    /// everything that keeps a fixed name is never stored — a stale copy of
    /// `index.html` or a hand-written JS beside a fresh bundle is exactly the
    /// client-fails-to-start shape this policy exists to prevent.
    #[test]
    fn the_bundle_is_immutable_and_the_fixed_names_are_never_stored() {
        assert_eq!(cache_policy_for("/index.html"), "no-store");
        assert_eq!(cache_policy_for("/"), "no-store");
        assert_eq!(cache_policy_for("/audio_bridge.js"), "no-store");
        assert_eq!(cache_policy_for("/pcm_worklet.js"), "no-store");
        assert_eq!(cache_policy_for("/wake_lock.js"), "no-store");
        assert_eq!(cache_policy_for("/ws_arraybuffer.js"), "no-store");
        assert_eq!(cache_policy_for("/manifest.json"), "no-store");
        assert_eq!(cache_policy_for("/sdrcrow-192.png"), "no-store");
        assert_eq!(
            cache_policy_for("/sdrcrow-web-9a78ba26f0438e5a_bg.wasm"),
            "max-age=31536000, immutable"
        );
        assert_eq!(
            cache_policy_for("/sdrcrow-web-9a78ba26f0438e5a.js"),
            "max-age=31536000, immutable"
        );
    }

    /// A reverse-proxy prefix does not change the answer: the decision is made
    /// on the last path segment, which is the file name either way.
    #[test]
    fn a_proxy_prefix_does_not_change_the_answer() {
        assert_eq!(
            cache_policy_for("/sdrcrow/sdrcrow-web-abc123.js"),
            "max-age=31536000, immutable"
        );
        assert_eq!(cache_policy_for("/shack/sdr/index.html"), "no-store");
    }
}

#[cfg(all(test, feature = "embed-web"))]
mod asset_name_tests {
    use super::asset_name;

    /// A directory is the client's page, and so is a bare prefix with no
    /// trailing slash — which is what a browser asks for when somebody types
    /// `https://host/sdrcrow` without one.
    #[test]
    fn a_directory_is_the_page() {
        assert_eq!(asset_name("/"), "index.html");
        assert_eq!(asset_name(""), "index.html");
        assert_eq!(asset_name("/sdrcrow/"), "index.html");
        assert_eq!(asset_name("/sdrcrow"), "index.html");
    }

    /// A file asked for by name is answered by name, so a bundle that really
    /// is missing says so rather than handing the browser HTML to run as
    /// JavaScript.
    #[test]
    fn a_file_is_a_file() {
        assert_eq!(asset_name("/index.html"), "index.html");
        assert_eq!(asset_name("/audio_bridge.js"), "audio_bridge.js");
        assert_eq!(asset_name("/sdrcrow-web-abc_bg.wasm"), "sdrcrow-web-abc_bg.wasm");
    }
}

#[cfg(test)]
mod wide_lane_tests {
    use super::forget_wide_lane;
    use sdrcrow_types::SpectrumFrame;
    use tokio::sync::watch;

    fn frame(seq: u32) -> SpectrumFrame {
        SpectrumFrame {
            seq,
            center_hz: 7_074_000.0,
            span_hz: 1_875_000.0,
            db_floor: -100.0,
            db_ceil: -20.0,
            bins: vec![10; 16],
            rows: Vec::new(),
            rows_clocked: false,
        }
    }

    /// A KiwiSDR's strip was kept for late joiners and never emptied: after the
    /// Kiwi was detached, every client that connected got its frozen band back.
    #[test]
    fn a_swapped_front_end_leaves_no_full_band_frame_for_late_clients() {
        let (mut input, mut out) = triple_buffer::triple_buffer(&frame(0));
        let (tx, rx) = watch::channel(None);

        // The old front end's last frame, as `pump` stores it.
        input.write(frame(7));
        assert!(out.update());
        tx.send_replace(Some(out.output_buffer().clone()));
        // A second one still queued in the engine's buffer when the swap came.
        input.write(frame(8));

        forget_wide_lane(&mut out, &tx);

        assert!(rx.borrow().is_none(), "a client joining now must be sent no strip");
        assert!(!out.update(), "the queued frame of the old front end must not come back");
    }
}
