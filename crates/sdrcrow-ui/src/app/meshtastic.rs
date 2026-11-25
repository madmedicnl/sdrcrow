//! The MESHTASTIC window: the LoRa mesh traffic of one channel, the nodes
//! heard and the packets as they come in.
//!
//! Like SONDE and WXSAT it is a view, not a radio mode: the receiver runs off
//! its own downconversion of the sample window (see `sdrcrow_meshtastic`) and
//! the radio keeps its mode. State comes from
//! [`sdrcrow_types::MeshtasticStatus`] (what was heard) and
//! [`sdrcrow_types::RadioState::meshtastic`] (what the station is set to).
//!
//! The panel never decides whether the radio may listen at a frequency: that
//! belongs to the receive band list in the Radio menu, which this file only
//! reads. Choosing a channel sends the ordinary tune command, which that list
//! already gates, and the status says why when the lane stays idle.

use crate::i18n::tr;
use eframe::egui::{self, RichText};
use sdrcrow_meshtastic::protocol::{
    PRESETS, Preset, REGIONS, Region, lookup_preset, lookup_region, port_name,
};
use sdrcrow_types::{
    Command, MESH_BAND_HZ, MeshTxRefusal, MeshtasticSettings, MeshtasticStatus, Mode, RxBlock, RxId,
};

const WINDOW_SIZE: [f32; 2] = [780.0, 600.0];

/// Temp-memory keys that carry the panel's chips from the places that have no
/// access to the app (the experimental bench in the mode menu) to the frame.
const OPEN_KEY: &str = "meshtastic-open";
const TOGGLE_KEY: &str = "meshtastic-toggle";

/// The preset the settings name, the default one when the name is unknown.
fn preset_of(cfg: &MeshtasticSettings) -> &'static Preset {
    lookup_preset(&cfg.preset).unwrap_or(sdrcrow_meshtastic::protocol::DEFAULT_PRESET)
}

/// The region the settings name, EU 868 when the name is unknown.
fn region_of(cfg: &MeshtasticSettings) -> &'static Region {
    lookup_region(&cfg.region).unwrap_or(&REGIONS[2])
}

/// The slot centres of a region for a preset, in hertz.
pub(in crate::app) fn channel_slots(region: &Region, preset: &Preset) -> Vec<f64> {
    let bw = if region.wide { preset.bw_hz_wide } else { preset.bw_hz };
    (0..region.channel_count(bw))
        .filter_map(|i| region.channel_freq_hz(bw, i))
        .map(|f| f as f64)
        .collect()
}

/// The slot a channel name lands on, as the firmware picks it: the djb2 hash of
/// the name modulo the number of slots. `0` when there is no slot.
pub(in crate::app) fn default_slot(channel_name: &str, slots: usize) -> usize {
    if slots == 0 {
        return 0;
    }
    let mut h: u32 = 5381;
    for b in channel_name.bytes() {
        h = h.wrapping_shl(5).wrapping_add(h).wrapping_add(u32::from(b));
    }
    (h as usize) % slots
}

/// `cfg` with the region, preset and frequency of the channel the firmware
/// would pick for `region` and `preset`.
pub(in crate::app) fn with_default_channel(
    cfg: &MeshtasticSettings,
    region: &Region,
    preset: &Preset,
) -> MeshtasticSettings {
    let slots = channel_slots(region, preset);
    let hz = slots
        .get(default_slot(preset.channel_name, slots.len()))
        .copied()
        .unwrap_or(cfg.frequency_hz);
    MeshtasticSettings {
        region: region.name.to_string(),
        preset: preset.channel_name.to_string(),
        frequency_hz: hz,
        ..cfg.clone()
    }
}

/// Whether the settings ask for every preset to be listened for at once.
fn is_auto(cfg: &MeshtasticSettings) -> bool {
    cfg.preset.eq_ignore_ascii_case("auto")
}

/// The commands "Listen here" sends: switch the receiver on with the channel,
/// put the radio in a wide-FM listening mode, then bring the dial to the
/// channel. The first goes first so that the engine notes where the radio was
/// (dial and mode) before anything moves it; the mode is what gives the
/// loudspeaker and the recorder a signal to work on (the decoder reads the
/// samples, not the audio, so it does not depend on it); the tune is the
/// ordinary one, which the receive band list gates like any other.
pub(in crate::app) fn tune_commands(cfg: &MeshtasticSettings) -> Vec<Command> {
    vec![
        Command::SetMeshtasticConfig(MeshtasticSettings { enabled: true, ..cfg.clone() }),
        Command::SetModeListen { rx: RxId::Main, mode: Mode::Wfm },
        Command::TuneWidebandTo(cfg.frequency_hz),
    ]
}

