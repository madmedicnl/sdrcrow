//! Handing the radio's USB sound card back to the desktop when this program is
//! done with it.
//!
//! PipeWire's session manager holds every ALSA card it knows about through the
//! freedesktop **device reservation**: one well-known D-Bus name per card,
//! `org.freedesktop.ReserveDevice1.Audio<N>`. While it owns that name it keeps
//! the card's PCM devices open, and a program that wants the card raw (`hw:`,
//! which is what a sound card used as a radio interface needs) finds it busy —
//! on this rig that is "waiting for spectrum" and silent receive audio.
//!
//! The reservation is meant to be **taken** by whoever is using the card, not
//! switched off in a configuration file. While this program owns the name the
//! session manager destroys its device for that card; the moment the name is
//! released it takes the card back and the desktop sees it again — no restart,
//! no replug, and it happens just the same when this program is killed, because
//! the name dies with its connection.
//!
//! Two rules keep that from being somebody else's problem:
//!
//! - **Only a USB card that was named is taken.** An internal codec is the
//!   desktop's own audio, and making the operator's music stop because a
//!   waterfall opened would be a fault, not a feature; a card left at the
//!   system default was never named and is not this program's to take either.
//!   The radio's interface, picked by name, is the one that has to be
//!   exclusive.
//! - **Nothing here can prevent a start.** No session bus, a sound server that
//!   does not implement the protocol, a card index that no longer resolves —
//!   every one of those skips the reservation and the card opens exactly as it
//!   did before there was a reservation at all. There is no error path out of
//!   this module.
//!
//! A card is shared: the microphone and the receiver's audio are often the same
//! USB codec, so the reservation is counted per card and released when the last
//! stream on it closes.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use enumflags2::BitFlags;
use tracing::{debug, info};
use zbus::blocking::{Connection, Proxy};
use zbus::fdo::RequestNameFlags;

use super::{alsa_card_id, AlsaCard};

/// The priority claimed for a card. The session manager registers at -20, and
/// the protocol's release request is only answered for a higher number than the
/// holder's.
const PRIORITY: i32 = 100;

/// How long to keep trying to become the owner after the session manager has
/// been asked to let go. It releases asynchronously and then tries to take the
/// card back on its own, so winning is a couple of attempts, not one.
const TAKE_BUDGET: Duration = Duration::from_secs(2);
const TAKE_STEP: Duration = Duration::from_millis(25);

/// How many attempts between two release requests. Asked again while the race
/// is still being lost, rather than once and then losing quietly.
const ASK_EVERY: u32 = 8;

/// How long to wait for the card's PCMs to report themselves closed once the
/// name is ours, before opening anyway and letting the open say what it thinks.
const FREE_BUDGET: Duration = Duration::from_millis(1000);

fn bus_name(card: u32) -> String {
    format!("org.freedesktop.ReserveDevice1.Audio{card}")
}

fn object_path(card: u32) -> String {
    format!("/org/freedesktop/ReserveDevice1/Audio{card}")
}

/// The card to reserve behind a cpal PCM id, or `None`.
///
/// `None` for the system default and for a sound-server node (`pulse:…`), which
/// have no `CARD=` of their own: reserving then would take a card the caller
/// never named. `None` for an internal codec too — see the module note.
///
/// Pure and given the card table, so the decision is tested without a machine.
fn card_to_reserve(
    pcm_id: Option<&str>,
    cards: &HashMap<String, AlsaCard>,
) -> Option<(u32, String)> {
    let card = cards.get(alsa_card_id(pcm_id?).as_deref()?)?;
    // An internal codec has no `usbid`; a USB one always does.
    if card.usbid.is_empty() {
        return None;
    }
    let index = card.index.parse().ok()?;
    Some((index, format!("{} ({})", card.id, card.usbid)))
}

/// Whether every PCM status read from a card says the card is nobody's.
///
/// `closed` is what a substream in use never says; a card with no PCM files at
/// all (a card that exposes only controls) is free by the same measure, and
/// that keeps a machine with an unusual card from waiting out the budget for
/// something that will never appear.
fn statuses_say_free<'a>(statuses: impl IntoIterator<Item = &'a str>) -> bool {
    statuses.into_iter().all(|s| s.trim() == "closed")
}

