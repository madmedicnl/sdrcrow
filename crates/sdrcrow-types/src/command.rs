use serde::{Deserialize, Serialize};

use crate::{
    AgcMode, Band, DigiConfig, Direction, ImageKind, LoginTarget, Mode, NetworkConfig, NrLevel,
    QsoStep, RadioConfig, RigctldConfig, RotatorConfig, RxId, SatConfig, SatLockConfig,
    SkimmerSettings, SpectrumConfig, SstvMode, TciServerConfig, TxEqState, UploadTarget, Vfo,
    WsjtxConfig,
};

/// The single control vocabulary. The GUI, the WebSocket protocol, and the
/// future TCI server all speak `Command`; the DSP engine is its only consumer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Command {
    // VFO / tuning
    /// Put the dial here: the frequency readout, a keypad entry, a band or
    /// memory recall, a spot from the list, an external controller. On a rig
    /// that is its own front end this moves the radio. [`Command::TuneInSpan`]
    /// (the panadapter's gestures) now does exactly the same — see there for
    /// why its exemption was retired.
    SetVfo {
        vfo: Vfo,
        hz: f64,
    },
    SelectVfo(Vfo),
    SwapVfos,
    CopyAtoB,
    SetSplit(bool),
    SetCenter(f64),
    SetSampleRate(f64),
    /// Decimate the raw IQ by this power of two before the receiver sees it,
    /// trading span for processing gain and CPU. `1` turns it off.
    ///
    /// The engine rounds down to a power of two and clamps to what the device
    /// rate can carry (see [`crate::max_decimation`]), so a client may send any
    /// factor and get the nearest one it can actually have.
    SetDecimation(u32),
    /// Engine applies band-stack recall (or the band default entry).
    SetBand(Band),

    // Receiver settings
    SetMode {
        rx: RxId,
        mode: Mode,
    },
    SetFilter {
        rx: RxId,
        lo: f32,
        hi: f32,
    },
    SetAgc {
        rx: RxId,
        agc: AgcMode,
    },
    SetAgcMaxGain {
        rx: RxId,
        db: f32,
    },
    /// Fixed audio gain used while the AGC is off.
    SetManualGain {
        rx: RxId,
        db: f32,
    },
    SetVolume {
        rx: RxId,
        v: f32,
    },
    SetMute {
        rx: RxId,
        muted: bool,
    },
    /// Squelch threshold in dBFS ([`crate::SQUELCH_OPEN_DB`] = open).
    SetSquelch {
        rx: RxId,
        db: f32,
    },
    SetNoiseBlanker(bool),
    /// Audio noise reduction for a receiver: which engine, and how hard. A host
    /// that cannot run the engine asked for answers with the one it can.
    SetNoiseReduction {
        rx: RxId,
        level: NrLevel,
    },
    /// Adaptive auto-notch (constant-tone canceller) for a receiver.
    SetAutoNotch {
        rx: RxId,
        on: bool,
    },
    SetSubRx(bool),
    /// Park the sub receiver on an absolute frequency. The engine clamps it to
    /// the device passband — the sub is a DDC on the same IQ stream as the main
    /// receiver, so it can only reach what the hardware is already receiving.
    SetSubRxFreq(f64),
    SetRit {
        enabled: bool,
        hz: i32,
    },
    SetXit {
        enabled: bool,
        hz: i32,
    },
    /// Start (`true`) or stop (`false`) recording both sides of the QSO (RX
    /// left, TX right) to a file — see [`crate::RecordingFormat`] for the
    /// format. The engine names the file (date/time/frequency/mode) and stores
    /// it in the user's music directory (or the config dir as a fallback).
    SetRecording(bool),
    /// Whether the *next* recording mixes RX/TX down to a single channel
    /// instead of splitting them left/right. No effect on a recording already
    /// in progress.
    SetRecordingMono(bool),

    // Transmit
    SetPtt(bool),
    SetTune(bool),
    /// Arm or disarm the SWR guard and set the ratio it trips at.
    ///
    /// The engine clamps `limit`; see [`crate::TxState::swr_limit`].
    SetSwrGuard {
        enabled: bool,
        limit: f32,
    },
    /// Acknowledge a tripped SWR guard and allow transmit again.
    ///
    /// Deliberately its own command rather than a side effect of the next
    /// key-up: the operator confirming they have looked at the antenna is the
    /// entire point of latching, and a latch any old PTT press clears is not a
    /// latch.
    ClearSwrTrip,
    SetTxDrive(f32),
    SetTuneDrive(f32),
    SetMicGain(f32),
    /// Whole new state for the transmit parametric EQ (voice modes only),
    /// sent as a full snapshot on every band/enable change, the same
    /// "always whole, never a delta" way [`crate::RadioState`] itself is
    /// broadcast.
    SetTxEq(TxEqState),

    // Voice keyer (10 recorded messages; see [`crate::VoiceStatus`])
    /// Start recording the microphone into a slot (`Some`), or stop and store
    /// what has been recorded (`None`). Refused while transmitting.
    VoiceRecord(Option<u8>),
    /// Transmit a recorded message (`Some`), or stop one in progress (`None`).
    /// The engine keys the transmitter itself and unkeys at the end of the
    /// message. In RADE the recording is fed to the codec in place of the
    /// microphone; in the other digital modes the keyer is refused.
    VoicePlay(Option<u8>),
    /// Listen to a recorded message through the speakers without transmitting
    /// (`Some`), or stop the monitor (`None`). Refused while transmitting.
    VoicePreview(Option<u8>),
    /// Erase a slot's recording.
    VoiceClear(u8),
    /// Rename a slot (the label the UI and the bindings editor show).
    VoiceRename {
        slot: u8,
        name: String,
    },

    // Hardware
    SetGain {
        dir: Direction,
        element: String,
        db: f64,
    },
    SetAntenna {
        dir: Direction,
        name: String,
    },
    /// Write one driver-specific setting on a SoapySDR device, by the key the
    /// device published for it. Applied to the running radio; persisting it is
    /// a separate `SetRadioConfig`, because an operator trying a switch out is
    /// not the same act as choosing to keep it.
    SetDeviceSetting {
        key: String,
        value: String,
    },

    // Memories
    StoreMemory {
        name: String,
    },
    RecallMemory(u32),
    DeleteMemory(u32),

    // Display
    SetSpectrumCfg(SpectrumConfig),
    /// The window the operator can actually see on the waterfall, in absolute
    /// Hz — `None` for "everything the skim window covers".
    ///
    /// Distinct from [`SpectrumConfig::viewport`], which is deliberately padded
    /// with slack so panning does not force a reconfiguration that would clear
    /// the waterfall history. This one is the real on-screen span, and it is
    /// what decides which signals the skimmers spend time decoding.
    SetSkimmerView(Option<(f64, f64)>),

    // Digital modes (FT8/FT4)
    SetDigiConfig(DigiConfig),
    /// Set our transmit tone offset within the passband (Hz).
    SetDigiAudioFreq(f32),
    /// Start calling CQ.
    DigiCallCq,
    /// Begin a QSO with a decoded station. `wait_for_cq` holds transmission
    /// until the station calls CQ (or calls us) — set when replying to a decode
    /// that is neither a CQ nor addressed to us, so we don't jump into an
    /// exchange already in progress.
    DigiStartQso {
        from: String,
        grid: Option<String>,
        snr: i16,
        audio_hz: f32,
        #[serde(default)]
        wait_for_cq: bool,
    },
    /// FT8/FT4: jump the exchange to this step, choosing by hand which message
    /// goes out next (WSJT-X's Tx1–Tx6). Steps that address a station are
    /// ignored when none is being worked.
    DigiSetStep(QsoStep),
    /// FT8/FT4: send this message verbatim in the next transmit slot, then
    /// carry on with the exchange. Empty text cancels one queued but unsent.
    DigiSendText(String),
    /// FT8/FT4: mark a station to work. Queued stations are taken in order, the
    /// next one starting as soon as the sequencer is free — so a run of callers
    /// can be marked in one pass over a busy slot and then worked hands-off.
    /// Adding a station already queued moves it to the end.
    DigiQueueAdd {
        from: String,
        grid: Option<String>,
        snr: i16,
        audio_hz: f32,
        /// Hold until they call CQ, as [`Command::DigiStartQso`] does.
        #[serde(default)]
        wait_for_cq: bool,
    },
    /// FT8/FT4: drop a station from the call queue. An empty callsign clears it.
    DigiQueueRemove(String),
    /// Gracefully stop the QSO sequence (finish the current burst, then idle).
    DigiStopQso,
    /// Abort any in-progress transmission immediately.
    DigiAbortTx,
    /// Continuous keyboard modes (PSK/RTTY): set the full outgoing text buffer.
    /// The engine keeps already-sent characters and streams the rest.
    DigiTxText(String),
    /// Continuous keyboard modes: enter (true) or leave (false) transmit.
    DigiTxActive(bool),
    /// CW: use the PC keyboard as a straight key (issue #322) — engage (true)
    /// or leave (false) the mode. Typed text is keyed to its timing queue; a
    /// straight key cannot be a queue, so this hands the whole keyer over to
    /// [`Command::CwKey`]. Refused (harmlessly) where the rig keys itself from
    /// text and a hand keyed into its sound card would go nowhere.
    CwStraight(bool),
    /// CW, with the straight key engaged: the key's position — down (true)
    /// while a key is held, up (false) when it is released. Sent on each
    /// change, never per frame: a held key is one press, and a repeat of down
    /// from a stale frame would be a dit inside whatever the operator is
    /// sending.
    CwKey(bool),
    /// Empty the received-text window: the decoded stream of a keyboard mode,
    /// the packet monitor, the JS8 conversation. Only what has been copied goes
    /// — nothing about the receiver or an over in progress changes, so this is
    /// safe to press mid-QSO to start a fresh page.
    DigiClearRx,
    /// SSTV: select the mode (also sizes the TX image). `None` = Auto — the RX
    /// auto-detects the mode and TX defaults to Martin 1.
    SstvSetMode(Option<SstvMode>),
    /// SSTV: transmit a composed image (PNG bytes) in the given mode. Keying
    /// starts immediately; `DigiAbortTx` stops it.
    SstvTx {
        mode: SstvMode,
        png: Vec<u8>,
    },
    /// Weather fax: begin a picture now, without waiting for a start tone.
    /// The usual way to catch a chart that was already running when you tuned.
    WefaxStart,
    /// Weather fax: end the picture in progress, keeping what has arrived.
    WefaxStop,
    /// Weather fax: shift the line alignment by whole pixels. Positive moves
    /// the picture right.
    WefaxNudge(i32),
    /// FSQ image: transmit a picture (PNG bytes; the engine grayscales/scales it).
    DigiImageTx {
        png: Vec<u8>,
    },
    /// RIFP: transmit a composed image (PNG bytes). The engine quantises it to
    /// the configured grayscale depth, encodes it as the configured
    /// content-encoding, and sends manifest + data + end frames. Keying starts
    /// immediately; `DigiAbortTx` stops it.
    RifpTx {
        png: Vec<u8>,
    },
    /// RIFP: drop an incomplete incoming session by its 16-hex-digit ID, or
    /// every session when the string is empty.
    RifpDropSession(String),

    // Skimmers
    /// Set which skimmers (CW / PSK / RTTY) run and how hard each squelches.
    SetSkimmerConfig(SkimmerSettings),

    // Network cockpit: spot feeds, lookups, uploads.
    /// Apply (and persist) the network-feature configuration: (re)connect the
    /// DX cluster, (dis)arm the POTA/SOTA/PSK feeds, and store credentials.
    SetNetworkConfig(NetworkConfig),
    /// Check one logging service's credentials, without logging anything.
    ///
    /// Tests the APPLIED network config, so a dialog with unsaved edits sends
    /// [`Command::SetNetworkConfig`] immediately before this one. The answer
    /// comes back as [`crate::RadioEvent::LoginTest`].
    TestLogin(LoginTarget),
    /// The operator's current dial frequency, so band-scoped feeds (PSK
    /// Reporter) can query the right slice. Sent by the engine on VFO change.
    SpotDialHint(f64),
    /// Look up a callsign via the configured provider; the result comes back as
    /// [`crate::RadioEvent::CallsignResult`].
    LookupCallsign {
        call: String,
    },
    /// Upload one QSO's ADIF to the given targets; each result comes back as
    /// [`crate::RadioEvent::Upload`].
    UploadQso {
        qso_id: u64,
        adif: String,
        targets: Vec<UploadTarget>,
    },
    /// Download QSL confirmations from LoTW/eQSL and return the parsed
    /// confirmation records as [`crate::RadioEvent::Confirmations`].
    SyncConfirmations,

    /// Apply (and persist) the built-in TCI server configuration: bind, rebind
    /// or stop the listener that third-party TCI clients connect to. The result
    /// comes back as [`crate::RadioEvent::TciServerStatus`].
    SetTciServerConfig(TciServerConfig),

    /// Apply (and persist) the built-in Hamlib rigctld server configuration:
    /// bind, rebind or stop the listener that "NET rigctl" clients (WSJT-X,
    /// fldigi, N1MM, GPredict, …) connect to. The result comes back as
    /// [`crate::RadioEvent::RigctldStatus`].
    SetRigctldConfig(RigctldConfig),
    /// Apply (and persist) the WSJT-X UDP broadcast configuration: start, retarget
    /// or stop the datagram stream that GridTracker, JTAlert, N1MM+ and Log4OM
    /// listen to. Output only — nothing arrives on that socket.
    SetWsjtxConfig(WsjtxConfig),

    /// Allow WFM broadcast stereo on a receiver. `false` forces mono even when
    /// the 19 kHz pilot is locked — worth having for a noisy station, since the
    /// difference channel carries far more noise than the sum. No effect on any
    /// other mode. Appended rather than filed next to the other per-RX audio
    /// commands: postcard numbers variants by position.
    SetWfmStereo {
        rx: RxId,
        on: bool,
    },

    // Transmit-image presets and the received-picture stores. Appended for the
    // usual reason: postcard numbers variants by position.
    /// Store a picture in transmit preset `slot`, from the raw bytes of a
    /// picked file (PNG or JPEG). The engine scales the long edge down to
    /// [`crate::IMAGE_SOURCE_MAX_EDGE`] and keeps a PNG of that, so the store
    /// never holds a phone camera's forty megapixels and every client composes
    /// from identical pixels. The result comes back as
    /// [`crate::RadioEvent::ImagePresets`]; an upload that is too big or is not
    /// a picture is refused with a [`crate::RadioEvent::Notice`].
    ImageSetSlot {
        slot: u8,
        bytes: Vec<u8>,
    },
    /// Empty a preset's picture. The overlay message is the operator's text and
    /// stays — clearing a picture is replacing it, not forgetting what it said.
    ImageClearSlot(u8),
    /// Set the text composited over a preset's picture.
    ImageSetMessage {
        slot: u8,
        message: String,
    },
    /// Ask for a preset's stored source picture; the answer is
    /// [`crate::RadioEvent::ImageSlotSource`]. Requested lazily and cached
    /// against the slot's version: composition happens client-side, so the
    /// pixels only have to cross once per picture, not once per keystroke.
    ImageGetSlot(u8),
    /// List a received store, newest first: `count` entries (capped at
    /// [`crate::IMAGE_PAGE_MAX`]) starting at `offset`. Answered with
    /// [`crate::RadioEvent::ImageListing`].
    ImageList {
        kind: ImageKind,
        offset: u32,
        count: u32,
    },
    /// Fetch one received picture at full size, by the name a listing gave.
    /// Answered with [`crate::RadioEvent::ImageFile`].
    ImageGet {
        kind: ImageKind,
        name: String,
    },

    // The operator's satellite additions. Appended for the usual reason:
    // postcard numbers variants by position.
    /// Apply (and persist) the satellite configuration: pasted element sets,
    /// subscribed listings and frequency overrides. Answered with a fresh
    /// [`crate::RadioEvent::StationConfig`] and, since the subscription list
    /// may have changed, a fresh [`crate::RadioEvent::TleSubStatus`].
    ///
    /// It rides the engine rather than being written client-side because the
    /// tracker's listings are fetched — and cached — on the machine the engine
    /// runs on, which is the only one a browser client can reach.
    SetSatConfig(SatConfig),
    /// Re-fetch every enabled TLE subscription now, rather than waiting for the
    /// six-hourly cadence (the settings dialog's UPDATE NOW). One HTTPS round
    /// trip per subscription, off the engine thread; the outcome comes back as
    /// [`crate::RadioEvent::TleSubStatus`].
    RefreshTleSubs,

    // Culling a received store. Appended for the usual reason: postcard numbers
    // variants by position.
    /// Delete one received picture, by the name a listing gave it.
    ///
    /// The file goes, on the machine the radio is plugged into — a store fills
    /// up with noise-only frames and half-decoded charts, and the alternative is
    /// walking over to that machine with a file manager. The name is sanitised
    /// and resolved inside the store exactly as [`Command::ImageGet`]'s is: it
    /// arrives over a socket nothing authenticates and ends up at
    /// `std::fs::remove_file`, which is the one place in this program where
    /// getting that wrong costs something that cannot be got back.
    ///
    /// Answered with [`crate::RadioEvent::ImageDeleted`] to *every* attached
    /// client, since a picture that has gone is gone from all of their galleries;
    /// a delete that fails becomes a [`crate::RadioEvent::Notice`] instead.
    ImageDelete {
        kind: ImageKind,
        name: String,
    },

    /// Require a CTCSS tone or DCS code before the audio gate opens on this
    /// receiver, or `None` for plain carrier squelch. NFM only. Appended for the
    /// usual reason: postcard numbers variants by position.
    SetToneSquelch {
        rx: RxId,
        tone: Option<crate::SubTone>,
    },

    // Scanning. Appended for the usual reason: postcard numbers variants by
    // position.
    /// Apply (and persist) the scanner settings. Echoed back to every client as
    /// [`crate::RadioEvent::Scanner`], the way memories are.
    SetScannerConfig(crate::ScannerConfig),
    /// Start or stop scanning. A scan also stops on its own if the operator
    /// tunes, changes band, recalls a memory or transmits.
    SetScanning(bool),
    /// Leave the channel the scan stopped on and carry on now.
    ScanNext,
    /// Leave it and don't stop here again: adds the memory to the skip list, or
    /// the frequency to the range scan's.
    ScanSkip,

    /// Attenuate receiver audio to `gain` (0.0..=1.0) while a local spoken
    /// announcement plays, and back to 1.0 when it finishes. Appended for the
    /// usual reason: postcard numbers variants by position.
    ///
    /// The speaker path only — the recording tap is left alone, so a duck never
    /// appears in an MP3. It does reach anyone listening remotely, since they
    /// tap the same mixer; the client therefore sends this only when it owns
    /// the engine rather than when it is somebody else's remote.
    SetAudioDuck(f32),

    // Memory folders. Appended for the usual reason: postcard numbers variants
    // by position.
    /// Create a folder in the memory list. Echoed back to every client as
    /// [`crate::RadioEvent::MemoryFolders`], the way memories are.
    CreateMemoryFolder {
        name: String,
    },
    /// Rename a folder.
    RenameMemoryFolder {
        id: u32,
        name: String,
    },
    /// Delete a folder. The memories filed under it move back to the top
    /// level — deleting a folder is never a way to delete a memory.
    DeleteMemoryFolder(u32),
    /// File a memory under a folder (`Some`), or back at the top level
    /// (`None`). Refused for a folder id that doesn't exist.
    MoveMemoryToFolder {
        id: u32,
        folder: Option<u32>,
    },

    // The satellite lock. Appended for the usual reason: postcard numbers
    // variants by position.
    /// Lock onto a satellite (`Some`) or release the lock (`None`). While
    /// locked the engine propagates the orbit, applies Doppler to the signal
    /// path, derives the uplink from the transponder mapping, and answers with
    /// a stream of [`crate::RadioEvent::SatTrack`]. Boxed because the config
    /// carries strings and every other variant would otherwise pay for them.
    SetSatLock(Option<Box<SatLockConfig>>),
    /// Configure the rotctld client a lock steers the antenna through.
    /// Persisted engine-side and echoed to every client in the
    /// [`crate::RadioEvent::StationConfig`] bundle, like the servers.
    SetRotatorConfig(RotatorConfig),

    /// Set the station's ITU / IARU region, which decides every band edge and
    /// sub-segment. Persisted to `config.toml` engine-side and echoed to every
    /// client in the [`crate::RadioEvent::StationConfig`] bundle. Appended for
    /// the usual reason: postcard numbers variants by position.
    ///
    /// Station-wide rather than per-radio: a second radio at the same desk is
    /// on the same continent as the first.
    SetRegion(crate::Region),

    /// Set the station's CB channel plan — which country's 27 MHz channels the
    /// dial reads in. Persisted engine-side and echoed to every client in the
    /// [`crate::RadioEvent::StationConfig`] bundle, like [`Command::SetRegion`].
    /// Appended for the usual reason: postcard numbers variants by position.
    SetCbPlan(crate::CbPlan),

    /// Re-read `bandplan.json` from the engine's config directory and adopt it.
    ///
    /// The band plan is a file the operator edits in a text editor, so the
    /// alternative to this is restarting the program after every correction.
    /// Answered with a fresh [`crate::RadioEvent::StationConfig`] carrying the
    /// plan that was actually loaded — which is the built-in one if the file
    /// would not parse, and the loader says so through a
    /// [`crate::RadioEvent::Notice`].
    ReloadBandPlan,

    /// The engine host's `radio.json`, as edited by whoever is driving this
    /// radio. Appended for the usual reason: postcard numbers variants by
    /// position.
    ///
    /// The engine owns the file — it is in *its* config directory, not the
    /// screen's — so it does the writing, and echoes the result back as
    /// [`crate::RadioEvent::RadioConfig`]. That is what lets an operator away
    /// from the shack reach the settings only the device itself has: an
    /// RTL-SDR's AGC mode, its ppm correction, its bias tee. Those ride
    /// [`Command::SetGain`] pseudo-elements to the running device, but the
    /// figure that survives a restart lives here.
    ///
    /// `reopen` rebuilds the front end afterwards. The settings that are fixed
    /// when a device is opened — sample rate, addresses, sound cards — need it;
    /// the ones that apply as you move them do not. One command rather than a
    /// save and a separate reopen, so the two cannot arrive out of order and
    /// rebuild the device from the config it had a moment ago.
    ///
    /// Boxed: `RadioConfig` carries every backend's settings at once, and every
    /// other variant here would otherwise be as large as the biggest of them.
    SetRadioConfig {
        cfg: Box<RadioConfig>,
        reopen: bool,
    },

    // ── Winlink radio email ──
    //
    // The mailbox lives on the machine with the radio and is read lazily,
    // exactly like the picture store: a listing carries metadata, a fetch
    // carries one message. Appended for the usual reason — postcard numbers
    // variants by position.
    /// Run a forwarding session now. Answered by
    /// [`crate::RadioEvent::WinlinkStatus`] when it finishes; refused there too
    /// if one is already running.
    WinlinkConnect,
    /// Stop the forwarding session in progress. Cooperative: the link is torn
    /// down properly and whatever already arrived is still filed.
    WinlinkAbort,
    /// Packet: send one UNPROTO identification frame now. Still subject to
    /// CSMA — the operator asks for the channel, they do not take it.
    PacketBeacon,
    /// One page of a mail folder, newest first: `count` entries (capped at
    /// [`crate::MAIL_PAGE_MAX`]) from `offset`. Answered with
    /// [`crate::RadioEvent::MailListing`].
    MailList {
        folder: crate::MailFolder,
        offset: u32,
        count: u32,
    },
    /// Fetch one message with its attachments, by the id a listing gave.
    /// Answered with [`crate::RadioEvent::MailMessage`].
    MailGet {
        folder: crate::MailFolder,
        mid: String,
    },
    /// File a composed message in the outbox. The MID and date are minted by
    /// the engine, not the client: a duplicate MID is rejected by the CMS, and
    /// a client cannot guarantee uniqueness. Answered with
    /// [`crate::RadioEvent::MailSaved`].
    MailCompose(Box<crate::MailDraft>),
    /// Delete a message. Like the picture store's delete, this arrives over a
    /// socket nothing authenticates and ends at `remove_file`, so the id is
    /// validated against an allow-list before it names a path.
    MailDelete {
        folder: crate::MailFolder,
        mid: String,
    },
    /// Move a message between folders.
    MailMove {
        from: crate::MailFolder,
        to: crate::MailFolder,
        mid: String,
    },
    /// Tune from the panadapter's own gestures (a click, a spot box) as
    /// against [`Command::SetVfo`], which is the dial. The engine answers both
    /// identically; the discriminant survives because protocol v62 put it on
    /// the wire.
    ///
    /// On an SDR the window is a resource worth keeping, so the hardware only
    /// retunes when the VFO would leave the span, whichever command asked. On
    /// a rig that *is* the front end — a transceiver whose I/Q output feeds a
    /// sound card, an Icom sending its 12 kHz IF — the dial and the centre of
    /// what we capture are one synthesiser, and both commands move it. A click
    /// used to be exempt there, on the theory that a signal already inside the
    /// captured span needs no retune, until a field report (a Kenwood on its
    /// I/Q output) showed what the exemption costs: the rig's readout
    /// disagreeing with ours, its next frequency report snapping ours back —
    /// and any over the engine does not key itself, CW sent as text to the
    /// rig's own keyer or a microphone keyed at the radio, transmitting on the
    /// dial the click left behind.
    TuneInSpan {
        vfo: Vfo,
        hz: f64,
    },
    /// Which ISM decoders run and how hard they squelch. The engine persists this
    /// and echoes it back in [`crate::RadioState`], so there is no apply step.
    SetIsmConfig(crate::IsmSettings),

    /// Re-read `rtl433_flex.conf` and restart the rtl_433 decoders on it.
    /// Appended for the usual reason: postcard numbers variants by position.
    ///
    /// The operator's decoder file is edited outside sdrcrow, so nothing else
    /// notices it changed — the same reason [`Command::ReloadBandPlan`] exists.
    /// The device table survives: adding a decoder should not cost somebody the
    /// sensors already on screen. Whatever the file had to say comes back as a
    /// [`crate::RadioEvent::Notice`] and in the ISM status.
    ReloadIsmDecoders,

    /// Rebuild the front end from the persisted radio configuration, without
    /// writing anything to it. Appended for the usual reason: postcard numbers
    /// variants by position.
    ///
    /// What [`Command::SetRadioConfig`]'s `reopen` does, for the caller that
    /// has nothing to save — a station switching one of its radios on or off.
    /// The switch is a line in the station's *roster*, not in this radio's
    /// configuration, and the factory that opens the interface reads it: so
    /// all that is left is to ask the engine to run the factory again, which
    /// is exactly this.
    ReopenSource,

    /// Edit a stored memory in place. Appended for the usual reason: postcard
    /// numbers variants by position.
    ///
    /// Correcting a typo in a name, or a frequency that has moved, used to
    /// mean deleting the channel and storing it again — which takes the
    /// operator to the frequency first, loses the channel's place in the list
    /// and its folder with it, and does not scale past a handful of memories.
    ///
    /// The filter is not here: it is the mode's, and the engine gives the
    /// channel the new mode's default whenever the mode (or the sideband that
    /// mode rides at the new dial) changes, and otherwise leaves the passband
    /// the operator stored. Neither is the folder — filing is
    /// [`Command::MoveMemoryToFolder`], which is the drag in the list, and one
    /// act should have one command. An empty name is ignored rather than
    /// stored: a memory called nothing is a row nobody can pick out.
    EditMemory {
        id: u32,
        name: String,
        freq_hz: f64,
        mode: Mode,
        /// The repeater setup to store with the channel. `None` clears it,
        /// which is what a memory written before the field existed already
        /// means: recall onto whatever the repeater controls are set to.
        repeater: Option<crate::RepeaterState>,
        /// The antenna socket to store with the channel, by the name the front
        /// end gives the port. `None` clears it, which means "recall this
        /// channel without moving the antenna" — see
        /// [`crate::MemoryChannel::antenna`], which reads an absent field the
        /// same way.
        ///
        /// A name the front end does not have is dropped rather than stored: a
        /// channel may perfectly well have been captured on another radio's
        /// socket, and remembering a port this receiver has never had would
        /// leave a memory that can only ever be recalled onto nothing.
        antenna: Option<String>,
    },

    /// Working a repeater: the transmit shift, the sub-audible tone under the
    /// voice and the 1750 Hz burst, all in one setting.
    ///
    /// The whole struct rather than a command per field, because these are set
    /// together — a directory entry gives the output, the shift and the tone as
    /// one line — and because a half-applied repeater setup transmits on the
    /// right frequency with the wrong tone, or the other way round. The engine
    /// clamps what arrives ([`crate::RepeaterState::clamped`]).
    ///
    /// The *receive* tone squelch is not in here: that is
    /// [`Command::SetToneSquelch`], and it is a property of the receiver rather
    /// than of the repeater.
    SetRepeater(crate::RepeaterState),

    /// Send the 1750 Hz tone burst that opens a carrier-access repeater.
    ///
    /// Mid-over it plays over the microphone for
    /// [`crate::RepeaterState::burst_ms`]. Keyed from receive it keys the
    /// transmitter, sends the burst and unkeys again — which is the whole of
    /// what the button on a European mobile does, and the reason it is one
    /// button. Every transmit rail applies: this is an ordinary key-down and it
    /// is refused for the same reasons any other one would be.
    ToneBurst,

    /// Decode a different service of the DRM multiplex, 0-based.
    ///
    /// Most broadcasts carry one audio service and this never comes up. A few
    /// carry two programmes, or a programme alongside a data service, and
    /// without this the receiver is stuck on whichever the transmission lists
    /// first. Out-of-range values are ignored rather than clamped: the number
    /// of services is a property of the transmission, and a stale click from a
    /// client that has not seen the multiplex change should do nothing rather
    /// than land somewhere else.
    SetDrmService {
        service: u8,
    },

    /// Start or stop reading back a DRM logical channel's constellation.
    ///
    /// `None` stops it. The plot is a few hundred floats several times a
    /// second, which is worth carrying to a remote client while somebody has it
    /// open and pure waste otherwise, so the client says when it is looking.
    SetDrmConstellation {
        channel: Option<crate::DrmChannel>,
    },

    /// APRS: send one position beacon now, rather than waiting for the timer.
    ///
    /// Still subject to CSMA and to every transmit rail: the operator asks for
    /// the channel, they do not take it. Appended for the usual reason —
    /// postcard numbers variants by position.
    AprsBeacon,

    /// APRS: send a message to a station, and keep retrying until it is
    /// acknowledged.
    ///
    /// The identifier is minted engine-side rather than by the client, for the
    /// same reason a Winlink MID is: it has to be unique against the messages
    /// already in flight, which only the engine can see.
    AprsSendMessage {
        to: String,
        text: String,
    },

    /// Packet: call a station in connected mode — a node, a BBS, a peer.
    ///
    /// `via` is the operator's string rather than a parsed list, because that
    /// is what a TNC takes and what a node's own listing prints: callsigns
    /// separated by commas or spaces, nearest hop first. Parsing it belongs
    /// where the callsign validation is, engine-side, so a typo comes back as a
    /// line in the terminal instead of a command that vanishes.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    PacketConnect {
        call: String,
        via: String,
        /// Extended (mod-128) sequence numbers.
        ext: bool,
    },

    /// Packet: send one line to the connected station.
    ///
    /// A line, not bytes: the terminator is the link's business, because a BBS
    /// wants a CR and what the operator typed has neither.
    PacketSend {
        text: String,
    },

    /// Packet: hang up. A clean DISC, waited out — not a link dropped on the
    /// floor for the far end to time out.
    PacketDisconnect,

    /// Packet: empty the terminal transcript. The link is untouched.
    PacketTermClear,

    /// Set one mode's transmit-audio level, on a radio that modulates what we
    /// send it (issue #186). `level` is linear, clamped to
    /// [`sdrcrow_types::TX_AUDIO_LEVEL_MIN`]`..=1.0` engine-side.
    ///
    /// [`sdrcrow_types::TX_AUDIO_LEVEL_MIN`]: crate::TX_AUDIO_LEVEL_MIN
    ///
    /// The mode travels rather than being read off the dial when this arrives,
    /// even though the engine knows it: this control is a rail an operator
    /// drags while transmitting, and a mode change landing between the drag and
    /// the command would write one mode's level onto another's entry. That
    /// failure is silent, persistent, and corrupts exactly the thing the
    /// setting exists to hold.
    ///
    /// Its own command rather than a whole [`DigiConfig`](crate::DigiConfig)
    /// through `SetDigiConfig` because a drag emits one of these per frame, and
    /// the configuration is kilobytes — which a remote client would be sending
    /// over the wire for the length of every adjustment. That also makes
    /// `tx_audio_levels` a field with a write route outside `SetDigiConfig`,
    /// which is what puts it in the engine's `keep_engine_owned`.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetDigiTxLevel {
        mode: Mode,
        level: f32,
    },

    /// Set the *radio's own* squelch threshold, as a `0..1` fraction of its
    /// scale — `0` open, `1` closed (issue #192).
    ///
    /// Not [`Command::SetSquelch`], and the difference is which receiver is
    /// being quietened. That one is sdrcrow's gate on a passband sdrcrow
    /// demodulated, in dBFS. This is a level in the rig, and on a transceiver
    /// that hands us audio it has already gated it is the only one that can
    /// open: what reaches the sound card is what the radio let through.
    ///
    /// Ignored by a front end with no such control
    /// ([`crate::DeviceCaps::commands_squelch`]), which is every SDR.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetRigSquelch {
        frac: f32,
    },

    /// Set how the ADS-B decoder behaves (issue #160).
    ///
    /// The engine persists it to `adsb.json` and echoes it back in
    /// [`crate::RadioState::adsb`], so there is no apply step and no way for
    /// the panel's copy and the engine's to drift apart.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetAdsbConfig(crate::AdsbSettings),

    /// Whether the QO-100 beacon decoder runs, and how wide it searches
    /// around [`crate::QO100_BEACON_HZ`]. The engine echoes it back in
    /// [`crate::RadioState`], so there is no apply step and no way for the
    /// panel's copy and the engine's to drift apart — the same convention
    /// [`Command::SetIsmConfig`] follows.
    ///
    /// It is *not* written to disk, which is where the resemblance to
    /// `SetIsmConfig` stops: that one is kept in `ism.json` and comes back
    /// next run, while this is session-scoped and the decoder starts off
    /// again. Deliberately — the lane costs a downconversion and a worker
    /// thread, and a station that switched it on once should not find it
    /// running on its own. [`Command::SetHfdlConfig`] is the other lane that
    /// works this way.
    ///
    /// Appended for the usual reason: postcard numbers variants by position.
    SetQo100Config(crate::Qo100Settings),
    /// Whether the HFDL (ARINC 635) decoder runs, and which channel it
    /// centres on. The engine echoes it back in [`crate::RadioState`], so
    /// there is no apply step and no way for the panel's copy and the
    /// engine's to drift apart — but it is held for the session only and
    /// never written to disk, so the decoder starts off again next run. That
    /// is deliberate: the lane costs a downconversion and a worker thread,
    /// and a station that switched it on once should not find it running on
    /// its own. Appended for the usual reason: postcard numbers variants by
    /// position.
    SetHfdlConfig(crate::HfdlSettings),

    /// Start (`true`) or stop (`false`) recording the receiver's raw I/Q to a
    /// WAV file (issue #217).
    ///
    /// Independent of [`Command::SetRecording`]: one writes what the operator
    /// *hears*, the other what the receiver *received*, and an operator
    /// capturing a band for later analysis wants the second whether or not the
    /// first is running. Both may run at once.
    ///
    /// The engine names the file — date, time, centre frequency and sample rate
    /// — and puts it beside the audio recordings. Refused on a demod-audio
    /// front end, which has no I/Q to capture.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetIqRecording(bool),

    /// Set the serial number the next contest exchange will carry (issue #223).
    ///
    /// Its own command rather than a whole [`DigiConfig`](crate::DigiConfig)
    /// through `SetDigiConfig` for the same reason
    /// [`Command::SetDigiTxLevel`] is: the *engine* advances this number, once
    /// per logged contact, so every client's copy of the configuration is stale
    /// the moment a contact completes and sending one back would put the count
    /// where it was an hour ago. That makes `contest_serial` a field with a
    /// write route outside `SetDigiConfig`, which is what puts it in the
    /// engine's `keep_engine_owned` — and this is the route.
    ///
    /// Clamped to `1..=`[`crate::CONTEST_SERIAL_MAX`] engine-side: the layout's
    /// field is eleven bits, and a number outside it is not a message the far
    /// end can read.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetContestSerial(u32),

    /// Switch the *radio* off (`false`), or back on again (`true`) — its own
    /// power switch, over the control link (issue #239).
    ///
    /// Not sdrcrow's power switch: the tab strip's one closes the interface
    /// and leaves the radio running, and this one leaves the interface open and
    /// switches the radio off — which is exactly what an operator away from the
    /// shack wants, because the link has to survive for the switch back on to
    /// reach anything.
    ///
    /// Ignored on a front end with no such command
    /// ([`crate::DeviceCaps::commands_rig_power`]), which is every SDR: their
    /// only power switch is the USB cable.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetRigPower(bool),

    /// Switch the radio's separate *receiving* antenna into the receive path
    /// (`true`), or out of it (`false`) — an IC-7300MK2's RX ANT IN/OUT, an
    /// IC-7610's RX ANT (issue #229). The transmit aerial is not touched.
    ///
    /// The one time sdrcrow writes that setting: everywhere else it is read
    /// from the radio and adopted, because the radio recalls it per band and
    /// switching a receive aerial nobody asked about takes it out of use with
    /// nothing on screen to say so.
    ///
    /// Ignored where [`crate::DeviceCaps::has_rx_antenna`] is false.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetRxAntenna(bool),

    /// Add channels to the memory list — a repeater directory or a channel
    /// table read from a file (issue #234).
    ///
    /// The ids the caller sends are ignored: the engine owns the numbering,
    /// because only it knows what is already stored. Channels whose frequency
    /// and mode a memory already carries are skipped rather than duplicated, so
    /// re-importing an updated directory adds what is new instead of doubling
    /// what is not.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    ImportMemories(Vec<crate::MemoryChannel>),

    /// Set how the VDL Mode 2 decoder behaves: which of the seven channels to
    /// listen on, how hard a burst has to be, and how much log to keep.
    ///
    /// The engine persists it to `vdl2.json` and echoes it back in
    /// [`crate::RadioState::vdl2`], so there is no apply step and no way for
    /// the panel's copy and the engine's to drift apart — the same bargain
    /// [`Command::SetAdsbConfig`] strikes.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetVdl2Config(crate::Vdl2Settings),

    /// Binaural (pseudo-stereo) audio on a receiver: spread the passband across
    /// the stereo image so that pitch becomes direction, and tuning a signal
    /// floats it from one ear to the other (issue #263). CW and SSB — see
    /// [`crate::Mode::binaural_audio`] — and ignored while the sub receiver has
    /// the right ear. Only the main receiver's audio is ever spread: the sub
    /// receiver *is* the other ear, so it has nothing to be placed across.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetBinaural {
        rx: RxId,
        on: bool,
    },

    /// Set up the station's external transmit/receive switch: the relay board
    /// or contact closure that grounds the SDR's antenna while the station
    /// transmits, and sequences whatever else has to move with the over.
    ///
    /// Saved to `relay.json` and echoed back in
    /// [`crate::RadioEvent::StationConfig`], because the operator setting it up
    /// may be on another machine entirely and the hardware is on this one.
    ///
    /// Boxed: the configuration carries a channel table and four strings, and
    /// an enum is as big as its largest variant everywhere it is held.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetRelayConfig(Box<crate::RelayConfig>),

    /// Set how the AIS decoder behaves: which of the two channels to listen on,
    /// how hard a slot has to be, how long a vessel stays on the map and how
    /// much trail it leaves.
    ///
    /// The engine persists it to `ais.json` and echoes it back in
    /// [`crate::RadioState::ais`], so there is no apply step and no way for the
    /// panel's copy and the engine's to drift apart — the same bargain
    /// [`Command::SetAdsbConfig`] strikes.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetAisConfig(crate::AisSettings),

    /// Close one of the T/R switch's contacts briefly, so the operator can hear
    /// the relay and check their wiring with the transmitter cold.
    ///
    /// Refused by the driver while anything is on the air: throwing a relay
    /// under live RF is the accident the whole subsystem exists to prevent, and
    /// a test button is exactly the thing somebody presses while wondering why
    /// their transmission sounds odd.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    TestRelay {
        channel: u8,
    },

    /// Replace the operator's own additions to the digital modes' frequency
    /// tables (issue #268), saved to `digi_presets.json` and echoed back in
    /// [`crate::RadioEvent::StationConfig`].
    ///
    /// The whole list rather than one entry: it is short, the picker edits it
    /// in place, and sending it whole means a client and the station cannot
    /// come to disagree about what is in it — the same latest-wins rule the
    /// rest of the station's configuration follows.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetDigiPresets(Vec<crate::DigiPreset>),

    /// Controlled-envelope SSB: how hard voice is driven into the envelope
    /// processor, in decibels, 0 being off (issue #283). Clamped to
    /// `0..=`[`crate::CESSB_MAX_DB`], and ignored by every mode but USB and LSB.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetCessb(f32),

    /// Point the front end so that a *wideband* decoder's window is centred
    /// here — the ISM window's band buttons, and anything else that means "go
    /// to this band" rather than "listen to this frequency".
    ///
    /// Not [`Command::SetVfo`], and the difference is not cosmetic. The dial is
    /// where the demodulator listens; the wideband lanes are placed from the
    /// front end's own centre frequency, and on a zero-IF receiver those are
    /// not the same place — a PlutoSDR parks its local oscillator a quarter of
    /// a span above the dial. Tuning the dial to a band centre therefore lands
    /// the window a quarter-span above the band, and on a receiver with no
    /// slack to slide the window back — one whose whole stream is barely wider
    /// than the plan — it stays there. That is issue #310: pressing **868 MHz
    /// EU** on a 2.5 Msps PlutoSDR put the window on 869.275 MHz and left
    /// 868.300 MHz outside it.
    ///
    /// The engine subtracts its own LO offset, so on a front end that has none
    /// this is exactly [`Command::SetVfo`] on the active VFO, and unlike a dial
    /// move it always retunes rather than only when the old centre had drifted
    /// out of span.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    TuneWidebandTo(f64),

    /// A contact was entered in the log by hand — pass it on to whatever is
    /// listening for logged QSOs (issue #341).
    ///
    /// The digital modes' own contacts do not come this way: the sequencer logs
    /// them inside the engine, which broadcasts them there. What this carries
    /// is everything else — an SSB or CW contact typed into the log window —
    /// which until now reached the operator's own logbook and nothing beyond
    /// it, so a station forwarding to MacLoggerDX or N1MM saw its FT8 and
    /// nothing else.
    ///
    /// Deliberately not sent for an ADIF *import*: a file of last year's
    /// contacts is not a contact being made, and pushing a few thousand of them
    /// at a logger would be worse than useless. Nor for an *edit* — the
    /// protocol has no message for one, and re-sending the record would log it
    /// twice.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    LogQso(Box<crate::QsoRecord>),

    /// SSTV: abandon the picture being received and listen for the next header.
    ///
    /// A receiver that has locked on is committed for the whole length of the
    /// mode it locked on to, and Scottie DX is four and a half minutes. A VIS
    /// misread as a slow mode therefore takes the receiver off the air until it
    /// runs out, and on QO-100 — where one station follows another over the
    /// same transponder — that is the next few pictures gone (issue #397).
    ///
    /// Receive only. It does not touch a transmission in progress, which is
    /// what [`Command::DigiAbortTx`] is for, and it does not put the mode
    /// selection back to Auto.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SstvRestartRx,

    /// AtCHAT NET: send a chat line. `to` empty is the common channel; a
    /// callsign is a directed (private) message.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    AtChatSendChat {
        to: String,
        text: String,
    },

    /// AtCHAT NET: send a file (or image) to a station, or to the common
    /// channel when `to` is empty. `path` is read engine-side.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    AtChatSendFile {
        to: String,
        path: String,
    },

    /// AtCHAT NET: drop the channel link, keeping the station's state in RAM so
    /// a later reconnect resumes half-finished transfers.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    AtChatDrop,

    /// AtCHAT NET: rejoin the channel after an [`Command::AtChatDrop`], sending
    /// only a JOIN_REQUEST — never claiming master while a beacon is heard.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    AtChatReconnect,

    /// Save the state of the station — dials and VFOs, mode and filters,
    /// gains and drive, antennas, the digital identity and templates, and the
    /// band stacks (issue #197) — under a name the operator chooses, so it can
    /// be put back on in one click later. The hardware (backend, audio
    /// devices, converters) is deliberately not part of it.
    ///
    /// A name already in use is overwritten. The engine answers with the
    /// profile list and a notice.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    ProfileSave(String),

    /// Put the station back onto a saved profile: the dials, VFOs, mode and
    /// filters, the gains, drive and antennas, the digital identity and
    /// message templates, and the band stacks it was saved with. Whatever a
    /// profile deliberately scoped out — the backend, the audio devices, the
    /// converters — is left exactly as it is.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    ProfileApply(String),

    /// Drop a saved profile by name. The radio stays exactly where it is; only
    /// the named snapshot goes.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    ProfileDelete(String),
    /// Forget the operator's per-mode settings overrides — for one mode, or
    /// (`None`) for every mode — and put the defaults back on any receiver
    /// sitting in a mode that was cleared.
    ///
    /// The counterpart of the overrides the engine records when a setting is
    /// changed while a mode is selected. This is the "put it back the way the
    /// mode ships" an operator reaches for after fiddling; the values it
    /// restores are [`Mode::default_profile`]'s. Appended for the usual reason
    /// too.
    ResetModeDefaults {
        mode: Option<Mode>,
    },

    /// Set the receive tone (low/peak/high shelves on the demodulated audio) —
    /// [`crate::RxState::tone`] on the main receiver, remembered for the mode
    /// in force like the other per-mode settings.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetRxTone(Box<crate::TxEqState>),

    /// Turn the time-shift replay on or off. On, the receiver plays the last
    /// couple of minutes instead of live, so a station identification or a
    /// read-out frequency can be heard again; off returns to now.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetReplay(bool),

    /// Allow or refuse transmit on the 11 m citizens' band.
    ///
    /// 11 m is not an amateur allocation, so the amateur-band lockout refuses it
    /// like any other non-amateur band; this is the operator's deliberate opt-in
    /// after acknowledging that CB is a separate service governed by their own
    /// country's rules. The broadcast services stay locked either way.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetCbTxAllowed(bool),

    /// Decode a different programme of the HD Radio multiplex, 0-based.
    ///
    /// Most digital FM broadcasts carry one programme and this never comes up;
    /// those that carry two (HD-1 and an HD-2 subchannel) need it, because the
    /// receiver is stuck on whichever the transmission lists first otherwise.
    /// Out-of-range values are ignored rather than clamped: the number of
    /// programmes is a property of the transmission, and a stale click from a
    /// client that has not seen the multiplex change should do nothing rather
    /// than land somewhere else.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetHdProgram {
        program: u8,
    },

    /// Set a receiver's mode without the band's own rule (`Command::SetMode`),
    /// for the listener's screen.
    ///
    /// The OPERATE tab greys out the mode/band pairs that make no sense and the
    /// engine refuses them for a remote client too. A listener exploring the
    /// dial wants to try any decoder on any band regardless — that is the whole
    /// exercise — so the LISTEN tab sends this instead. Transmit legality is
    /// untouched: the band lockout and the rails still decide what leaves the
    /// radio, and this only chooses what is received.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetModeListen {
        rx: RxId,
        mode: Mode,
    },

    /// Turn the per-band front-end gain memory on or off (issue #605). Appended
    /// for the usual reason. The stored table lives in the session; this is the
    /// switch that decides whether a band change recalls from it.
    SetGainByBand(bool),

    /// Ask which callsigns the decoder's hash table can currently resolve, so a
    /// client can show the operator who is on the air with them.
    ///
    /// A **question, not a setting**, and deliberately a message of its own
    /// rather than a field on a status: the answer is a list of up to a thousand
    /// callsigns, which must not ride every status frame, and the table lives on
    /// the decode worker thread, so it is asked for when a window opens and
    /// answered once. The answer is [`KnownCallsReply`].
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    GetKnownCalls,

    /// CW: the operator's two **paddle contacts**, changed (issue #569).
    ///
    /// **Contacts, not edges** — that is the whole point. The client has a
    /// paddle and the engine has the transmitter, so what crosses the wire is
    /// *which contacts are closed*, once per change, and the keyer makes the
    /// dits and dahs next to the audio. A client that generated the edges would
    /// quantise every element to whatever its own thread sampled — at 20 wpm a
    /// dit is 60 ms, inside one 50 ms transmit block — and could not reach a rig
    /// that keys itself at all, because on that route the sidetone is never
    /// transmitted. With the keyer engine-side it keys through every route, and
    /// the operator's only remaining choice is where the tone goes.
    ///
    /// Straight keying does **not** come through here: [`Self::CwKey`] already
    /// carries the down edge and the engine reads it directly, so keying it
    /// through the keyer as well would be a second implementation of the same
    /// path. Its read-back is `CwSelfRx` either way.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    CwContacts {
        dot: bool,
        dah: bool,
    },

    /// Set only [`DigiConfig::contest`](crate::DigiConfig::contest) — which
    /// message layout the FT8 side sends a contest exchange in — leaving every
    /// other field of the configuration as the engine already holds it.
    ///
    /// Its own command rather than a whole [`DigiConfig`](crate::DigiConfig)
    /// through [`Command::SetDigiConfig`] because the contest logger opens a
    /// session from a panel that is not the digi panel, and the only thing
    /// starting a session needs to say is which layout to send. Sending the
    /// whole struct to say one field makes the panel's copy authoritative over
    /// the engine's, which is how a contest layout the operator had already set
    /// got cleared: every contest except EU VHF has no FT8 layout, so the
    /// logger's mapping yields `ContestMode::None` and writing that over the
    /// live configuration silently turned the feature off.
    ///
    /// That failure is the general shape of the bug rather than a detail of it.
    /// `DigiConfig` is kilobytes, it is positional on the wire, and every field
    /// a build adds to it is another field a whole-struct write from a stale
    /// panel copy can roll back — including fields this panel has never heard
    /// of. A field that only needs setting belongs on a command of its own, so
    /// the blast radius of writing it is the field.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetDigiContest(crate::ContestMode),

    /// How the DAB / DAB+ receiver behaves — the channel and the service to
    /// play.
    ///
    /// Appended last, for the usual reason — postcard numbers variants by
    /// position.
    SetDabConfig(crate::DabSettings),

    /// Point the antenna by hand — a manual target the satellite lock will not
    /// override. Sets [`crate::RotatorAuthority::Manual`] and drives toward the
    /// given azimuth and elevation.
    ///
    /// Its own command rather than a field on
    /// [`Command::SetRotatorConfig`] because the two are edited in different
    /// places: the transport is set once in Settings and left alone, while a
    /// point is something an operator does repeatedly, from a map click or a
    /// dial drag. Riding it on the config would make every point rewrite the
    /// transport too — and a whole-struct write from a stale panel copy is how
    /// a setting the operator already chose gets rolled back.
    ///
    /// Appended last, for the usual reason — postcard numbers variants by
    /// position.
    PointRotator {
        az: f64,
        el: f64,
    },

    /// Hand the antenna back to the satellite lock — or, with no lock, park it.
    /// The way out of [`Command::PointRotator`]'s manual hold: without it the
    /// operator's target would outlive the reason for setting it.
    ///
    /// Appended last, for the usual reason.
    SetRotatorAuthority(crate::RotatorAuthority),

    /// Halt the antenna where it is. Holds the manual authority with no target,
    /// so the per-frame drive does not restart the move it was just told to
    /// stop — which is the whole difference between this and
    /// [`Command::SetRotatorAuthority`], whose park swings the beam to the park
    /// bearing when one is set.
    ///
    /// Appended last, for the usual reason.
    StopRotator,

    /// Turn LOUDNESS on the receive audio on or off — see
    /// [`crate::RxState::loudness`]. Main receiver, remembered for the mode in
    /// force.
    ///
    /// Appended last, for the usual reason — postcard numbers variants by
    /// position.
    SetRxLoudness(bool),

    /// Play a recording back into the decoders, or steer one that is playing
    /// (fork discussion #10). See [`crate::playback`]: the radio is stood down
    /// for the length of it and put back on [`crate::PlaybackCommand::Stop`].
    ///
    /// Appended last, for the usual reason — postcard numbers variants by
    /// position.
    Playback(crate::PlaybackCommand),

    /// Ask which recordings the station has. A question, answered once with a
    /// [`crate::RecordingListing`] — the files live where the engine runs, which
    /// for a browser is not where the window is.
    ///
    /// Appended last, for the usual reason.
    ListRecordings,

    /// Choose the format the receiver audio is recorded in — see
    /// [`crate::RecordingFormat`]. Takes effect on the next
    /// [`Command::SetRecording(true)`], not on a recording already running.
    ///
    /// Appended last, for the usual reason.
    SetRecordingFormat(crate::RecordingFormat),

    /// Set the colour a single memory's label is painted in on the waterfall.
    /// `None` clears it, so the memory falls back to the global memory label
    /// colour — the same as a memory written before the field existed.
    ///
    /// Its own command rather than a field on [`Command::EditMemory`] because
    /// the two are edited in different places: the colour is a one-click change
    /// on a row, while the rest is the edit form. Riding it on EditMemory would
    /// make every colour change rewrite the name, frequency and mode too.
    ///
    /// Appended last, for the usual reason — postcard numbers variants by
    /// position.
    SetMemoryColor {
        id: u32,
        color: Option<[u8; 3]>,
    },
    /// Download QSOs from Wavelog: each `(station location, cursor)` from the
    /// record after the cursor on, a page at a time. Each page comes back as a
    /// [`crate::RadioEvent::WavelogBatch`]; the logbook and the cursors live
    /// with the screen, so it is the screen that says where to start.
    ///
    /// `full` asks for everything (the cursors are ignored) for a resync the
    /// operator reviews before anything changes. Ignored while a download is
    /// already running. Appended for the usual reason.
    WavelogSync {
        stations: Vec<(u32, u64)>,
        full: bool,
    },
    /// Put the radio's own power setting on one of its numbered steps: the ELAD
    /// FDM-DUO's menu 34 `TX POWER`, by its `TP` parameter (0 to 8 the watt
    /// steps, 9 MAX), from the 1 W / 3 W / 5 W / MAX buttons beside Drive.
    /// What survives a restart is [`crate::CatConfig::elad_tx_power`], sent
    /// separately with [`Command::SetRadioConfig`]; this is the live half.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetRigPowerStep(u8),
    /// Replace the received-picture FTP upload settings (`picupload.json`).
    /// Boxed: the struct is large next to most commands.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetPictureUploadConfig(Box<crate::PictureUploadConfig>),
    /// Try the given settings — connect, log in, change directory, put and
    /// delete a small file — without saving them, and answer with
    /// [`crate::RadioEvent::PictureUpload`]. The settings being edited are
    /// tested, so a mistake is found before it is applied.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    TestPictureUpload(Box<crate::PictureUploadConfig>),
    /// Set a preset's **picture document**: the layers the composer draws over
    /// that slot's picture.
    ///
    /// It rides the engine rather than staying in the panel because the
    /// document has to mean the same thing on every screen — the console, a
    /// browser tab attached to the same radio and the next session all compose
    /// from it, and only one of the three has a filesystem to keep it in. Sent
    /// when an edit settles, not on every dragged pixel: the engine writes it to
    /// disk.
    ///
    /// Answered with a fresh [`crate::RadioEvent::ImagePresets`], like the other
    /// preset writes, so every client adopts the same document.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    ImageSetComposer {
        slot: u8,
        composer: crate::Composer,
    },
    /// Draw the station-wide overlay under transmit preset `slot`'s own
    /// document, or stop drawing it there. Answered with a fresh
    /// [`crate::RadioEvent::ImagePresets`].
    ImageSetOverlay {
        slot: u8,
        on: bool,
    },
    /// Save a named layout template, replacing one of the same name.
    ///
    /// The name is trimmed and capped at [`crate::TEMPLATE_NAME_MAX`]; an empty
    /// one, or a library already at [`crate::TEMPLATE_MAX`] under a new name, is
    /// refused with a [`crate::RadioEvent::Notice`] rather than silently.
    ImageSaveTemplate {
        name: String,
        composer: crate::Composer,
    },
    /// Forget a named layout template.
    ImageDeleteTemplate {
        name: String,
    },
    /// A screen is showing the Radio Classic panel and wants
    /// [`crate::RadioEvent::AudioLevel`] for the next few seconds
    /// ([`crate::AUDIO_LEVEL_LEASE_SECS`]).
    ///
    /// A lease rather than an on/off switch: several screens can be attached to
    /// one station, and one that closes its panel must not silence another that
    /// has it open, nor can a screen that vanished leave the stream on. A panel
    /// that stays open sends it again about once a second.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    WantAudioLevel,

    /// Delete every memory channel at once (issue #755). Folders stay.
    ///
    /// One command rather than a [`Command::DeleteMemory`] per channel, which
    /// would rewrite the file and republish the list once for each.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    ClearMemories,

    /// Change a receiver's CW peak filter — see [`crate::RxState::cw_peak`].
    /// Remembered for the mode in force, like the notch.
    ///
    /// Each part is optional, and a `None` leaves that part as the engine has
    /// it. A whole `CwPeak` built from a client's copy of the state would undo a
    /// change still on its way: rigctl's `U APF 1` and `L APF 0.5` sent together,
    /// the second built before the first had landed, switched the filter back
    /// off.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetCwPeak {
        rx: RxId,
        on: Option<bool>,
        width_hz: Option<f32>,
        gain_db: Option<f32>,
    },

    /// Whether the radiosonde (RS41) decoder runs, and which channel it
    /// centres on. Kept in `sonde.json`, echoed back in
    /// [`crate::RadioState::sonde`].
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetSondeConfig(crate::SondeSettings),

    /// Whether the weather-satellite (NOAA APT) decoder runs, and which
    /// downlink channel it centres on. Kept in `wxsat.json`, echoed back in
    /// [`crate::RadioState::wxsat`]. Appended for the usual reason.
    SetWxsatConfig(crate::WxsatSettings),

    /// Add a band plan to the station's `bandplans` folder under `name`, from
    /// the text of a plan file. The screen reads the file wherever the operator
    /// is — a browser has no folder of the station's to write to — and the
    /// engine checks it and writes it, so a native, a remote and a web client
    /// all take the same road.
    ///
    /// A file in another layout (a flat list of bands in hertz) is converted
    /// first. A plan that does not pass the check is refused with a
    /// [`crate::RadioEvent::Notice`] and nothing is written; a name already in
    /// the folder is replaced, the old file kept once as `<name>.json.bak`.
    /// Adding a plan does not run it: see [`Command::SelectBandPlan`].
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    ImportBandPlan {
        name: String,
        json: String,
    },

    /// Run the plan called `name` from the `bandplans` folder, or the built-in
    /// IARU tables when it is `None` — the one-click way back to the default.
    /// Persisted in `config.toml` and echoed in
    /// [`crate::StationConfig::band_plan_name`].
    ///
    /// A plan that is not the one already running **withdraws the confirmation
    /// of every radio's transmit and receive band lists**: the operator checks
    /// them again against the new plan, as if they never had. Choosing the plan
    /// that is already running changes nothing.
    ///
    /// Appended for the usual reason.
    SelectBandPlan {
        name: Option<String>,
    },

    /// Delete the plan called `name` from the `bandplans` folder. The plan
    /// running now cannot be deleted: choose another first.
    ///
    /// Appended for the usual reason.
    DeleteBandPlan {
        name: String,
    },

    /// Keep the band plan the station runs right now in the `bandplans` folder
    /// under `name` — how the built-in IARU tables, or an edited plan, becomes a
    /// file that can be chosen, downloaded and shared. A name already in the
    /// folder is replaced, the old file kept once as `<name>.json.bak`. Does not
    /// change what runs.
    ///
    /// Appended for the usual reason.
    SaveCurrentBandPlan {
        name: String,
    },

    /// Send the file of the plan called `name` back as a
    /// [`crate::RadioEvent::BandPlanExport`], for the screen that asked to save
    /// it on its own computer — the way a browser, which has no access to the
    /// station's folder, gets a plan out.
    ///
    /// Appended for the usual reason.
    ExportBandPlan {
        name: String,
    },

    /// Put back the plans that come with the program: one that was deleted is
    /// written again, one that was edited is replaced (the edited file kept once
    /// as `<name>.json.bak`). The plan that is running is re-read afterwards, so
    /// restoring the one in use applies at once — and, being a change of plan,
    /// withdraws the band confirmations like any other.
    ///
    /// Appended for the usual reason.
    RestoreShippedBandPlans,

    /// Run the plan called `name` on **this radio only** (`None`: follow the
    /// station's plan again). Kept in this radio's `radio.json`
    /// ([`crate::RadioConfig::band_plan`]) and echoed in
    /// [`crate::RadioEvent::RadioConfig`].
    ///
    /// Every other radio at the station keeps the plan it had, and its band
    /// confirmations. This radio's TX and RX confirmations are withdrawn when the
    /// plan it runs changes, as for [`Command::SelectBandPlan`]; choosing what it
    /// already runs changes nothing.
    ///
    /// Appended for the usual reason.
    SelectRadioBandPlan {
        name: Option<String>,
    },

    /// Whether the Meshtastic receiver runs, and which channel, preset and keys
    /// it uses. Kept in `meshtastic.json`, echoed back in
    /// [`crate::RadioState::meshtastic`]. Turning it on records where the radio
    /// was (`restore`); turning it off, or quitting, puts the dial and the mode
    /// back. It never moves the dial to a band the receive list refuses: the
    /// panel tunes with the ordinary tune command and the lane reports the
    /// refusal. Appended for the usual reason.
    SetMeshtasticConfig(crate::MeshtasticSettings),

    /// Send a text message on the Meshtastic channel: raw I/Q through the
    /// ordinary transmit path, so every lock that applies to a key-down applies
    /// here (the transmit band list first). The engine adds the region's duty
    /// cycle, and answers in [`crate::MeshtasticStatus::tx_refused`]. The panel
    /// asks the operator to confirm before it sends this. Appended for the
    /// usual reason.
    SendMeshtastic(crate::MeshtasticSend),

    /// [`Command::ImportMemories`] for a list that names folders (issue #623):
    /// each channel comes with the **name** of the folder it was filed under,
    /// `None` for the top level.
    ///
    /// A folder id means something only on the station that made it, so the
    /// file carries the name and the engine finds the folder of that name
    /// (compared without regard to case), or creates it, and files the channel
    /// there. Everything else is as for `ImportMemories`: ids are the engine's,
    /// a channel already stored (same frequency and mode) is skipped and left
    /// where it is.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    ImportMemoriesFiled(Vec<(crate::MemoryChannel, Option<String>)>),

    /// Weather fax: undo the auto-slant on the picture in progress. The line
    /// clock goes back to the operator's own trim and the auto-slant stays off
    /// until the next page; lines already drawn are not touched.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    WefaxRevertSlant,

    /// Scroll the full-band strip's window to centre on this frequency (Hz, on
    /// the dial's scale) without tuning, or `None` to give it back to the dial.
    /// Only a front end whose strip is narrower than what it can see acts on it
    /// (a KiwiSDR's zoomed waterfall); the others ignore it. The window stays
    /// where it was put until the dial moves.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetWideWindow(Option<f64>),

    /// Set up the desk microphone and the pedal that key the transmitter
    /// (issue #636): serial handshake lines, a USB HID report or a MIDI note.
    ///
    /// Saved to `ptt_inputs.json` and echoed back in
    /// [`crate::RadioEvent::StationConfig`], because the operator setting it up
    /// may be on another machine entirely and the devices are on this one.
    ///
    /// Boxed: two slots with a handful of strings each, and an enum is as big as
    /// its largest variant everywhere it is held.
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    SetPttInputs(Box<crate::PttInputsConfig>),

    /// Look again for the serial ports, HID devices and MIDI ports the station
    /// can offer for [`Command::SetPttInputs`]. Answered by a
    /// [`crate::RadioEvent::PttInputsStatus`].
    ///
    /// Appended for the usual reason — postcard numbers variants by position.
    RescanPttInputs,

    /// Send a UNBV message: the keyer slot at `slot`, slowed by `factor` and
    /// shifted to `centre_hz` in the SSB passband, cut into blocks of at most
    /// `id_minutes` with the station's call in Morse between them. The
    /// experiment rides a sideband only, and the engine refuses it anywhere
    /// else; the operator's factor is the window's slider (2 to 100, fifty by
    /// default) and the interval five to fifteen minutes (nine by default).
    ///
    /// Appended last, for the usual reason — postcard numbers variants by
    /// position.
    UnbvStart {
        slot: u8,
        factor: f32,
        centre_hz: f32,
        id_minutes: f32,
    },

    /// Stop a UNBV over that is on the air.
    ///
    /// Appended last.
    UnbvStop,

    /// Decode a recording back to speech: shift it down from `centre_hz` and
    /// speed it up by `factor`, writing `unbv-<name>.wav` beside it. The path is
    /// reported in [`crate::UnbvStatus::decoded`].
    ///
    /// Appended last.
    /// Send a UNBV message made from a file the operator picked, instead of a
    /// keyer slot: the same chain, with the file read whole and resampled to the
    /// transmit rate first.
    ///
    /// Appended last.
    UnbvSendFile {
        path: String,
        factor: f32,
        centre_hz: f32,
        id_minutes: f32,
    },

    UnbvDecode {
        recording: String,
        factor: f32,
        centre_hz: f32,
        /// The operator's manual correction, as the original's drift corrector
        /// offers it: a constant offset for a carrier that is off, and the total
        /// drift across the recording.
        fine_hz: f32,
        drift_hz: f32,
    },

    /// Ask for a second waterfall, zoomed around `center_hz` over `span_hz`,
    /// independent of the panadapter's own zoom — SDRuno's SP2 and the Kiwi's
    /// zoom window: the main waterfall stays wide so nothing is missed, and a
    /// narrow one beside it is where the fine work happens. `span_hz` of zero
    /// closes it. The client chooses the columns and the waterfall's row rate,
    /// as it does for the main display.
    ///
    /// Appended last, for the usual reason.
    SetZoomView {
        center_hz: f64,
        span_hz: f64,
        bins: u16,
        rows_per_sec: u8,
    },

    /// Replace the station's receive plan (issue #754) — the whole list, not a
    /// row at a time: the panel edits it as a list, two clients watching the
    /// same station must converge on one answer, and the clock that acts on it
    /// lives in the engine so an unattended station records with no screen
    /// open.
    ///
    /// The engine that receives it writes `recording_jobs.json` and answers
    /// every screen with `RadioEvent::RecordingJobs`; every other engine picks
    /// the file up when its mtime moves.
    ///
    /// Appended last, for the usual reason.
    SetRecordingJobs(Vec<crate::RecordingJob>),

    /// Make TUNE send the two-tone test signal (`true`) or a steady carrier
    /// (`false`) — see [`crate::TxState::two_tone`]. Does not key anything by
    /// itself: [`Command::SetTune`] does that. Appended for the usual reason.
    SetTuneTwoTone(bool),
}

/// What a [`Command::GetKnownCalls`] was answered with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownCallsReply {
    /// The callsigns, newest first, capped by the sender at
    /// [`KNOWN_CALLS_REPLY_MAX`].
    pub calls: Vec<String>,
    /// How many the decoder's table holds in total, which is more than `calls`
    /// when the cap bit — so a window can say "200 of 340" instead of implying
    /// the list is everything there is.
    pub total: usize,
}

/// How many callsigns one [`KnownCallsReply`] carries. A kilobyte of postcard on
/// a window that is opened by hand, rather than a list long enough to be a
/// scrollbar nobody reads.
pub const KNOWN_CALLS_REPLY_MAX: usize = 200;