/// "!1a2b3c4d", the way the apps write a node number.
pub(in crate::app) fn node_label(id: u32) -> String {
    format!("!{id:08x}")
}

/// HH:MM:SS (UTC) of a Unix second.
fn clock(t: i64) -> String {
    let s = t.rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

/// The refusal of the receive band list, in the operator's language.
fn rx_block_text(why: RxBlock, hz: f64) -> String {
    match why {
        RxBlock::BandOff(b) => tr!(
            "meshtastic-refused-band",
            freq = format!("{:.3}", hz / 1e6),
            band = crate::app::tx_bands::tx_band_label(b)
        ),
        RxBlock::Unconfirmed => tr!("meshtastic-refused-unconfirmed"),
    }
}

/// How long `text` would last on the air with these settings, in seconds, for
/// the confirmation. The sender's number does not change the length, so a
/// stand-in is used.
pub(in crate::app) fn estimated_airtime_s(cfg: &MeshtasticSettings, text: &str) -> f64 {
    let (preset, region) = (preset_of(cfg), region_of(cfg));
    sdrcrow_meshtastic::tx::build_text_frame(
        0x100,
        sdrcrow_meshtastic::protocol::BROADCAST_NODE,
        1,
        text,
        preset,
        &sdrcrow_meshtastic::protocol::DEFAULT_PSK,
    )
    .map_or(0.0, |f| {
        sdrcrow_meshtastic::tx::airtime_s(
            f.len(),
            &sdrcrow_meshtastic::tx::tx_params(preset, region),
        )
    })
}

/// The name of the band a refusal speaks of.
fn tx_band_name(b: sdrcrow_types::Band) -> String {
    match b {
        sdrcrow_types::Band::Gen => tr!("settings-other"),
        b => crate::app::tx_bands::tx_band_label(b),
    }
}

/// Why the station did not transmit, in the operator's language.
pub(in crate::app) fn tx_refusal_text(why: MeshTxRefusal, hz: f64) -> String {
    use sdrcrow_types::TxBlock;
    match why {
        MeshTxRefusal::Band(TxBlock::BandOff(b)) => {
            tr!("meshtastic-tx-band-off", freq = format!("{:.3}", hz / 1e6), band = tx_band_name(b))
        }
        MeshTxRefusal::Band(TxBlock::CbOff) => tr!("tx-off-cb"),
        MeshTxRefusal::Band(TxBlock::Unconfirmed) => tr!("meshtastic-tx-unconfirmed"),
        MeshTxRefusal::DutyCycle(s) => tr!("meshtastic-tx-duty", s = s),
        MeshTxRefusal::TooLong => tr!("meshtastic-tx-too-long"),
        MeshTxRefusal::OffChannel => tr!("meshtastic-tx-off-channel"),
        MeshTxRefusal::NoTransmitter => tr!("meshtastic-tx-no-transmitter"),
        MeshTxRefusal::BadText => tr!("meshtastic-tx-bad-text"),
        MeshTxRefusal::Busy => tr!("meshtastic-tx-busy"),
        MeshTxRefusal::Rails => tr!("meshtastic-tx-rails"),
    }
}

/// Publish what the chips outside the app need to know this frame.
pub(in crate::app) fn publish(ctx: &egui::Context, open: bool) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::new(OPEN_KEY), open));
}

/// Whether a chip asked to open or close the window since the last call.
pub(in crate::app) fn take_toggle(ctx: &egui::Context) -> bool {
    ctx.data_mut(|d| d.remove_temp::<bool>(egui::Id::new(TOGGLE_KEY))).unwrap_or(false)
}

/// The chip of the experimental bench.
pub(in crate::app) fn bench_chip(ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    let open = ctx.data(|d| d.get_temp::<bool>(egui::Id::new(OPEN_KEY)).unwrap_or(false));
    if crate::chrome::chip(ui, open, tr!("meshtastic-title"))
        .on_hover_text(tr!("meshtastic-bench-hint"))
        .clicked()
    {
        ctx.data_mut(|d| d.insert_temp(egui::Id::new(TOGGLE_KEY), true));
    }
}