/// Every substream status of `card`, read from `/proc/asound/cardN`.
fn pcm_statuses(card: u32) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(format!("/proc/asound/card{card}")) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // `pcm0c`, `pcm0p`, `pcm3c` — the names in this directory carry no card
        // token (that is the `/dev/snd` form, `pcmC2D0c`), and its siblings are
        // `id`, `stream0`, `usbid`, `usbmixer`.
        if !name.starts_with("pcm") {
            continue;
        }
        let Ok(subs) = std::fs::read_dir(entry.path()) else {
            continue;
        };
        for sub in subs.flatten() {
            if !sub.file_name().to_string_lossy().starts_with("sub") {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(sub.path().join("status")) {
                out.push(text.trim().to_string());
            }
        }
    }
    out
}

fn wait_free(card: u32) {
    let deadline = Instant::now() + FREE_BUDGET;
    loop {
        if statuses_say_free(pcm_statuses(card).iter().map(String::as_str)) {
            return;
        }
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What this program answers when another program asks for a card it holds.
///
/// The interface has to exist: a reservation that owns the name but answers
/// nothing is a name the session manager cannot negotiate with. `false` means
/// "not released" — the radio is in use, and a desktop taking the card back
/// mid-session is exactly the fault this module prevents. Quitting this program
/// is how a card is handed over.
struct Reserved {
    device: String,
}

#[zbus::interface(name = "org.freedesktop.ReserveDevice1")]
impl Reserved {
    fn request_release(&self, priority: i32) -> bool {
        debug!(priority, device = %self.device, "reservation: release asked for while in use");
        false
    }

    #[zbus(property)]
    fn priority(&self) -> i32 {
        PRIORITY
    }

    #[zbus(property)]
    fn application_name(&self) -> String {
        "SDRCrow".into()
    }

    #[zbus(property)]
    fn application_device_name(&self) -> String {
        self.device.clone()
    }
}

/// Become the owner of `card`'s reservation, or `None` with nothing changed.
fn take(card: u32, label: &str) -> Option<Connection> {
    let conn = Connection::session().ok()?;
    if conn.object_server().at(object_path(card), Reserved { device: label.to_string() }).is_err() {
        return None;
    }
    let deadline = Instant::now() + TAKE_BUDGET;
    let mut attempt: u32 = 0;
    // `ReplaceExisting` is what makes this instant rather than a race: the
    // session manager registers its reservation with `AllowReplacement`, so the
    // card is taken in one round trip instead of asking it to let go and then
    // racing it for the name (which it wins, because its own release wakes its
    // re-acquire). `DoNotQueue` because a name taken later, after this stream
    // failed to open, is a card held by nobody.
    //
    // Deliberately *not* `AllowReplacement` on our side: once the radio is
    // receiving, nothing may take the card back mid-session.
    let flags =
        BitFlags::from_flag(RequestNameFlags::ReplaceExisting) | RequestNameFlags::DoNotQueue;
    loop {
        // zbus reports "someone else owns it" as an error rather than as the
        // protocol's `Exists` reply, so a name that is taken is not a failure
        // here — it is the case this loop exists for.
        match conn.request_name_with_flags(bus_name(card), flags) {
            Ok(_) => return Some(conn),
            Err(zbus::Error::NameTaken) => {
                if attempt % ASK_EVERY == 0 {
                    ask_to_release(&conn, card);
                }
            }
            // A bus that will not answer is a bus not worth waiting on.
            Err(e) => {
                debug!(card, %e, "reservation: name request failed");
                return None;
            }
        }
        if Instant::now() >= deadline {
            debug!(card, "reservation: the sound server did not let go");
            return None;
        }
        attempt += 1;
        std::thread::sleep(TAKE_STEP);
    }
}

/// Ask the current owner to let go. Its answer says whether it did; the name
/// itself is what decides, and the caller keeps trying for it either way.
fn ask_to_release(conn: &Connection, card: u32) {
    let Ok(proxy) =
        Proxy::new(conn, bus_name(card), object_path(card), "org.freedesktop.ReserveDevice1")
    else {
        return;
    };
    let asked = proxy
        .call_method("RequestRelease", &(PRIORITY,))
        .ok()
        .and_then(|reply| reply.body().deserialize::<bool>().ok())
        .unwrap_or(false);
    debug!(card, asked, "reservation: asked the sound server to let go");
}

struct Slot {
    conn: Connection,
    holders: usize,
}

static HELD: OnceLock<Mutex<HashMap<u32, Slot>>> = OnceLock::new();

/// One stream's claim on a card's reservation. Dropping the last one gives the
/// card back.
pub(crate) struct Hold {
    card: u32,
    /// Kept so the well-known name — which belongs to this connection — outlives
    /// every stream on the card. `None` in the shim off Linux.
    _conn: Connection,
}

/// Reserve the USB card behind `pcm_id`, if there is one to reserve.
pub(crate) fn hold(pcm_id: Option<&str>) -> Option<Hold> {
    let cards = super::alsa_cards();
    let (card, label) = card_to_reserve(pcm_id, &cards)?;

    let registry = HELD.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(existing) = {
        let mut held = registry.lock().unwrap_or_else(|e| e.into_inner());
        held.get_mut(&card).map(|slot| {
            slot.holders += 1;
            slot.conn.clone()
        })
    } {
        debug!(card, device = %label, "reservation: one more stream on a card already held");
        return Some(Hold { card, _conn: existing });
    }

    // Taken outside the lock: this is a D-Bus round trip with a bounded wait,
    // and no other stream should be blocked behind it.
    let conn = take(card, &label)?;
    wait_free(card);

    let mut held = registry.lock().unwrap_or_else(|e| e.into_inner());
    match held.get_mut(&card) {
        // Another stream won the race while this one was talking to the bus.
        // Its connection owns the name; this claim just counts on it.
        Some(slot) => {
            slot.holders += 1;
            return Some(Hold { card, _conn: slot.conn.clone() });
        }
        None => {
            info!(card, device = %label, "sound card taken from the sound server for exclusive use");
            held.insert(card, Slot { conn: conn.clone(), holders: 1 });
        }
    }
    Some(Hold { card, _conn: conn })
}

impl Drop for Hold {
    fn drop(&mut self) {
        let Some(registry) = HELD.get() else {
            return;
        };
        let mut held = registry.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = held.get_mut(&self.card) else {
            return;
        };
        slot.holders = slot.holders.saturating_sub(1);
        if slot.holders > 0 {
            return;
        }
        // Best effort: dropping the connection releases the name anyway, which
        // is what makes a crash as clean as a quit.
        let _ = slot.conn.release_name(bus_name(self.card));
        held.remove(&self.card);
        info!(card = self.card, "sound card handed back to the sound server");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(index: &str, id: &str, usbid: &str) -> AlsaCard {
        AlsaCard {
            index: index.into(),
            id: id.into(),
            vendor: "Generic".into(),
            usbid: usbid.into(),
        }
    }

    fn table() -> HashMap<String, AlsaCard> {
        let radio = card("2", "Audio", "001f:0b21");
        let internal = card("1", "Generic", "");
        let mut map = HashMap::new();
        for c in [radio, internal] {
            map.insert(c.index.clone(), c.clone());
            map.insert(c.id.clone(), c);
        }
        map
    }

    #[test]
    fn a_usb_card_is_reserved_by_id_and_by_index() {
        let cards = table();
        assert_eq!(card_to_reserve(Some("sysdefault:CARD=Audio"), &cards).map(|c| c.0), Some(2));
        assert_eq!(card_to_reserve(Some("hw:CARD=2,DEV=0"), &cards).map(|c| c.0), Some(2));
    }

    #[test]
    fn an_internal_codec_is_the_desktop_s_own_and_is_left_alone() {
        assert_eq!(card_to_reserve(Some("sysdefault:CARD=Generic"), &table()), None);
    }

    #[test]
    fn a_device_that_names_no_card_is_not_reserved() {
        let cards = table();
        assert_eq!(card_to_reserve(None, &cards), None);
        assert_eq!(card_to_reserve(Some("default"), &cards), None);
        assert_eq!(card_to_reserve(Some("pipewire"), &cards), None);
        assert_eq!(card_to_reserve(Some("pulse:radio"), &cards), None);
        assert_eq!(card_to_reserve(Some("sysdefault:CARD=Gone"), &cards), None);
    }

    #[test]
    fn the_name_and_path_are_the_card_index() {
        assert_eq!(bus_name(2), "org.freedesktop.ReserveDevice1.Audio2");
        assert_eq!(object_path(12), "/org/freedesktop/ReserveDevice1/Audio12");
    }

    #[test]
    fn a_card_is_free_only_when_every_substream_says_closed() {
        assert!(statuses_say_free(["closed", "closed"]));
        assert!(statuses_say_free([" closed\n"]));
        assert!(!statuses_say_free(["closed", "RUNNING"]));
        assert!(!statuses_say_free(["PREPARED"]));
        // A card with no PCM files at all cannot be waited for.
        assert!(statuses_say_free(std::iter::empty()));
    }

    /// Bench only, and it takes the card away from the sound server for as long
    /// as it runs:
    ///
    /// ```text
    /// cargo test -p sdrcrow-audio --lib reserve -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "takes a card from the sound server; bench only (pass the card index as RESERVE_CARD)"]
    fn bench_probe() {
        let index: u32 =
            std::env::var("RESERVE_CARD").ok().and_then(|s| s.parse().ok()).unwrap_or(2);
        let hold: u64 =
            std::env::var("RESERVE_HOLD_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(500);
        println!("before: {:?}", pcm_statuses(index));
        let start = Instant::now();
        let acquired = take(index, "probe");
        println!("take: {:?} in {:?}", acquired.is_some(), start.elapsed());
        assert!(acquired.is_some(), "could not become the owner of Audio{index}");
        wait_free(index);
        println!("held: statuses {:?}", pcm_statuses(index));
        std::thread::sleep(Duration::from_millis(hold));
        drop(acquired);
        std::thread::sleep(Duration::from_millis(500));
        println!("released; statuses now {:?}", pcm_statuses(index));
    }

    /// Who holds the card's reservation, as the bus sees it.
    fn owner_now(card: u32) -> String {
        let out = std::process::Command::new("busctl")
            .args(["--user", "list"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        out.lines()
            .find(|l| l.starts_with(&bus_name(card)))
            // `busctl list` puts the owner's pid before its process name.
            .map(|l| l.split_whitespace().nth(2).unwrap_or("?").to_string())
            .unwrap_or_else(|| "nobody".into())
    }

    /// Bench only: the production path, end to end — the name the operator's
    /// config stores goes in, a running capture stream comes out, and the card
    /// is ours for as long as it is held.
    ///
    /// ```text
    /// SDCROW_BENCH_DEVICE='Generic AB13X USB Audio, USB Audio [Audio · 001f:0b21]' \
    ///   cargo test -p sdrcrow-audio --lib bench_open -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "opens the radio's sound card; bench only (pass SDCROW_BENCH_DEVICE)"]
    fn bench_open_takes_the_card_and_hands_it_back() {
        let name = std::env::var("SDCROW_BENCH_DEVICE")
            .expect("set SDCROW_BENCH_DEVICE to the stored device name");
        let card: u32 =
            std::env::var("RESERVE_CARD").ok().and_then(|s| s.parse().ok()).unwrap_or(2);

        println!("before: owner {}, statuses {:?}", owner_now(card), pcm_statuses(card));

        let (input, _samples) =
            crate::start_input_buffered(Some(&name), 48000).expect("the radio's card did not open");

        println!("open:   owner {}, statuses {:?}", owner_now(card), pcm_statuses(card));
        assert_ne!(owner_now(card), "wireplumber", "the sound server still holds the card");
        assert!(!HELD
            .get()
            .map(|h| h.lock().map(|m| m.is_empty()).unwrap_or(true))
            .unwrap_or(true));

        drop(input);
        std::thread::sleep(Duration::from_millis(500));
        println!("closed: owner {}, statuses {:?}", owner_now(card), pcm_statuses(card));
        assert_eq!(owner_now(card), "wireplumber", "the card did not go back to the sound server");
    }
}