impl super::SdrcrowApp {
    /// Apply the bench chip's request, then draw the window. Open or closed is
    /// the `TW_MESHTASTIC` bit of Settings, Detachable, like every tool window.
    pub(in crate::app) fn meshtastic_window(
        &mut self,
        ctx: &egui::Context,
        cmds: &mut Vec<Command>,
    ) {
        if take_toggle(ctx) {
            self.show_meshtastic = !self.show_meshtastic;
        }
        publish(ctx, self.show_meshtastic);
        // Docked, the panel is drawn by the layout, under the waterfall
        // (`meshtastic_dock_panel`); only a floating one is a window.
        if !self.show_meshtastic || !self.ui_settings.meshtastic_floating {
            return;
        }
        let mut out = Vec::new();
        let open = self.tool_window(
            ctx,
            "meshtastic",
            &tr!("meshtastic-title"),
            WINDOW_SIZE,
            true,
            |me, ui| me.meshtastic_body(ui, &mut out, true),
        );
        cmds.extend(out);
        self.show_meshtastic = open;
    }

    /// The panel docked in the main window, below the waterfall: a resizable
    /// strip with the title, the chip that lifts it out into a floating window
    /// and the one that closes it.
    pub(in crate::app) fn meshtastic_dock_panel(
        &mut self,
        ui: &mut egui::Ui,
        cmds: &mut Vec<Command>,
    ) {
        let max_h = (ui.available_height() * 0.8).max(160.0);
        let mut close = false;
        egui::Panel::bottom(crate::layout::salted_id(ui.ctx(), "meshtastic-dock"))
            .resizable(true)
            .default_size(300.0_f32.min(max_h))
            .size_range(120.0..=max_h)
            .frame(
                egui::Frame::new()
                    .fill(crate::theme::PANEL())
                    .inner_margin(egui::Margin::symmetric(9, 7)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(tr!("meshtastic-title"))
                            .size(11.0)
                            .strong()
                            .color(crate::theme::CYAN()),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if crate::chrome::chip(ui, false, "×")
                            .on_hover_text(tr!("meshtastic-close-hint"))
                            .clicked()
                        {
                            close = true;
                        }
                        if crate::chrome::chip_window_icon(ui, crate::chrome::WindowIcon::Out)
                            .on_hover_text(tr!("meshtastic-float-hint"))
                            .clicked()
                        {
                            self.ui_settings.meshtastic_floating = true;
                            crate::app::persist::persist_ui_settings(&self.ui_settings);
                        }
                    });
                });
                egui::ScrollArea::vertical().id_salt("meshtastic-dock-scroll").show(ui, |ui| {
                    self.meshtastic_body(ui, cmds, false);
                });
            });
        if close {
            self.show_meshtastic = false;
        }
    }

    fn meshtastic_body(&mut self, ui: &mut egui::Ui, cmds: &mut Vec<Command>, floating: bool) {
        let cfg = self.state.meshtastic.clone();
        let mut edit = cfg.clone();
        let mut tune = false;

        // A floating panel carries the way back under the waterfall; the docked
        // one has the way out in its own header.
        if floating {
            // **Bound the body to the window it sits in.** An `egui::Window`
            // sizes itself to what its content asks for, and `available_width`
            // inside one answers with the *screen's* width — so a field sized
            // from it (the keys, the message) pulled the whole panel out to the
            // cap the moment it was opened as a popup: reported from the bench
            // on 2026-11-14 as "it resizes over the whole width". With a bound
            // the fields and the tables lay out in the window's own width, and
            // anything longer scrolls inside it.
            ui.set_max_width(crate::layout::window_w(ui.ctx(), WINDOW_SIZE[0]));
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if crate::chrome::chip_window_icon(ui, crate::chrome::WindowIcon::In)
                        .on_hover_text(tr!("meshtastic-dock-hint"))
                        .clicked()
                    {
                        self.ui_settings.meshtastic_floating = false;
                        crate::app::persist::persist_ui_settings(&self.ui_settings);
                    }
                });
            });
        }

        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut edit.enabled, tr!("meshtastic-receive"));

            ui.label(tr!("meshtastic-region"));
            egui::ComboBox::from_id_salt("meshtastic-region")
                .selected_text(region_of(&edit).name)
                .show_ui(ui, |ui| {
                    for r in &REGIONS {
                        if ui.selectable_label(region_of(&edit).name == r.name, r.name).clicked() {
                            let auto = is_auto(&edit);
                            edit = with_default_channel(&edit, r, preset_of(&edit));
                            if auto {
                                edit.preset = "Auto".to_string();
                            }
                            tune = true;
                        }
                    }
                });

            ui.label(tr!("meshtastic-preset"));
            egui::ComboBox::from_id_salt("meshtastic-preset")
                .selected_text(if is_auto(&edit) {
                    tr!("meshtastic-preset-auto")
                } else {
                    preset_of(&edit).channel_name.to_string()
                })
                .show_ui(ui, |ui| {
                    // Every preset at once: the lane is cut for the widest and
                    // each preset reads its own part of it.
                    if ui
                        .selectable_label(is_auto(&edit), tr!("meshtastic-preset-auto"))
                        .on_hover_text(tr!("meshtastic-preset-auto-hint"))
                        .clicked()
                    {
                        edit.preset = "Auto".to_string();
                    }
                    for p in &PRESETS {
                        if ui
                            .selectable_label(
                                !is_auto(&edit) && preset_of(&edit).name == p.name,
                                p.channel_name,
                            )
                            .clicked()
                        {
                            edit = with_default_channel(&edit, region_of(&edit), p);
                            tune = true;
                        }
                    }
                });

            let slots = channel_slots(region_of(&edit), preset_of(&edit));
            ui.label(tr!("meshtastic-channel"));
            egui::ComboBox::from_id_salt("meshtastic-slot")
                .selected_text(format!("{:.4} MHz", edit.frequency_hz / 1e6))
                .show_ui(ui, |ui| {
                    for (i, hz) in slots.iter().enumerate() {
                        let label = format!("#{}  {:.4} MHz", i + 1, hz / 1e6);
                        if ui
                            .selectable_label((edit.frequency_hz - hz).abs() < 1.0, label)
                            .clicked()
                        {
                            edit.frequency_hz = *hz;
                            self.meshtastic_freq_mhz = None;
                            tune = true;
                        }
                    }
                });

            // Any frequency, for a network that runs off the region's slots.
            // Applied when the drag or the typing ends, not on every step.
            let mut mhz = self.meshtastic_freq_mhz.unwrap_or(edit.frequency_hz / 1e6);
            let r = ui
                .add(
                    egui::DragValue::new(&mut mhz)
                        .range(MESH_BAND_HZ.0 / 1e6..=MESH_BAND_HZ.1 / 1e6)
                        .speed(0.0125)
                        .fixed_decimals(4)
                        .suffix(" MHz"),
                )
                .on_hover_text(tr!("meshtastic-freq-hint"));
            if r.changed() {
                self.meshtastic_freq_mhz = Some(mhz);
            }
            if (r.drag_stopped() || r.lost_focus()) && self.meshtastic_freq_mhz.is_some() {
                // To the kilohertz: the lane is as wide as 62 to 500 kHz.
                edit.frequency_hz = (mhz * 1e3).round() * 1e3;
                self.meshtastic_freq_mhz = None;
                tune = true;
            }

            if ui
                .button(tr!("meshtastic-tune"))
                .on_hover_text(format!(
                    "{}\n{}",
                    tr!("meshtastic-tune-hint"),
                    tr!("meshtastic-tune-mode-hint")
                ))
                .clicked()
            {
                tune = true;
            }
        });

        // The keys: committed when the field is left, not on every key, so a
        // half-typed key never reconfigures the receiver.
        ui.horizontal(|ui| {
            ui.label(tr!("meshtastic-keys"));
            let draft = self.meshtastic_keys.get_or_insert_with(|| cfg.keys.clone());
            let r = crate::chrome::field_sized(
                ui,
                egui::vec2(ui.available_width().max(160.0), 0.0),
                egui::TextEdit::singleline(draft).hint_text(tr!("meshtastic-keys-hint")),
            );
            if r.lost_focus() && *draft != cfg.keys {
                edit.keys = draft.clone();
            }
        });

        if tune {
            // Only the channel moves the radio; a change of key or of the
            // switch alone must not retune it.
            cmds.extend(tune_commands(&edit));
            edit.enabled = true;
        } else if edit != cfg {
            cmds.push(Command::SetMeshtasticConfig(edit.clone()));
        }

        self.meshtastic_status_line(ui, &cfg);
        ui.separator();
        self.meshtastic_send_row(ui, &cfg, cmds);
        ui.separator();
        self.meshtastic_tables(ui);
    }

    /// The transmit half: the message field, the confirmation, and what the
    /// station answered. The panel decides nothing here: the transmit band list
    /// and the duty cycle are the engine's, and a refusal comes back in the
    /// status to be worded.
    fn meshtastic_send_row(
        &mut self,
        ui: &mut egui::Ui,
        cfg: &MeshtasticSettings,
        cmds: &mut Vec<Command>,
    ) {
        let st: Option<&MeshtasticStatus> = self.meshtastic_status.as_deref();
        let busy = st.is_some_and(|s| s.tx_busy);
        let text_ok = !self.meshtastic_draft.is_empty()
            && self.meshtastic_draft.len() <= sdrcrow_types::MESH_TX_TEXT_MAX;

        ui.horizontal(|ui| {
            ui.label(tr!("meshtastic-message"));
            let r = crate::chrome::field_sized(
                ui,
                egui::vec2((ui.available_width() - 90.0).max(160.0), 0.0),
                egui::TextEdit::singleline(&mut self.meshtastic_draft)
                    .hint_text(tr!("meshtastic-message-hint")),
            );
            // Typing again withdraws a confirmation that was about other words.
            if r.changed() {
                self.meshtastic_confirming = false;
            }
            if crate::chrome::chip_enabled(ui, text_ok && !busy, false, &tr!("meshtastic-send"))
                .on_hover_text(tr!("meshtastic-send-hint"))
                .clicked()
            {
                self.meshtastic_confirming = true;
            }
        });

        // Always asked: a transmission cannot be taken back, and it is the
        // operator's own responsibility on air.
        if self.meshtastic_confirming && text_ok {
            let air = estimated_airtime_s(cfg, &self.meshtastic_draft);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(tr!(
                        "meshtastic-confirm",
                        freq = format!("{:.4}", cfg.frequency_hz / 1e6),
                        air = format!("{air:.1}")
                    ))
                    .color(egui::Color32::from_rgb(230, 170, 60)),
                );
                if crate::chrome::chip(ui, false, tr!("meshtastic-confirm-yes")).clicked() {
                    cmds.push(Command::SendMeshtastic(sdrcrow_types::MeshtasticSend {
                        text: std::mem::take(&mut self.meshtastic_draft),
                        to: sdrcrow_meshtastic::protocol::BROADCAST_NODE,
                    }));
                    self.meshtastic_confirming = false;
                }
                if crate::chrome::chip(ui, false, tr!("meshtastic-confirm-no")).clicked() {
                    self.meshtastic_confirming = false;
                }
            });
        }

        let dim = |s: String| RichText::new(s).size(11.0).color(crate::theme::gray(160));
        if let Some(st) = st {
            if st.tx_busy {
                ui.label(
                    RichText::new(tr!("meshtastic-transmitting"))
                        .strong()
                        .color(egui::Color32::from_rgb(230, 90, 80)),
                );
            } else if let Some(why) = st.tx_refused {
                ui.label(
                    RichText::new(tx_refusal_text(why, cfg.frequency_hz))
                        .color(egui::Color32::from_rgb(230, 90, 80)),
                );
            }
            ui.horizontal_wrapped(|ui| {
                let used = format!("{:.1}", f64::from(st.tx_used_ms) / 1000.0);
                ui.label(dim(match st.tx_budget_ms {
                    Some(b) => tr!(
                        "meshtastic-tx-airtime",
                        used = used,
                        budget = format!("{:.0}", f64::from(b) / 1000.0)
                    ),
                    None => tr!("meshtastic-tx-airtime-free", used = used),
                }));
                ui.label(dim(tr!("meshtastic-tx-sent", n = st.tx_sent)));
            });
        }
    }

    fn meshtastic_status_line(&self, ui: &mut egui::Ui, cfg: &MeshtasticSettings) {
        let dim = |s: String| RichText::new(s).size(11.0).color(crate::theme::gray(160));
        let st: Option<&MeshtasticStatus> = self.meshtastic_status.as_deref();
        ui.horizontal_wrapped(|ui| match st {
            // The band list comes first: when it refuses, say so in red and say
            // nothing else, for nothing is being heard.
            Some(st) if cfg.enabled && st.refused.is_some() => {
                let why = st.refused.unwrap();
                ui.label(
                    RichText::new(rx_block_text(why, cfg.frequency_hz))
                        .color(egui::Color32::from_rgb(230, 90, 80)),
                );
            }
            Some(st) if cfg.enabled && st.running => {
                ui.label(dim(tr!("meshtastic-level", db = format!("{:.0}", st.level_dbfs))));
                ui.label(dim(tr!(
                    "meshtastic-counts",
                    pre = st.preambles,
                    ok = st.frames,
                    bad = st.crc_bad
                )));
            }
            Some(st) if cfg.enabled && !st.in_window => {
                ui.label(
                    RichText::new(tr!("meshtastic-out-of-window"))
                        .size(11.0)
                        .color(egui::Color32::from_rgb(230, 170, 60)),
                );
            }
            _ => {
                ui.label(dim(tr!("meshtastic-state-off")));
            }
        });
    }

    fn meshtastic_tables(&self, ui: &mut egui::Ui) {
        let Some(st) = self.meshtastic_status.as_deref() else {
            ui.label(RichText::new(tr!("meshtastic-none-yet")).color(crate::theme::gray(140)));
            return;
        };
        if st.nodes.is_empty() && st.log.is_empty() {
            ui.label(RichText::new(tr!("meshtastic-none-yet")).color(crate::theme::gray(140)));
            return;
        }
        let half = (ui.available_height() * 0.5).max(80.0);
        ui.label(RichText::new(tr!("meshtastic-nodes", n = st.nodes.len())).strong());
        // Both areas take the width they are given (`auto_shrink` off): with
        // it on they shrink to their content, a `Grid` cannot wrap, and one long
        // node name widened the whole window instead of scrolling inside it.
        // **Both ways**, not just down: a `Grid` cannot wrap, so seven columns
        // with a long node name in one ask for a row wider than the window, and
        // a vertical-only area hands that request to the window's own sizing.
        // A horizontal scroll gives the grid the unbounded width it wants and
        // keeps the request inside the viewport.
        egui::ScrollArea::both()
            .id_salt("meshtastic-nodes")
            .auto_shrink([false, false])
            .max_height(half)
            .show(ui, |ui| {
                egui::Grid::new("meshtastic-node-grid").striped(true).num_columns(7).show(
                    ui,
                    |ui| {
                        for h in [
                            tr!("meshtastic-col-id"),
                            tr!("meshtastic-col-name"),
                            tr!("meshtastic-col-heard"),
                            tr!("meshtastic-col-snr"),
                            tr!("meshtastic-col-hops"),
                            tr!("meshtastic-col-position"),
                            tr!("meshtastic-col-battery"),
                        ] {
                            ui.label(RichText::new(h).size(11.0).color(crate::theme::gray(160)));
                        }
                        ui.end_row();
                        for n in &st.nodes {
                            ui.label(node_label(n.id));
                            let name = match (n.short_name.is_empty(), n.long_name.is_empty()) {
                                (true, true) => String::new(),
                                (false, true) => n.short_name.clone(),
                                (true, false) => n.long_name.clone(),
                                (false, false) => format!("{} · {}", n.short_name, n.long_name),
                            };
                            ui.label(name);
                            ui.label(clock(n.last_heard));
                            ui.label(format!("{:.1} dB", n.snr_db));
                            ui.label(n.hops.map_or_else(String::new, |h| h.to_string()));
                            ui.label(match (n.lat_deg, n.lon_deg) {
                                (Some(la), Some(lo)) => format!("{la:.4}, {lo:.4}"),
                                _ => String::new(),
                            });
                            ui.label(match (n.battery_pct, n.voltage) {
                                (Some(b), _) => format!("{b} %"),
                                (None, Some(v)) => format!("{v:.2} V"),
                                _ => String::new(),
                            });
                            ui.end_row();
                        }
                    },
                );
            });
        ui.add_space(6.0);
        ui.label(RichText::new(tr!("meshtastic-log", n = st.log.len())).strong());
        egui::ScrollArea::vertical().id_salt("meshtastic-log").auto_shrink([false, false]).show(
            ui,
            |ui| {
                for e in &st.log {
                    let what = match (&e.text, e.encrypted) {
                        (Some(t), _) => t.clone(),
                        (None, true) => tr!("meshtastic-encrypted"),
                        (None, false) => port_name(e.port).to_string(),
                    };
                    let mqtt = if e.via_mqtt {
                        format!(" · {}", tr!("meshtastic-via-mqtt"))
                    } else {
                        String::new()
                    };
                    // Wrapped, not one long line: a message is free text of up to
                    // a couple of hundred characters, and a label that never wraps
                    // asks for a window that is two screens wide.
                    ui.add(
                        egui::Label::new(format!(
                            "{}  {} → {}  {:.1} dB  {}{}",
                            clock(e.time),
                            node_label(e.from),
                            if e.to == sdrcrow_meshtastic::protocol::BROADCAST_NODE {
                                "*".to_string()
                            } else {
                                node_label(e.to)
                            },
                            e.snr_db,
                            what,
                            mqtt
                        ))
                        .wrap(),
                    );
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The panel was once hidden behind a switch in the Interface tab that
    /// nobody found: no chip, no row in Settings, Detachable. It is a tool
    /// window like the others, listed there and with its chips always drawn.
    #[test]
    fn the_panel_is_listed_in_the_detachable_tab_and_has_no_hidden_switch() {
        let settings = include_str!("settings/mod.rs");
        assert!(settings.contains("crate::app::frame::TW_MESHTASTIC"));
        let extras = include_str!("extras.rs");
        assert!(!extras.contains("meshtastic_panel"));
        assert!(!settings.contains("meshtastic_panel"));
        assert!(!include_str!("settings/ui_tab.rs").contains("meshtastic_panel"));
    }

    /// **A long message must not stretch the panel across the window.**
    ///
    /// Reported from the bench (2026-11-14): opened as a popup, the panel grew
    /// to the whole width once there was traffic in it. The body is a set of
    /// `Grid`s and one label per message, and an `egui::Window` sizes itself to
    /// what its content *asks for* — so one long node name or one long text
    /// carried the window out to its own cap. The window is 780 pt wide when it
    /// opens; this says it stays near that with a 200-character name and a
    /// 400-character message on screen.
    #[test]
    fn a_long_message_does_not_stretch_the_panel() {
        use crate::multi::frame_test_lock;
        use sdrcrow_types::{MeshEntry, MeshNode, MeshtasticStatus};
        let _guard = frame_test_lock();
        let dir = std::env::temp_dir().join(format!("sdrcrow-mesh-wide-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        unsafe { std::env::set_var("SDRCROW_CONFIG_DIR", &dir) };

        let (w, h) = (1280.0_f32, 800.0_f32);
        let ctx = eframe::egui::Context::default();
        crate::theme::apply(&ctx);
        crate::layout::set_tier(&ctx, crate::layout::Tier::Desktop);
        crate::theme::apply_metrics(&ctx, crate::layout::Tier::Desktop);
        /// Nothing behind it: the panel is drawn from its own state.
        struct NoRadio;
        impl sdrcrow_types::RadioController for NoRadio {
            fn send(&mut self, _cmd: sdrcrow_types::Command) {}
            fn poll_event(&mut self) -> Option<sdrcrow_types::RadioEvent> {
                None
            }
        }
        let controller: Box<dyn sdrcrow_types::RadioController> = Box::new(NoRadio);
        let mut app = crate::SdrcrowApp::new_tab(&ctx, None, None, controller, 0, true);
        app.show_meshtastic = true;
        app.ui_settings.meshtastic_floating = true;
        let mut st = MeshtasticStatus::default();
        st.running = true;
        st.nodes.push(MeshNode {
            id: 0x1234_5678,
            long_name: "a node with a name nobody would type by hand ".repeat(5),
            short_name: "LONG".into(),
            last_heard: 1_700_000_000,
            snr_db: -7.5,
            ..MeshNode::default()
        });
        st.log.push(MeshEntry {
            time: 1_700_000_000,
            from: 0x1234_5678,
            to: sdrcrow_meshtastic::protocol::BROADCAST_NODE,
            port: 1,
            text: Some("a message long enough that a single line of it is wider than the window it sits in ".repeat(4)),
            ..MeshEntry::default()
        });
        app.meshtastic_status = Some(Box::new(st));

        let mut tex = crate::test_raster::Textures::default();
        for i in 0..4 {
            let input = eframe::egui::RawInput {
                screen_rect: Some(eframe::egui::Rect::from_min_size(
                    eframe::egui::Pos2::ZERO,
                    eframe::egui::vec2(w, h),
                )),
                time: Some(10.0 + i as f64 / 30.0),
                ..Default::default()
            };
            let mut full = ctx.run_ui(input, |ui| {
                eframe::App::ui(&mut app, ui, &mut eframe::Frame::_new_kittest())
            });
            tex.apply(&full.textures_delta);
            full.textures_delta.clear();
        }
        let rect = app.tool_rect.expect("the panel was drawn");
        assert!(
            rect.width() <= w * 0.7,
            "the panel took {} of {w} pt — a long message stretched it",
            rect.width()
        );
    }

    #[test]
    fn eu_868_long_fast_has_the_one_default_slot() {
        let r = lookup_region("EU_868").unwrap();
        let p = lookup_preset("LongFast").unwrap();
        assert_eq!(channel_slots(r, p), vec![869_525_000.0]);
        let cfg = with_default_channel(&MeshtasticSettings::default(), r, p);
        assert_eq!(cfg.frequency_hz, 869_525_000.0);
        assert_eq!(cfg.region, "EU_868");
        assert_eq!(cfg.preset, "LongFast");
    }

    #[test]
    fn the_us_channel_is_one_of_its_slots() {
        let r = lookup_region("US").unwrap();
        let p = lookup_preset("LongFast").unwrap();
        let slots = channel_slots(r, p);
        assert_eq!(slots.len(), 104);
        let cfg = with_default_channel(&MeshtasticSettings::default(), r, p);
        assert!(slots.contains(&cfg.frequency_hz));
        // The firmware puts LongFast on 906.875 MHz in the US.
        assert_eq!(cfg.frequency_hz, 906_875_000.0);
    }

    #[test]
    fn a_slot_of_nothing_is_the_first() {
        assert_eq!(default_slot("LongFast", 0), 0);
        assert_eq!(default_slot("LongFast", 1), 0);
    }

    #[test]
    fn listening_switches_the_lane_on_before_it_moves_the_dial() {
        let cmds = tune_commands(&MeshtasticSettings::default());
        assert_eq!(cmds.len(), 3);
        assert!(matches!(&cmds[0], Command::SetMeshtasticConfig(c) if c.enabled));
        // A mode with audio: the radio is not left in DAB, ADS-B or a data mode
        // that has none for this channel, which silenced the speaker and left
        // the recorder with an empty file.
        assert!(matches!(cmds[1], Command::SetModeListen { mode: Mode::Wfm, .. }));
        assert!(matches!(cmds[2], Command::TuneWidebandTo(f) if f == 869_525_000.0));
    }

    #[test]
    fn every_refusal_has_words_and_the_band_one_names_the_band() {
        use sdrcrow_types::{Band, TxBlock};
        for why in [
            MeshTxRefusal::Band(TxBlock::BandOff(Band::Gen)),
            MeshTxRefusal::Band(TxBlock::Unconfirmed),
            MeshTxRefusal::Band(TxBlock::CbOff),
            MeshTxRefusal::DutyCycle(42),
            MeshTxRefusal::TooLong,
            MeshTxRefusal::OffChannel,
            MeshTxRefusal::NoTransmitter,
            MeshTxRefusal::BadText,
            MeshTxRefusal::Busy,
            MeshTxRefusal::Rails,
        ] {
            assert!(!tx_refusal_text(why, 869_525_000.0).is_empty(), "{why:?}");
        }
        let t = tx_refusal_text(MeshTxRefusal::Band(TxBlock::BandOff(Band::Ism868)), 869_525_000.0);
        assert!(t.contains("869.525") && t.contains("ISM868"), "{t}");
        assert!(tx_refusal_text(MeshTxRefusal::DutyCycle(42), 0.0).contains("42"));
    }

    #[test]
    fn the_confirmation_quotes_a_plausible_air_time() {
        let cfg = MeshtasticSettings::default();
        let short = estimated_airtime_s(&cfg, "hi");
        let long = estimated_airtime_s(&cfg, &"x".repeat(150));
        assert!((0.2..1.5).contains(&short), "{short}");
        assert!(long > short, "{long} vs {short}");
        assert_eq!(estimated_airtime_s(&cfg, ""), 0.0);
    }

    #[test]
    fn a_node_is_written_as_the_apps_write_it() {
        assert_eq!(node_label(0x1a2b3c4d), "!1a2b3c4d");
        assert_eq!(node_label(0xff), "!000000ff");
        assert_eq!(clock(3661), "01:01:01");
    }
}
