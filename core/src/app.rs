//! One wake of the device (spec 7.1 / 7.2), shared by the firmware and the
//! PC emulator: which button does what, stored photos, panel rest, offline or
//! Wi-Fi update, retries. Everything hardware-specific goes through `Device`.

use anyhow::{anyhow, Result};
use embedded_graphics::primitives::Rectangle;

use crate::beep::{self, Tone};
use crate::buttons::{self, Gesture, Press};
use crate::calendar::{self, DayEvent};
use crate::date::Date;
use crate::dither::{dither_area, veil_inks};
use crate::framebuf::FrameBuffer;
use crate::info::Info;
use crate::layout::{
    draw_battery, draw_error_badge, draw_events_box, draw_photo_counter, draw_photo_date, draw_weather_box, draw_weather_tab, events_rect,
    weather_rect, weather_top_rect, Backdrop, EventsInfo,
};
use crate::room_watch::{self, Room};
use crate::schedule::{self, UpdatePlan, WakePlan};
use crate::settings_screen::draw_settings_screen;
use crate::spend::Account;
use crate::weather::Forecast;
use crate::{battery, stock, tz};

/// The status LED.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Led {
    /// Ready: a press is done right away.
    Off,
    /// Busy (working, or the panel rests after a refresh): a press is ignored.
    On,
}

/// What woke the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    Timer,
    Button(Press),
    PowerOn,
}

/// Kept between wakes (NVS on the device, a file in the emulator).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    /// Unix time of the planned timer wake.
    pub target: i64,
    /// Failed updates in a row.
    pub attempt: u8,
    /// Photo screens stored in flash, and which of them were on the panel.
    pub stock_count: u8,
    pub seen: stock::Seen,
    /// Unix time of the last panel refresh.
    pub last_refresh: Option<i64>,
    /// Stored photo slot on the screen now (for next/previous browsing).
    pub current: u8,
    /// What the last sync could not get: shown on the screen until a sync
    /// gets it.
    pub failed: Failed,
    /// The final beep, played when the device is ready again (the panel's
    /// rest is over): `Some(true)` success, `Some(false)` error.
    pub ready_beep: Option<bool>,
    /// Settings mode ended: a full sync (as after a green press) is due at
    /// the next wake that is not early.
    pub pending_sync: bool,
    /// The stored photos have this firmware's layout (`STOCK_LAYOUT`: plain,
    /// the boxes' veil added when shown; the date left of the battery);
    /// false: stored by an older firmware — a new batch replaces them at the
    /// next update.
    pub plain_stock: bool,
    /// The firmware version that ran last ("" before the first).
    pub firmware: String,
    /// When a new firmware first ran (the screen says so for 12 h).
    pub updated_at: Option<i64>,
    /// On the charger: when the photo on the panel is drawn again with the
    /// battery level then (every `CHARGE_REDRAW_SECS`, once more when full).
    pub charge_at: Option<i64>,
    /// The battery is below `battery::MIN_SYNC_PERCENT` and its warning is
    /// on the panel (drawn once, not at every wake).
    pub low_battery_shown: bool,
    /// The battery level over the last week since the last charge (the days
    /// left in the battery icon).
    pub battery: battery::History,
    /// The room values on the panel (`None`: none shown): the low-power
    /// core wakes the device when the room differs (`room_watch`).
    pub shown_room: Option<Room>,
}

/// What the last sync could not get, each shown where it goes: no Wi-Fi
/// (no connection, or the Wi-Fi session failed as a whole) a crossed-out
/// Wi-Fi icon by the photo counter, too few new photos the counter in red,
/// the weather, the calendars (one of them is enough) or a person's
/// spending a red "!" on its box (which keeps what was fetched before).
/// Kept as one byte (NVS `sync_failed`: 1, no Wi-Fi, as before).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Failed(pub u8);

impl Failed {
    pub const WIFI: Failed = Failed(1);
    pub const WEATHER: Failed = Failed(2);
    pub const CALENDAR: Failed = Failed(4);
    pub const PHOTOS: Failed = Failed(8);

    /// The spending of person `i` (of `Config::spend_people`; the first 4).
    pub fn spend(i: usize) -> Failed {
        Failed(if i < 4 { 16 << i } else { 0 })
    }

    pub fn has(self, f: Failed) -> bool {
        self.0 & f.0 == f.0 && f.0 != 0
    }

    pub fn any(self) -> bool {
        self.0 != 0
    }
}

impl std::ops::BitOr for Failed {
    type Output = Failed;
    fn bitor(self, f: Failed) -> Failed {
        Failed(self.0 | f.0)
    }
}

impl std::ops::BitOrAssign for Failed {
    fn bitor_assign(&mut self, f: Failed) {
        self.0 |= f.0;
    }
}

/// On the charger the battery on the screen is brought up to date this often.
pub const CHARGE_REDRAW_SECS: u64 = 30 * 60;

/// The stored photos' layout, kept with them: 1 plain (no veil), 2 the date
/// left of the battery, 3 the date 14 px, 4 not bold, 5 left of the bigger
/// battery, 6 left of the wider battery (days left). Photos of another
/// layout are replaced.
pub const STOCK_LAYOUT: u8 = 6;

/// Settings the wake logic needs.
#[derive(Debug, Clone)]
pub struct Config<'a> {
    /// Local times `(hour, minute)` of the daily screen updates.
    pub update_times: &'a [(u8, u8)],
    /// Weather/calendar younger than this are reused without Wi-Fi.
    pub refresh_minutes: u32,
    /// Photo screens downloaded per batch.
    pub photo_batch: u8,
    /// Box opacity 0..=100 (100 = solid white boxes).
    pub opacity: u8,
    /// Shown in the events box header when there are no sun times.
    pub place: &'a str,
    /// E-paper care: wait between refreshes (the emulator can turn it off).
    pub panel_rest: bool,
    /// The calendar and weather boxes over the photo (off: the photo only).
    pub show_boxes: bool,
    /// The running firmware's version ("" for none: the emulator).
    pub firmware: &'a str,
    /// It was flashed by cable (not updated over Wi-Fi): no update line.
    pub by_cable: bool,
    /// The people of the spending logins, in the settings' order: a
    /// spending box each (none without logins).
    pub spend_people: &'a [&'a str],
}

/// How long the screen says that the firmware was updated.
pub const UPDATE_NOTICE_SECS: i64 = 12 * 3600;

/// A firmware version that did not run before: noted with the time (once
/// the time is known) for the update line; flashed `by_cable`, noted without
/// one (and none left from before: local builds share the version number of
/// the last published one). True if the state changed.
pub fn note_firmware(state: &mut State, firmware: &str, now: Option<i64>, by_cable: bool) -> bool {
    if firmware.is_empty() {
        return false;
    }
    if state.firmware == firmware {
        return by_cable && state.updated_at.take().is_some();
    }
    let updated_at = match (by_cable, now) {
        (true, _) => None,
        (false, Some(now)) => Some(now),
        (false, None) => return false,
    };
    state.firmware = firmware.to_string();
    state.updated_at = updated_at;
    true
}

/// The line on the screen for 12 h after an update (local time), e.g.
/// "Updated 28.11.2026 19:50 · version 112. This message will be hidden after 12h".
pub fn update_notice(state: &State, now: i64) -> Option<String> {
    let at = state.updated_at.filter(|&t| (0..UPDATE_NOTICE_SECS).contains(&(now - t)))?;
    let (d, secs) = tz::to_local(at);
    Some(format!(
        "Updated {:02}.{:02}.{} {:02}:{:02} · version {}. This message will be hidden after 12h",
        d.day,
        d.month,
        d.year,
        secs / 3600,
        secs % 3600 / 60,
        state.firmware
    ))
}

/// What a 10-s hold does (from sleep).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldAction {
    /// Green or right: settings mode.
    Settings(Via),
    /// Left: the calendar and weather boxes on or off (a full sync follows,
    /// the photos are prepared for it).
    ToggleBoxes,
}

/// Does button `p` get the hold sounds now (a beep when pressed, ticks from
/// 5 s, a long beep at 10 s; `buttons::HoldSounds`)? Asleep: every button;
/// in settings mode: green and right (their press or hold acts); busy: no.
pub fn hold_sounds(p: Press, busy: bool, settings: bool) -> bool {
    match (busy, settings) {
        (_, true) => p != Press::Previous,
        (false, false) => true,
        (true, false) => false,
    }
}

pub fn hold_action(p: Press) -> HoldAction {
    via_for(p).map_or(HoldAction::ToggleBoxes, HoldAction::Settings)
}

/// Sensor readings taken at the start of the wake.
#[derive(Debug, Clone, Copy, Default)]
pub struct Readings {
    /// RTC time; `None` if the RTC lost it.
    pub now: Option<i64>,
    pub battery_mv: Option<u32>,
    pub room_c: Option<f32>,
    /// The room's relative humidity (%).
    pub room_rh: Option<f32>,
    /// The charger charges the battery (false when full, off power, or
    /// unknown: a board without the I2C charger).
    pub charging: bool,
    /// Days the battery lasts at the last week's rate: worked out by the wake
    /// from `State::battery` (the device leaves it `None`).
    pub days_left: Option<u16>,
}

/// What one Wi-Fi session brought.
pub struct Online {
    /// Unix time of the fetch (from NTP if the RTC had lost it).
    pub now: i64,
    pub forecast: Option<Forecast>,
    /// Today's and tomorrow's events of all calendars; `None` if none could be read.
    pub events: Option<(Vec<DayEvent>, Vec<DayEvent>)>,
    /// New ready-to-show photo screens (empty unless asked for).
    pub batch: Vec<FrameBuffer>,
    /// Parts that did not come although others did (e.g. one calendar of
    /// two), for the device to report what `forecast`/`events` cannot show.
    pub missing: Vec<&'static str>,
    /// The card spending, one account per person of the settings (`spend`
    /// `None`: it failed); empty without logins.
    pub accounts: Vec<Account>,
}

/// The hardware: panel, buzzer, LED, flash storage, Wi-Fi.
pub trait Device {
    fn beep(&mut self, tones: &[Tone]);
    /// Sets the LED; it keeps that state through deep sleep.
    fn led(&mut self, led: Led);
    /// System clock, if it was ever set (fallback for a lost RTC).
    fn clock(&self) -> Option<i64>;
    /// Refreshes the panel (takes the screen over: no copy needed to keep it).
    fn show(&mut self, fb: FrameBuffer) -> Result<()>;
    fn load_screen(&mut self, slot: u8) -> Option<FrameBuffer>;
    fn save_screen(&mut self, slot: u8, fb: &FrameBuffer) -> Result<()>;
    fn load_info(&mut self) -> Option<Info>;
    fn save_info(&mut self, info: &Info);
    fn save_state(&mut self, state: &State);
    /// Wi-Fi on, fresh weather and calendars, and `batch` new photo screens
    /// (0 = none), Wi-Fi off. `now` is the RTC time if known.
    fn go_online(&mut self, now: Option<i64>, batch: u8) -> Result<Online>;
}

/// After a timer wake: seconds to sleep on if the RTC woke the chip early.
pub fn sleep_early(wake: Wake, now: Option<i64>, state: &State) -> Option<u64> {
    match (wake, schedule::on_timer_wake(now, state.target)) {
        (Wake::Timer, WakePlan::Sleep(secs)) => Some(secs),
        _ => None,
    }
}

/// A timer wake before the planned update (e.g. the one at the end of the
/// panel's rest): back to sleep with this LED, after this beep, if any.
pub struct EarlyWake {
    pub secs: u64,
    pub led: Led,
    pub beep: Option<&'static [Tone]>,
}

/// For a timer wake before the planned update; once the panel's rest is over
/// the device is ready: LED off and the pending final beep (taken from
/// `state`, which then needs saving).
/// `None` too when the battery is to be drawn again (`charge_redraw_due`).
pub fn early_wake(wake: Wake, now: Option<i64>, state: &mut State, charging: bool) -> Option<EarlyWake> {
    if charge_redraw_due(wake, now, state) {
        return None;
    }
    let secs = sleep_early(wake, now, state)?;
    let secs = watch_charge(state, now, charging, false, secs);
    let (led, secs) = led_while_asleep(now, state, secs);
    let beep = if led == Led::Off { state.ready_beep.take().map(final_beep) } else { None };
    Some(EarlyWake { secs, led, beep })
}

fn final_beep(ok: bool) -> &'static [Tone] {
    if ok {
        beep::SUCCESS
    } else {
        beep::ERROR
    }
}

/// How the work of a wake ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Done,
    Failed,
    /// Nothing done yet: the panel still rests, the update comes after it.
    Postponed,
}

/// One wake: does what the wake asks for, saves the state and returns how
/// long to deep-sleep (buttons stay armed). The LED is on until the device is
/// ready for a press again, which the final beep announces.
pub fn run(dev: &mut impl Device, state: &mut State, cfg: &Config, wake: Wake, r: Readings) -> u64 {
    let r = note_battery(dev, state, r);
    if note_firmware(state, cfg.firmware, r.now.or_else(|| dev.clock()), cfg.by_cable) {
        log::info!("firmware {} runs for the first time", cfg.firmware);
        dev.save_state(state);
    }
    let charge_at = state.charge_at;
    if let Some(e) = early_wake(wake, r.now, state, r.charging) {
        log::info!("woke {} s early", sleep_early(wake, r.now, state).unwrap_or(e.secs));
        if let Some(tones) = e.beep {
            dev.beep(tones);
        }
        if e.beep.is_some() || state.charge_at != charge_at {
            dev.save_state(state);
        }
        dev.led(e.led);
        return e.secs;
    }
    if charge_redraw_due(wake, r.now, state) {
        log::info!("on the charger: the battery drawn again");
        return redraw_photo(dev, state, cfg, r, false);
    }
    // a press while the panel still rests: busy, the press is ignored
    if let (Wake::Button(p), Some(left)) = (wake, r.now.filter(|_| cfg.panel_rest).and_then(|now| resting(now, state))) {
        log::info!("{p:?} pressed while the panel rests ({left} s left): ignored");
        dev.beep(beep::BUSY);
        dev.led(Led::On);
        return left;
    }
    // the beep that says "I saw the press" came when the button went down
    // (the device plays it while it watches the button, see `HoldSounds`)
    dev.led(Led::On);
    let refreshed = state.last_refresh;
    let (secs, now, outcome) = run_lit(dev, state, cfg, wake, r);
    let drawn = state.last_refresh != refreshed;
    let secs = watch_charge(state, dev.clock().or(now), r.charging, drawn, secs);
    match outcome {
        Outcome::Done => state.ready_beep = Some(true),
        Outcome::Failed => state.ready_beep = Some(false),
        Outcome::Postponed => {}
    }
    let rest_left = dev.clock().or(now).filter(|_| cfg.panel_rest).and_then(|now| resting(now, state));
    let secs = match rest_left {
        Some(left) => {
            log::info!("busy while the panel rests: LED on, ready in {left} s");
            secs.min(left)
        }
        None => {
            if let Some(ok) = state.ready_beep.take() {
                dev.beep(final_beep(ok));
            }
            dev.led(Led::Off);
            secs
        }
    };
    dev.save_state(state);
    secs
}

/// A press while the device is awake (a wake is running): ignored, the wake
/// goes on; the device plays the returned tones (the busy pips).
pub fn press_while_awake(p: Press) -> &'static [Tone] {
    log::info!("{p:?} pressed while awake: ignored");
    beep::BUSY
}

/// Where settings mode serves the settings page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// The device's own open Wi-Fi network (green held 10 s).
    AccessPoint,
    /// The configured home Wi-Fi (right held 10 s).
    HomeWifi,
}

/// The access point's network name and the page's address on it.
pub const AP_SSID: &str = "frogterm-setup";
pub const AP_ADDRESS: &str = "http://192.168.4.1/";
/// Settings mode ends by itself after this long without a page request.
pub const SETTINGS_IDLE_SECS: u64 = 15 * 60;

/// The settings mode a 10-s hold opens.
pub fn via_for(p: Press) -> Option<Via> {
    match p {
        Press::Update => Some(Via::AccessPoint),
        Press::Next => Some(Via::HomeWifi),
        Press::Previous => None,
    }
}

/// The hold was seen (its long beep has played): the LED on (busy), before
/// the network starts.
pub fn start_settings(dev: &mut impl Device) {
    log::info!("settings mode");
    dev.led(Led::On);
}

/// The settings screen on the panel at once (even while the panel rests:
/// rare and asked for), showing where the page is.
pub fn show_settings(
    dev: &mut impl Device,
    state: &mut State,
    network: &str,
    address: &str,
    firmware: &str,
    now: Option<i64>,
) -> Result<()> {
    let mut fb = FrameBuffer::new(crate::framebuf::Ink::White);
    draw_settings_screen(&mut fb, network, address, firmware);
    dev.show(fb)?;
    state.shown_room = None;
    if let Some(now) = now {
        state.last_refresh = Some(now);
    }
    dev.save_state(state);
    Ok(())
}

/// Settings mode could not start (e.g. the home Wi-Fi cannot be joined):
/// the error beep, the panel as it was; returns the seconds to sleep until
/// the planned wake.
pub fn settings_failed(dev: &mut impl Device, state: &mut State, now: Option<i64>) -> u64 {
    dev.beep(beep::ERROR);
    let secs = match now {
        Some(now) => (state.target - now).max(1) as u64,
        None => schedule::when_time_unknown(),
    };
    let (led, secs) = led_while_asleep(now, state, secs);
    dev.led(led);
    secs
}

/// What a gesture does in settings mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InSettings {
    /// Green pressed: settings mode ends (the sync with the settings follows).
    Finish,
    /// Green or right held 10 s: settings mode on this network (as from sleep).
    Open(Via),
    /// Anything else: the busy pips.
    Busy,
}

/// What `g` does in settings mode: the same holds as from sleep, green to finish.
pub fn in_settings(g: Gesture) -> InSettings {
    match g {
        Gesture::Press(Press::Update) => InSettings::Finish,
        Gesture::Hold(p) => via_for(p).map_or(InSettings::Busy, InSettings::Open),
        Gesture::Press(_) => InSettings::Busy,
    }
}

/// Settings mode ended with usable settings: a full sync (as after a green
/// press) is due once the panel's rest after the settings screen is over.
/// Saves that and returns the seconds to sleep until then (at least 1).
pub fn end_settings(dev: &mut impl Device, state: &mut State, cfg: &Config, now: Option<i64>) -> u64 {
    log::info!("settings mode ends: a full sync is due");
    state.pending_sync = true;
    let left = now.filter(|_| cfg.panel_rest).and_then(|now| resting(now, state)).unwrap_or(0);
    state.target = now.map_or(0, |now| now + left as i64);
    dev.save_state(state);
    left.max(1)
}

/// `end_settings`, then that wake at once (the emulator: no deep sleep
/// between). Returns the seconds to sleep.
pub fn leave_settings(dev: &mut impl Device, state: &mut State, cfg: &Config, r: Readings) -> u64 {
    end_settings(dev, state, cfg, r.now.or_else(|| dev.clock()));
    run(dev, state, cfg, Wake::Timer, r)
}

/// Seconds the panel still rests (the device is busy), if it does: a hold
/// checks this before it changes anything.
pub fn panel_resting(cfg: &Config, state: &State, now: Option<i64>) -> Option<u64> {
    now.filter(|_| cfg.panel_rest).and_then(|now| resting(now, state))
}

/// Left held 10 s (the boxes were just turned on or off): the photo on the
/// panel drawn again, with or without them. No Wi-Fi, no other photo.
/// Returns the seconds to sleep.
pub fn redraw(dev: &mut impl Device, state: &mut State, cfg: &Config, r: Readings) -> u64 {
    let r = note_battery(dev, state, r);
    redraw_photo(dev, state, cfg, r, true)
}

/// The battery level noted in the state's history (saved when it took a
/// sample), and `r` with the days left it gives.
fn note_battery(dev: &mut impl Device, state: &mut State, mut r: Readings) -> Readings {
    let (Some(now), Some(mv)) = (r.now, r.battery_mv) else { return r };
    let pct = battery::percent(mv);
    if state.battery.record(now, pct, r.charging) {
        dev.save_state(state);
    }
    r.days_left = state.battery.days_left(now, pct);
    let since = state.battery.samples.first().map_or(0.0, |&(t, _)| (now - t) as f32 / 86_400.0);
    log::info!("battery {pct} %: {:?} days left ({} samples over {since:.1} days)", r.days_left, state.battery.samples.len());
    r
}

/// A timer wake on the charger, at `state.charge_at`, before the planned
/// update (the panel not resting): the battery is to be drawn again.
fn charge_redraw_due(wake: Wake, now: Option<i64>, state: &State) -> bool {
    let Some(now) = now else { return false };
    wake == Wake::Timer
        && sleep_early(wake, Some(now), state).is_some()
        && state.charge_at.is_some_and(|t| t - now <= schedule::EARLY_SLACK_SECS)
        && resting(now, state).is_none()
}

/// On the charger: the next battery redraw planned (or kept), and `secs`
/// shortened to wake for it. Off the charger a redraw planned still comes
/// (it shows the battery full), unless the panel was just `drawn`.
fn watch_charge(state: &mut State, now: Option<i64>, charging: bool, drawn: bool, secs: u64) -> u64 {
    let Some(now) = now else { return secs };
    state.charge_at = match (charging, state.charge_at) {
        (true, Some(t)) if !drawn && t > now => Some(t),
        (true, _) => Some(now + CHARGE_REDRAW_SECS as i64),
        (false, _) if drawn => None,
        (false, at) => at,
    };
    match state.charge_at {
        Some(t) => secs.min((t - now).max(60) as u64),
        None => secs,
    }
}

/// The room as the screen shows it (rounded humidity), if both are known.
pub fn room_of(r: &Readings) -> Option<Room> {
    let (c, rh) = (r.room_c?, r.room_rh?);
    Some(Room { centi_c: (c * 100.0).round() as i32, rh_pct: rh.round().clamp(0.0, 100.0) as u8 })
}

/// The room values `compose` draws: with the boxes, not under the
/// low-battery warning, both known.
fn shown_room(cfg: &Config, r: &Readings) -> Option<Room> {
    let warning = r.battery_mv.is_some_and(battery::too_low_to_sync);
    room_of(r).filter(|_| cfg.show_boxes && !warning)
}

/// Woken by the low-power core, which found the room changed: the photo on
/// the panel drawn again (as `redraw`, without the beep) if this core's
/// own reading confirms it and the panel does not rest; else back to sleep
/// until the planned wake. Returns the seconds to sleep.
pub fn room_wake(dev: &mut impl Device, state: &mut State, cfg: &Config, r: Readings) -> u64 {
    let r = note_battery(dev, state, r);
    let now = r.now.or_else(|| dev.clock());
    let confirmed = matches!((state.shown_room, room_of(&r)), (Some(shown), Some(room)) if room_watch::changed(shown, room));
    let rest = now.filter(|_| cfg.panel_rest).and_then(|now| resting(now, state));
    log::info!("room wake: shown {:?}, now {:?}, changed {confirmed}, rest {rest:?}", state.shown_room, room_of(&r));
    if !confirmed || rest.is_some() {
        let secs = now.map_or_else(schedule::when_time_unknown, |now| (state.target - now).max(1) as u64);
        let (led, secs) = led_while_asleep(now, state, secs);
        dev.led(led);
        return secs;
    }
    redraw_photo(dev, state, cfg, r, false)
}

/// The photo on the panel drawn again (current battery, weather, events);
/// with `beep` the final beep says if that worked (a redraw asked for).
fn redraw_photo(dev: &mut impl Device, state: &mut State, cfg: &Config, r: Readings, beep: bool) -> u64 {
    let now = r.now.or_else(|| dev.clock());
    dev.led(Led::On);
    let shown = match (now, dev.load_screen(state.current)) {
        (Some(now), Some(photo)) => {
            let info = dev.load_info().unwrap_or(Info::empty(tz::to_local(now).0));
            let fb = compose(
                cfg,
                photo,
                &info,
                now,
                r,
                (state.current + 1, state.stock_count),
                state.failed,
                update_notice(state, now).as_deref(),
            );
            match dev.show(fb) {
                Ok(()) => {
                    state.last_refresh = Some(now);
                    state.shown_room = shown_room(cfg, &r);
                    true
                }
                Err(e) => {
                    log::warn!("redraw: {e:#}");
                    false
                }
            }
        }
        _ => {
            log::warn!("redraw: no stored photo or no time");
            false
        }
    };
    if beep {
        state.ready_beep = Some(shown);
    }
    let secs = now.map_or_else(schedule::when_time_unknown, |now| (state.target - now).max(1) as u64);
    // tried: also a photo that could not be drawn ends the charge wakes
    let secs = watch_charge(state, now, r.charging, true, secs);
    let (led, secs) = led_while_asleep(now, state, secs);
    if led == Led::Off {
        if let Some(ok) = state.ready_beep.take() {
            dev.beep(final_beep(ok));
        }
    }
    dev.led(led);
    dev.save_state(state);
    secs
}

/// Seconds the panel still rests after its last refresh, if it does.
fn resting(now: i64, state: &State) -> Option<u64> {
    schedule::panel_rest(now, state.last_refresh, schedule::PANEL_REST_SECS)
}

/// The LED for the coming deep sleep and how long to sleep: on while the
/// panel rests after its last refresh (with a wake when the rest ends, to
/// switch it off), else off.
pub fn led_while_asleep(now: Option<i64>, state: &State, secs: u64) -> (Led, u64) {
    match now.and_then(|now| resting(now, state)) {
        Some(left) => (Led::On, secs.min(left)),
        None => (Led::Off, secs),
    }
}

/// Returns the seconds to sleep and the time as known at the end.
fn run_lit(dev: &mut impl Device, state: &mut State, cfg: &Config, wake: Wake, r: Readings) -> (u64, Option<i64>, Outcome) {
    let press = match wake {
        Wake::Button(p) => Some(p),
        Wake::Timer | Wake::PowerOn => None,
    };
    log::info!("{wake:?}, button: {press:?}");
    let any_now = r.now.or_else(|| dev.clock());

    log::info!("battery {:?} mV = {:?} %", r.battery_mv, r.battery_mv.map(battery::percent));
    if r.battery_mv.is_some_and(battery::too_low_to_sync) {
        log::warn!("battery below {} %: no sync, the warning on the screen", battery::MIN_SYNC_PERCENT);
        if press.is_some() || !state.low_battery_shown {
            // saved first: a brown-out half way does not try again and again
            state.low_battery_shown = true;
            dev.save_state(state);
            show_current(dev, state, cfg, any_now, r);
        }
        return (sleep_until_next(dev, state, any_now, cfg.update_times), any_now, Outcome::Failed);
    }
    state.low_battery_shown = false;

    // if this update hangs or crashes, the watchdog's 30-minute sleep must
    // count as a retry, not as an early wake before the daily update
    let provisional = schedule::after_failure(any_now, state.attempt.saturating_add(1), cfg.update_times);
    state.target = provisional.target;
    dev.save_state(state);

    // e-paper care: rest between refreshes (presses during it never get here)
    if let Some(now) = r.now.filter(|_| cfg.panel_rest) {
        if let Some(wait) = resting(now, state) {
            log::info!("panel refreshed {} s ago, updating in {wait} s", schedule::PANEL_REST_SECS - wait as i64);
            state.target = now + wait as i64;
            dev.save_state(state);
            return (wait, Some(now), Outcome::Postponed);
        }
    }

    let stored_info = dev.load_info();

    // side buttons: browse the stored photos, no Wi-Fi
    if let Some(dir @ (Press::Next | Press::Previous)) = press {
        let outcome = match browse(dev, state, cfg, dir, any_now, stored_info, r) {
            Ok(()) => Outcome::Done,
            Err(e) => {
                log::warn!("browse: {e:#}");
                Outcome::Failed
            }
        };
        return (sleep_until_next(dev, state, any_now, cfg.update_times), any_now, outcome);
    }

    // green button: always a full sync: weather and calendar, a stored photo
    // not seen yet shown (a new one if every one was seen), new photos for
    // the seen ones. Timer: a stored photo not seen yet; once all were seen
    // (also by browsing), a new batch. What this wake has to fetch: nothing,
    // weather+calendar, or also photos
    // photos stored by an older firmware (lightened under the boxes) count
    // as seen: the next update brings a plain batch
    let unseen_slot = stock::next_unseen(state.seen, state.stock_count, state.current).filter(|_| state.plain_stock);
    let photos_left = if unseen_slot.is_some() { stock::unseen(state.seen, state.stock_count) } else { 0 };
    // so is the wake after settings mode
    let pending_sync = std::mem::take(&mut state.pending_sync);
    let mut plan = match r.now {
        // the green button always syncs: new photos, weather and calendar
        _ if press == Some(Press::Update) || pending_sync => UpdatePlan::RefreshAll,
        Some(now) => schedule::plan_update(
            now,
            stored_info.as_ref().map(|i| (i.fetched_at, i.date)),
            photos_left,
            i64::from(cfg.refresh_minutes) * 60,
        ),
        None if photos_left == 0 => UpdatePlan::RefreshAll,
        None => UpdatePlan::RefreshInfo,
    };
    // the stored photo not seen yet (192 KB from flash), shown also by a
    // sync; unreadable means new photos, that slot among the replaced ones
    let next_photo = unseen_slot.and_then(|slot| {
        let fb = dev.load_screen(slot).map(|fb| (slot, fb));
        if fb.is_none() {
            log::warn!("stored photo {slot} unreadable, a sync replaces it");
            state.seen = stock::mark(state.seen, slot);
        }
        fb
    });
    if next_photo.is_none() {
        plan = UpdatePlan::RefreshAll;
    }
    log::info!("plan {plan:?}: {photos_left} of {} stored photos not seen yet", state.stock_count);

    match update(dev, state, cfg, plan, r, stored_info, next_photo) {
        Ok(now) => {
            state.attempt = 0;
            (sleep_until_next(dev, state, Some(now), cfg.update_times), Some(now), Outcome::Done)
        }
        Err(e) => {
            log::error!("update failed: {e:#}");
            show_current(dev, state, cfg, any_now.or_else(|| dev.clock()), r);
            state.attempt = state.attempt.saturating_add(1);
            let retry = schedule::after_failure(any_now, state.attempt, cfg.update_times);
            if schedule::retry_after_failure(state.attempt).is_none() {
                state.attempt = 0; // back to the daily schedule
            }
            state.target = retry.target;
            dev.save_state(state);
            (retry.secs, any_now, Outcome::Failed)
        }
    }
}

/// Next/previous stored photo with the stored weather and calendar.
#[allow(clippy::too_many_arguments)]
fn browse(
    dev: &mut impl Device,
    state: &mut State,
    cfg: &Config,
    dir: Press,
    now: Option<i64>,
    stored_info: Option<Info>,
    r: Readings,
) -> Result<()> {
    let now = now.ok_or_else(|| anyhow!("time unknown"))?;
    let slot = buttons::browse(state.current, state.stock_count, dir).ok_or_else(|| anyhow!("no stored photos"))?;
    let photo = dev.load_screen(slot).ok_or_else(|| anyhow!("stored photo {slot} unreadable"))?;
    log::info!("{dir:?}: stored photo {} of {}", slot + 1, state.stock_count);
    let info = stored_info.unwrap_or(Info::empty(tz::to_local(now).0));
    let fb = compose(cfg, photo, &info, now, r, (slot + 1, state.stock_count), state.failed, update_notice(state, now).as_deref());
    dev.show(fb)?;
    state.current = slot;
    state.seen = stock::mark(state.seen, slot);
    state.last_refresh = Some(now);
    state.shown_room = shown_room(cfg, &r);
    Ok(())
}

/// The photo already on the panel again, with the stored weather and events
/// (or the battery warning): after a failed update with what failed
/// (`State::failed`, e.g. the crossed-out Wi-Fi icon), so the failure is
/// visible. Nothing is drawn if there is no stored photo or no time.
fn show_current(dev: &mut impl Device, state: &mut State, cfg: &Config, now: Option<i64>, r: Readings) {
    let Some(now) = now else { return };
    let Some(photo) = dev.load_screen(state.current) else { return };
    let info = dev.load_info().unwrap_or(Info::empty(tz::to_local(now).0));
    let fb = compose(cfg, photo, &info, now, r, (state.current + 1, state.stock_count), state.failed, update_notice(state, now).as_deref());
    match dev.show(fb) {
        Ok(()) => {
            state.last_refresh = Some(now);
            state.shown_room = shown_room(cfg, &r);
        }
        Err(e) => log::warn!("could not redraw the screen: {e:#}"),
    }
}

/// Green button / timer: fetch what the plan says, show a photo; returns the time.
#[allow(clippy::too_many_arguments)]
fn update(
    dev: &mut impl Device,
    state: &mut State,
    cfg: &Config,
    plan: UpdatePlan,
    r: Readings,
    stored_info: Option<Info>,
    next_photo: Option<(u8, FrameBuffer)>,
) -> Result<i64> {
    let (now, info, batch) = match plan {
        UpdatePlan::Offline => {
            let now = r.now.ok_or_else(|| anyhow!("time unknown"))?;
            (now, stored_info.ok_or_else(|| anyhow!("no stored info"))?, None)
        }
        UpdatePlan::RefreshInfo | UpdatePlan::RefreshAll => {
            let all = plan == UpdatePlan::RefreshAll;
            // the photo not seen yet that this sync shows stays
            let keep = next_photo.as_ref().map(|&(slot, _)| slot);
            let slots = if all {
                stock::to_replace(state.seen, state.stock_count, state.current, cfg.photo_batch, state.plain_stock)
                    .into_iter()
                    .filter(|&slot| Some(slot) != keep)
                    .collect()
            } else {
                Vec::new()
            };
            let stored_accounts = stored_info.as_ref().map(|i| i.accounts.clone()).unwrap_or_default();
            let o = match dev.go_online(r.now, slots.len() as u8) {
                Ok(o) => o,
                Err(e) => {
                    // what failed before is still not fetched
                    state.failed |= Failed::WIFI;
                    return Err(e);
                }
            };
            let mut missing = o.missing.clone();
            let mut failed = Failed::default();
            if o.forecast.is_none() {
                missing.push("weather");
                failed |= Failed::WEATHER;
            }
            if o.events.is_none() || !o.missing.is_empty() {
                failed |= Failed::CALENDAR;
            }
            if o.events.is_none() {
                missing.push("calendars");
            }
            if o.batch.len() < slots.len() {
                missing.push("photos");
                failed |= Failed::PHOTOS;
            }
            for a in o.accounts.iter().filter(|a| a.spend.is_none()) {
                missing.push("spending");
                if let Some(i) = cfg.spend_people.iter().position(|p| *p == a.name) {
                    failed |= Failed::spend(i);
                }
            }
            missing.dedup();
            if !missing.is_empty() {
                log::warn!("sync incomplete, missing: {}", missing.join(", "));
            }
            state.failed = failed;
            let mut info = fresh_info(o.now, o.forecast, o.events, stored_info);
            // a person whose fetch failed keeps the spending fetched last
            info.accounts = o
                .accounts
                .into_iter()
                .map(|a| match a.spend {
                    Some(_) => a,
                    None => stored_accounts.iter().find(|s| s.name == a.name).cloned().unwrap_or(a),
                })
                .collect();
            dev.save_info(&info);
            (o.now, info, all.then(|| slots.into_iter().zip(o.batch).collect::<Vec<_>>()))
        }
    };

    let photo = match batch {
        Some(batch) => store_new_photos(dev, state, cfg.photo_batch, batch, next_photo),
        None => next_photo,
    };
    let (slot, photo) = photo.ok_or_else(|| anyhow!("no photo to show"))?;
    log::info!("showing stored photo {} of {}", slot + 1, state.stock_count);

    let fb = compose(cfg, photo, &info, now, r, (slot + 1, state.stock_count), state.failed, update_notice(state, now).as_deref());
    dev.show(fb)?;
    state.current = slot;
    state.seen = stock::mark(state.seen, slot);
    state.last_refresh = Some(now);
    state.shown_room = shown_room(cfg, &r);
    Ok(now)
}

/// Stores the new photos of a sync in their slots (`stock::to_replace`):
/// they count as not seen, the photos not shown yet stay. Returns the photo
/// to show: `unseen` (a stored one not shown yet, if still kept), else the
/// first new one, else one not seen yet, else the next stored.
fn store_new_photos(
    dev: &mut impl Device,
    state: &mut State,
    batch_size: u8,
    batch: Vec<(u8, FrameBuffer)>,
    unseen: Option<(u8, FrameBuffer)>,
) -> Option<(u8, FrameBuffer)> {
    let mut count = if state.plain_stock { state.stock_count.min(batch_size) } else { 0 };
    let mut saved = Vec::new();
    for (slot, fb) in batch {
        // the empty slots come last, in order: the stock stays 0..count
        if slot > count {
            break;
        }
        if let Err(e) = dev.save_screen(slot, &fb) {
            log::warn!("could not store photo {slot}: {e:#}");
            break;
        }
        count = count.max(slot + 1);
        state.seen &= !stock::mark(0, slot);
        saved.push((slot, fb));
    }
    if !state.plain_stock {
        // photos lightened by an older firmware stay only if none came
        if saved.is_empty() {
            count = state.stock_count;
        } else {
            state.plain_stock = true;
        }
    }
    state.stock_count = count;
    log::info!("stored {} new photos, {} of {count} not seen yet", saved.len(), stock::unseen(state.seen, count));
    if let Some(kept) = unseen.filter(|&(slot, _)| slot < count) {
        return Some(kept);
    }
    if let Some(first) = saved.into_iter().next() {
        return Some(first);
    }
    if count == 0 {
        return None;
    }
    log::warn!("no new photos, showing a stored one");
    let slot = stock::next_unseen(state.seen, count, state.current).unwrap_or_else(|| {
        state.seen = 0;
        (state.current + 1) % count
    });
    dev.load_screen(slot).map(|fb| (slot, fb))
}

/// Sleep until the next scheduled update (an hour if the time is unknown).
fn sleep_until_next(dev: &mut impl Device, state: &mut State, now: Option<i64>, times: &[(u8, u8)]) -> u64 {
    let Some(now) = now else {
        log::warn!("time unknown, retrying in an hour");
        dev.save_state(state);
        return schedule::when_time_unknown();
    };
    state.target = schedule::next_update(now, times);
    dev.save_state(state);
    let (d, s) = tz::to_local(state.target);
    log::info!("sleeping until {} {:02}:{:02} local", d.label(), s / 3600, s % 3600 / 60);
    (state.target - now).max(1) as u64
}

/// Weather and calendar of a fetch; whatever failed falls back to the stored
/// ones (events only of today and tomorrow).
pub fn fresh_info(now: i64, forecast: Option<Forecast>, events: Option<(Vec<DayEvent>, Vec<DayEvent>)>, stored: Option<Info>) -> Info {
    let today = tz::to_local(now).0;
    let (stored_forecast, stored_events) = match stored {
        Some(i) => {
            let days = today.days_since_epoch() - i.date.days_since_epoch();
            (
                i.forecast,
                match days {
                    0 => (i.events, i.tomorrow),
                    1 => (i.tomorrow, None),
                    _ => (None, None),
                },
            )
        }
        None => (None, (None, None)),
    };
    let (events, tomorrow) = match events {
        Some((a, b)) => (Some(a), Some(b)),
        None => stored_events,
    };
    Info { fetched_at: now, date: today, forecast: forecast.or(stored_forecast), events, tomorrow, accounts: Vec::new() }
}

/// Where the spending boxes of `cfg.spend_people` go (the first
/// `SPEND_BOXES` people).
fn spend_rects(cfg: &Config) -> impl Iterator<Item = Rectangle> {
    let n = cfg.spend_people.len().min(crate::layout::SPEND_BOXES);
    (0..n).map(move |i| crate::layout::spend_rect(i, n))
}

/// Puts one downloaded photo (`rgb`, sized to `area`) into a screen: lightened
/// under the boxes when they are see-through, dithered to the panel's inks,
/// with the date it was taken.
pub fn place_photo(fb: &mut FrameBuffer, area: &Rectangle, rgb: Vec<u8>, taken: Option<Date>) -> Result<()> {
    dither_area(&rgb, area, fb)?;
    if let Some(taken) = taken {
        draw_photo_date(fb, area, taken);
    }
    Ok(())
}

/// Draws the events and weather boxes and the photo counter (`n` of `total`
/// stored photos) over a stored photo screen, and what `failed` (see
/// `Failed`).
#[allow(clippy::too_many_arguments)]
pub fn compose(
    cfg: &Config,
    mut fb: FrameBuffer,
    info: &Info,
    now: i64,
    r: Readings,
    (n, total): (u8, u8),
    failed: Failed,
    update: Option<&str>,
) -> FrameBuffer {
    let (today, secs) = tz::to_local(now);
    let now_hm = ((secs / 3600) as u8, (secs % 3600 / 60) as u8);
    // sunrise/sunset when the weather is known (the place name when not)
    let sun = info.forecast.as_ref().and_then(|f| f.sun_on(today)).map(|s| (s.rise, s.set));
    draw_photo_counter(&mut fb, n, total, failed.has(Failed::WIFI), failed.has(Failed::PHOTOS));
    if let Some(mv) = r.battery_mv {
        draw_battery(&mut fb, battery::shown_percent(mv, r.charging), r.days_left);
    }
    if let Some(text) = update {
        crate::layout::draw_update_notice(&mut fb, text);
    }
    // too low to sync: a warning in place of the boxes, whether they are on or not
    if r.battery_mv.is_some_and(battery::too_low_to_sync) {
        crate::layout::draw_low_battery(&mut fb);
        return fb;
    }
    if !cfg.show_boxes {
        return fb;
    }
    // the photo lightened under the boxes (stored plain: shown with or without them)
    if cfg.opacity < 100 {
        for boxed in [events_rect(), weather_rect()].into_iter().chain(spend_rects(cfg)) {
            veil_inks(&mut fb, &boxed, cfg.opacity);
        }
    }
    let backdrop = if cfg.opacity >= 100 { Backdrop::Solid } else { Backdrop::Clear };
    let status = if sun.is_some() { "" } else { cfg.place };
    // only what is still ahead: today's events not yet over, else tomorrow's
    let (events, tomorrow) = info.events_for(today);
    let agenda = calendar::agenda(events, tomorrow, now_hm);
    // the first column: the time it is drawn (a redraw without Wi-Fi takes
    // its hours from the stored forecast), the outdoor temperature (measured while fresh)
    let outdoor = info.forecast.as_ref().and_then(|f| f.measured(now));
    let forecast = info.forecast.as_ref().and_then(|f| f.window(now));
    draw_weather_box(&mut fb, forecast, outdoor, Some(now_hm), backdrop);
    // in a tab on the box: unusual humidity or strong wind at the third
    // column (+6 h), after the room's temperature and humidity (big)
    let ahead = info.forecast.as_ref().and_then(|f| f.window(now)).and_then(|mut w| w.nth(2));
    draw_weather_tab(&mut fb, ahead, r.room_c.zip(r.room_rh));
    draw_events_box(
        &mut fb,
        &EventsInfo { date: &today.day_label(), status, events: agenda.events.as_deref(), tomorrow: agenda.tomorrow, sun },
        backdrop,
    );
    for (i, (name, r)) in cfg.spend_people.iter().zip(spend_rects(cfg)).enumerate() {
        let spend = info.accounts.iter().find(|a| a.name == *name).and_then(|a| a.spend.as_ref());
        crate::layout::draw_spend_box(&mut fb, &r, name, spend, backdrop);
        if failed.has(Failed::spend(i)) {
            draw_error_badge(&mut fb, &r);
        }
    }
    // the badges last: on the box edges, over the neighbours' outlines
    if failed.has(Failed::CALENDAR) {
        draw_error_badge(&mut fb, &events_rect());
    }
    if failed.has(Failed::WEATHER) {
        draw_error_badge(&mut fb, &weather_top_rect(ahead, r.room_c.zip(r.room_rh)));
    }
    fb
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framebuf::Ink;
    use std::collections::HashMap;

    /// A screen marked with its stored slot number.
    fn screen(n: u8) -> FrameBuffer {
        let mut fb = FrameBuffer::new(Ink::White);
        fb.set(100 + u32::from(n), 200, Ink::Black);
        fb
    }

    /// Which marked screen `fb` shows.
    fn marker(fb: &FrameBuffer) -> Option<u8> {
        (0..20).find(|&n| fb.get(100 + u32::from(n), 200) == Ink::Black)
    }

    #[derive(Default)]
    struct Fake {
        screens: HashMap<u8, FrameBuffer>,
        info: Option<Info>,
        shown: Vec<Option<u8>>,
        /// Per refresh: was the crossed-out Wi-Fi icon on it?
        no_wifi: Vec<bool>,
        beeps: Vec<&'static str>,
        online_calls: Vec<u8>,
        offline: bool,
        /// Online, but the weather did not come.
        weather_down: bool,
        /// Online, but this many photos of the batch did not come.
        photos_lost: u8,
        /// Online, but the device reports these parts missing.
        missing: Vec<&'static str>,
        /// Marker of the first screen of the next batch.
        next_batch: u8,
        /// What a sync brings of the card spending.
        accounts: Vec<Account>,
        saved: Option<State>,
        /// LED changes.
        leds: Vec<Led>,
        /// The last screen shown.
        last: Option<FrameBuffer>,
    }

    impl Device for Fake {
        fn beep(&mut self, tones: &[Tone]) {
            let name = [(beep::PRESS, "press"), (beep::BUSY, "busy"), (beep::SUCCESS, "ok"), (beep::ERROR, "error")]
                .iter()
                .find(|(t, _)| *t == tones)
                .map_or("?", |(_, n)| n);
            self.beeps.push(name);
        }
        fn led(&mut self, led: Led) {
            if self.leds.last() != Some(&led) {
                self.leds.push(led);
            }
        }
        fn clock(&self) -> Option<i64> {
            None
        }
        fn show(&mut self, fb: FrameBuffer) -> Result<()> {
            self.shown.push(marker(&fb));
            self.no_wifi.push(no_wifi_icon(&fb));
            self.last = Some(fb);
            Ok(())
        }
        fn load_screen(&mut self, slot: u8) -> Option<FrameBuffer> {
            self.screens.get(&slot).cloned()
        }
        fn save_screen(&mut self, slot: u8, fb: &FrameBuffer) -> Result<()> {
            self.screens.insert(slot, fb.clone());
            Ok(())
        }
        fn load_info(&mut self) -> Option<Info> {
            self.info.clone()
        }
        fn save_info(&mut self, info: &Info) {
            self.info = Some(info.clone());
        }
        fn save_state(&mut self, state: &State) {
            self.saved = Some(state.clone());
        }
        fn go_online(&mut self, now: Option<i64>, batch: u8) -> Result<Online> {
            self.online_calls.push(batch);
            if self.offline {
                anyhow::bail!("no Wi-Fi");
            }
            let first = self.next_batch;
            Ok(Online {
                now: now.unwrap_or(T0),
                forecast: (!self.weather_down).then(forecast),
                events: Some((vec![], vec![])),
                batch: (0..batch.saturating_sub(self.photos_lost)).map(|i| screen(first + i)).collect(),
                missing: self.missing.clone(),
                accounts: self.accounts.clone(),
            })
        }
    }

    /// A forecast without hours or sun times (nothing red on the screen).
    fn forecast() -> Forecast {
        Forecast { now: "10:00".into(), now_temp_c: None, utc_offset_secs: 7200, start_unix: T0, slots: vec![], sun: vec![] }
    }

    /// Red in the top-left corner from `x`: the counter is no wider than
    /// "10/10", the crossed-out Wi-Fi icon after it.
    fn red_in_counter_from(fb: &FrameBuffer, x: i32, w: u32) -> bool {
        let r = crate::layout::photo_counter_rect();
        let (x0, y0) = ((r.top_left.x + x) as u32, r.top_left.y as u32);
        (y0..y0 + r.size.height).any(|y| (x0..x0 + w).any(|x| fb.get(x, y) == Ink::Red))
    }

    fn no_wifi_icon(fb: &FrameBuffer) -> bool {
        let after = 2 + crate::layout::small_text_width("10/10");
        red_in_counter_from(fb, after, crate::layout::photo_counter_rect().size.width - after as u32)
    }

    /// The counter's first digit is red.
    fn red_counter(fb: &FrameBuffer) -> bool {
        red_in_counter_from(fb, 2, crate::layout::small_text_width("1") as u32)
    }

    /// The red "!" on box `r`'s top edge.
    fn badge(fb: &FrameBuffer, r: &Rectangle) -> bool {
        let c = crate::layout::badge_center(r);
        (c.y - 6..=c.y + 6).any(|y| (c.x - 6..=c.x + 6).any(|x| fb.get(x as u32, y as u32) == Ink::Red))
    }

    /// The badges on the screen: events, spending boxes of `n` people, weather (under the room's tab).
    fn badges(fb: &FrameBuffer, n: usize) -> Vec<bool> {
        let weather = crate::layout::weather_top_rect(None, Some((22.0, 60.0)));
        let spend = (0..n).map(|i| crate::layout::spend_rect(i, n));
        std::iter::once(events_rect()).chain(spend).chain([weather]).map(|r| badge(fb, &r)).collect()
    }

    /// 2026-11-25 10:00 Israel time.
    const T0: i64 = 1_795_593_600;

    fn cfg() -> Config<'static> {
        Config {
            update_times: &[(6, 0)],
            refresh_minutes: 480,
            photo_batch: 3,
            opacity: 50,
            place: "Home",
            panel_rest: true,
            show_boxes: true,
            firmware: "",
            by_cable: false,
            spend_people: &[],
        }
    }

    fn cfg_batch(photo_batch: u8) -> Config<'static> {
        Config { photo_batch, ..cfg() }
    }

    fn at(now: i64) -> Readings {
        Readings { now: Some(now), battery_mv: Some(4000), room_c: Some(22.0), room_rh: Some(60.0), charging: false, days_left: None }
    }

    fn charging(now: i64) -> Readings {
        Readings { charging: true, ..at(now) }
    }

    /// A device with stored screens 0..n and fresh info.
    fn stocked(n: u8) -> (Fake, State) {
        let mut dev = Fake::default();
        for i in 0..n {
            dev.screens.insert(i, screen(i));
        }
        dev.info = Some(fresh_info(T0 - 60, None, Some((vec![], vec![])), None));
        (dev, State { stock_count: n, plain_stock: true, ..State::default() })
    }

    #[test]
    fn photos_are_stored_plain_and_the_boxes_veil_them_when_drawn() {
        use embedded_graphics::prelude::{Point, Size};
        let mut fb = FrameBuffer::new(Ink::White);
        let area = Rectangle::new(Point::zero(), Size::new(crate::framebuf::WIDTH, crate::framebuf::HEIGHT));
        let green = [0u8, 160, 0].repeat((crate::framebuf::WIDTH * crate::framebuf::HEIGHT) as usize);
        place_photo(&mut fb, &area, green, None).unwrap();
        let c = crate::layout::weather_rect().center();
        assert_eq!(fb.get(c.x as u32, c.y as u32), Ink::Green, "not lightened when stored");
    }

    /// Black pixels of the battery icon (its digits and outline).
    fn battery_black(fb: &FrameBuffer) -> usize {
        let r = crate::layout::battery_rect();
        let (x0, y0) = (r.top_left.x as u32, r.top_left.y as u32);
        (y0..y0 + r.size.height)
            .flat_map(|y| (x0..x0 + r.size.width).map(move |x| (x, y)))
            .filter(|&(x, y)| fb.get(x, y) == Ink::Black)
            .count()
    }

    #[test]
    fn a_wake_notes_the_battery_and_shows_the_days_it_lasts() {
        let level = |mv| battery::percent(mv);
        // 4000 mV now (the readings of `at`); three days ago about 9 points more
        let (mut dev, mut st) = stocked(3);
        st.battery.samples = vec![(T0 - 3 * 86_400, level(4000) + 9), (T0 - 2 * 86_400, level(4000) + 6), (T0 - 86_400, level(4000) + 3)];
        st.target = T0;
        run(&mut dev, &mut st, &cfg(), Wake::Timer, at(T0));
        assert_eq!(st.battery.samples.last(), Some(&(T0, level(4000))), "this wake's level noted");
        assert_eq!(dev.saved.as_ref().map(|s| &s.battery), Some(&st.battery));
        let with_days = battery_black(dev.last.as_ref().unwrap());
        // no history yet: the same screen without the days
        let (mut dev, mut st) = stocked(3);
        st.target = T0;
        run(&mut dev, &mut st, &cfg(), Wake::Timer, at(T0));
        assert_eq!(st.battery.samples, [(T0, level(4000))]);
        assert!(with_days > battery_black(dev.last.as_ref().unwrap()) + 20, "the days drawn in the battery");
    }

    #[test]
    fn on_the_charger_no_days_are_shown_and_the_history_starts_over() {
        let (mut dev, mut st) = stocked(3);
        st.battery.samples = vec![(T0 - 86_400 * 2, 99)];
        st.current = 1;
        st.target = T0 + 3600;
        redraw(&mut dev, &mut st, &cfg(), charging(T0));
        assert!(st.battery.samples.is_empty());
    }

    #[test]
    fn a_redraw_shows_the_same_photo_again_without_wifi() {
        let (mut dev, mut st) = stocked(3);
        st.current = 1;
        st.target = T0 + 3600;
        let secs = redraw(&mut dev, &mut st, &Config { show_boxes: false, ..cfg() }, at(T0));
        assert_eq!(dev.shown, vec![Some(1)], "the photo on the panel, not a new one");
        assert!(dev.online_calls.is_empty(), "no Wi-Fi");
        assert_eq!(st.current, 1);
        assert_eq!(st.last_refresh, Some(T0));
        assert_eq!(secs, schedule::PANEL_REST_SECS as u64, "busy while the panel rests");
        assert_eq!(dev.leds.last(), Some(&Led::On));
        assert_eq!(dev.saved, Some(st));
    }

    fn room(c: f32, rh: u8) -> Room {
        Room { centi_c: (c * 100.0).round() as i32, rh_pct: rh }
    }

    fn in_room(now: i64, c: f32, rh: f32) -> Readings {
        Readings { room_c: Some(c), room_rh: Some(rh), ..at(now) }
    }

    #[test]
    fn every_draw_notes_the_room_it_shows() {
        let (mut dev, mut st) = stocked(3);
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Next), in_room(T0, 21.4, 66.6));
        assert_eq!(st.shown_room, Some(room(21.4, 67)), "browse");
        redraw(&mut dev, &mut st, &cfg(), in_room(T0 + 600, 19.0, 70.0));
        assert_eq!(st.shown_room, Some(room(19.0, 70)), "redraw");
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), in_room(T0 + 1200, 23.0, 50.0));
        assert_eq!(st.shown_room, Some(room(23.0, 50)), "sync");
        assert_eq!(dev.saved.as_ref().map(|s| s.shown_room), Some(st.shown_room), "saved");
    }

    #[test]
    fn nothing_to_watch_without_room_values_on_the_screen() {
        let (mut dev, mut st) = stocked(3);
        redraw(&mut dev, &mut st, &Config { show_boxes: false, ..cfg() }, in_room(T0, 21.0, 60.0));
        assert_eq!(st.shown_room, None, "the boxes off");
        redraw(&mut dev, &mut st, &cfg(), Readings { room_rh: None, ..in_room(T0 + 600, 21.0, 60.0) });
        assert_eq!(st.shown_room, None, "no humidity reading");
        redraw(&mut dev, &mut st, &cfg(), Readings { battery_mv: Some(3290), ..in_room(T0 + 1200, 21.0, 60.0) });
        assert_eq!(st.shown_room, None, "the low-battery warning");
        redraw(&mut dev, &mut st, &cfg(), in_room(T0 + 1800, 21.0, 60.0));
        assert!(st.shown_room.is_some());
        show_settings(&mut dev, &mut st, AP_SSID, AP_ADDRESS, "112", Some(T0 + 2400)).unwrap();
        assert_eq!(st.shown_room, None, "the settings screen");
    }

    #[test]
    fn a_room_wake_draws_the_photo_again_when_the_room_changed() {
        let (mut dev, mut st) = stocked(3);
        st.current = 2;
        st.target = T0 + 7200;
        st.shown_room = Some(room(20.0, 70));
        st.last_refresh = Some(T0 - 3600);
        let secs = room_wake(&mut dev, &mut st, &cfg(), in_room(T0, 22.6, 70.0));
        assert_eq!(dev.shown, vec![Some(2)], "the photo on the panel, not a new one");
        assert!(dev.online_calls.is_empty(), "no Wi-Fi");
        assert!(dev.beeps.is_empty(), "no beep");
        assert_eq!(st.target, T0 + 7200, "the planned wake kept");
        assert_eq!(st.shown_room, Some(room(22.6, 70)));
        assert_eq!(secs, schedule::PANEL_REST_SECS as u64, "LED off when the rest ends");
        assert_eq!(dev.saved, Some(st));
    }

    #[test]
    fn a_room_wake_the_main_core_does_not_confirm_sleeps_on() {
        let (mut dev, mut st) = stocked(3);
        st.target = T0 + 7200;
        st.shown_room = Some(room(20.0, 70));
        st.last_refresh = Some(T0 - 3600);
        let secs = room_wake(&mut dev, &mut st, &cfg(), in_room(T0, 21.0, 72.0));
        assert!(dev.shown.is_empty());
        assert_eq!(secs, 7200);
        assert_eq!(dev.leds.last(), Some(&Led::Off));
        let secs = room_wake(&mut dev, &mut st, &cfg(), Readings { room_c: None, ..in_room(T0, 30.0, 72.0) });
        assert!(dev.shown.is_empty(), "no reading: nothing to compare");
        assert_eq!(secs, 7200);
    }

    #[test]
    fn a_room_wake_while_the_panel_rests_sleeps_on() {
        let (mut dev, mut st) = stocked(3);
        st.target = T0 + 7200;
        st.shown_room = Some(room(20.0, 70));
        st.last_refresh = Some(T0 - 60);
        let secs = room_wake(&mut dev, &mut st, &cfg(), in_room(T0, 25.0, 90.0));
        assert!(dev.shown.is_empty(), "the panel's rest wins");
        assert_eq!(secs, 120, "the wake at the rest's end, as before");
        assert_eq!(st.shown_room, Some(room(20.0, 70)), "still what is shown: the next check redraws");
    }

    #[test]
    fn the_panel_resting_is_known_before_a_hold_acts() {
        let (mut dev, mut st) = stocked(3);
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Next), at(T0));
        assert_eq!(panel_resting(&cfg(), &st, Some(T0 + 60)), Some(120));
        assert_eq!(panel_resting(&cfg(), &st, Some(T0 + 200)), None);
        assert_eq!(panel_resting(&Config { panel_rest: false, ..cfg() }, &st, Some(T0 + 60)), None);
    }

    #[test]
    fn photos_stored_the_old_way_are_replaced_once() {
        let (mut dev, mut st) = stocked(3);
        st.plain_stock = false; // lightened under the boxes by an older firmware
        st.target = T0;
        dev.next_batch = 10;
        run(&mut dev, &mut st, &cfg(), Wake::Timer, at(T0));
        assert_eq!(dev.online_calls, vec![3], "a new batch instead of a stored photo");
        assert_eq!(dev.shown, vec![Some(10)], "a new photo, not one lightened the old way");
        assert!(st.plain_stock);
    }

    #[test]
    fn first_power_on_downloads_a_batch_and_shows_its_first_photo() {
        let mut dev = Fake::default();
        let mut st = State::default();
        let secs = run(&mut dev, &mut st, &cfg(), Wake::PowerOn, at(T0));
        assert_eq!(dev.online_calls, vec![3]);
        assert_eq!(dev.shown, vec![Some(0)]);
        assert_eq!((st.stock_count, st.current, st.seen), (3, 0, 1));
        assert!(dev.beeps.is_empty(), "no press chirp on power-on; the final beep waits for the panel's rest");
        assert_eq!(st.ready_beep, Some(true));
        assert_eq!(st.target, schedule::next_update(T0, &[(6, 0)]));
        assert_eq!(secs as i64, schedule::PANEL_REST_SECS, "a short sleep: the LED goes off when the rest ends");
        assert_eq!(dev.saved, Some(st));
    }

    #[test]
    fn green_button_always_syncs_photos_weather_and_calendar() {
        let (mut dev, mut st) = stocked(3);
        st.seen = stock::mark(0, 0);
        dev.next_batch = 10;
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
        assert_eq!(dev.online_calls, vec![1], "fresh info and unseen photos, still a sync: a new photo for the shown one");
        assert_eq!(dev.shown, vec![Some(1)], "a stored photo not shown yet comes first");
        assert_eq!(marker(&dev.screens[&0]), Some(10), "the shown one is replaced");
        assert_eq!((st.current, st.seen), (1, stock::mark(0, 1)), "the new photo is not seen yet");
        assert_eq!(dev.info.as_ref().map(|i| i.fetched_at), Some(T0));
        assert_eq!(dev.beeps, Vec::<&str>::new(), "the update itself is silent, the final beep comes when the rest ends");
    }

    fn person(name: &str, period: Option<i64>) -> Account {
        let spend = period.map(|period| crate::spend::Spend { period, ..Default::default() });
        Account { name: name.into(), spend }
    }

    fn spend_cfg() -> Config<'static> {
        Config { spend_people: &["A", "B"], ..cfg() }
    }

    /// Anything drawn where both spending boxes go.
    fn spend_box(fb: &FrameBuffer) -> bool {
        (0..2).map(|i| crate::layout::spend_rect(i, 2)).all(|r| {
            (r.top_left.y..r.top_left.y + r.size.height as i32)
                .any(|y| (r.top_left.x..r.top_left.x + r.size.width as i32).any(|x| fb.get(x as u32, y as u32) == Ink::Black))
        })
    }

    #[test]
    fn a_sync_keeps_every_persons_spending_and_the_box_shows_it() {
        let (mut dev, mut st) = stocked(3);
        dev.accounts = vec![person("A", Some(100)), person("B", Some(5))];
        run(&mut dev, &mut st, &spend_cfg(), Wake::Button(Press::Update), at(T0));
        let info = dev.info.clone().unwrap();
        assert_eq!(info.accounts, dev.accounts);
        assert!(!st.failed.any());
        let draw = |cfg: &Config| compose(cfg, FrameBuffer::new(Ink::Green), &info, T0, at(T0), (1, 3), Failed::default(), None);
        assert!(spend_box(&draw(&spend_cfg())));
        assert!(!spend_box(&draw(&cfg())), "no logins: no box");
        assert!(!spend_box(&draw(&Config { show_boxes: false, ..spend_cfg() })), "the boxes off: no box");
    }

    #[test]
    fn a_person_whose_fetch_failed_keeps_the_last_spending_with_a_badge_on_the_box() {
        let (mut dev, mut st) = stocked(3);
        dev.info.as_mut().unwrap().accounts = vec![person("A", Some(100)), person("B", Some(5))];
        dev.accounts = vec![person("A", None), person("B", Some(7)), person("C", None)];
        run(&mut dev, &mut st, &spend_cfg(), Wake::Button(Press::Update), at(T0));
        assert_eq!(st.failed, Failed::spend(0), "C has no box");
        assert_eq!(dev.no_wifi, vec![false]);
        assert_eq!(badges(dev.last.as_ref().unwrap(), 2), [false, true, false, false]);
        assert_eq!(dev.info.unwrap().accounts, [person("A", Some(100)), person("B", Some(7)), person("C", None)]);
        // without logins nothing is missing
        let (mut dev, mut st) = stocked(3);
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
        assert!(!st.failed.any());
    }

    #[test]
    fn a_sync_keeps_the_photos_not_shown_yet() {
        let (mut dev, mut st) = stocked(5);
        st.seen = [0, 2, 3].into_iter().fold(0, stock::mark);
        st.current = 3;
        dev.next_batch = 10;
        run(&mut dev, &mut st, &cfg_batch(5), Wake::Button(Press::Update), at(T0));
        assert_eq!(dev.online_calls, vec![3], "new photos only for the 3 shown ones");
        let stored: Vec<_> = (0..5).map(|i| marker(&dev.screens[&i])).collect();
        assert_eq!(stored, [Some(10), Some(1), Some(11), Some(12), Some(4)], "1 and 4 were not shown: kept");
        assert_eq!(dev.shown, vec![Some(4)], "the next photo not shown yet, not a new one");
        assert_eq!((st.stock_count, st.current, st.seen), (5, 4, stock::mark(0, 4)), "only the one on the panel is seen now");
        assert!(!st.failed.any());
    }

    #[test]
    fn a_sync_replaces_an_unreadable_photo_not_shown_yet_and_shows_a_new_one() {
        let (mut dev, mut st) = stocked(3);
        st.seen = stock::mark(0, 0);
        dev.screens.remove(&1);
        dev.next_batch = 10;
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
        assert_eq!(dev.online_calls, vec![2], "the shown one and the unreadable one");
        let stored: Vec<_> = (0..3).map(|i| marker(&dev.screens[&i])).collect();
        assert_eq!(stored, [Some(10), Some(11), Some(2)]);
        assert_eq!(dev.shown, vec![Some(10)]);
        assert_eq!((st.current, st.seen), (0, stock::mark(0, 0)));
    }

    #[test]
    fn a_sync_fills_empty_slots_up_to_the_batch() {
        let (mut dev, mut st) = stocked(2);
        st.seen = stock::mark(0, 1);
        st.current = 1;
        dev.next_batch = 10;
        run(&mut dev, &mut st, &cfg_batch(4), Wake::Button(Press::Update), at(T0));
        assert_eq!(dev.online_calls, vec![3]);
        let stored: Vec<_> = (0..4).map(|i| marker(&dev.screens[&i])).collect();
        assert_eq!(stored, [Some(0), Some(10), Some(11), Some(12)]);
        assert_eq!(dev.shown, vec![Some(0)], "0 was not shown yet");
        assert_eq!((st.stock_count, st.current), (4, 0));
    }

    #[test]
    fn scheduled_update_with_fresh_info_needs_no_wifi() {
        let (mut dev, mut st) = stocked(3);
        st.seen = stock::mark(0, 0);
        run(&mut dev, &mut st, &cfg(), Wake::Timer, at(T0));
        assert!(dev.online_calls.is_empty(), "fresh info and unseen photos: offline");
        assert_eq!(dev.shown, vec![Some(1)]);
    }

    #[test]
    fn green_button_after_every_photo_was_seen_downloads_a_new_batch() {
        let (mut dev, mut st) = stocked(3);
        st.seen = (0..3).fold(0, stock::mark);
        dev.next_batch = 10;
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
        assert_eq!(dev.online_calls, vec![3]);
        assert_eq!(dev.shown, vec![Some(10)]);
        assert_eq!(marker(&dev.screens[&2]), Some(12), "the new batch is stored");
        assert_eq!(st.seen, 1);
    }

    #[test]
    fn old_info_is_fetched_again_but_the_photo_is_a_stored_one() {
        let (mut dev, mut st) = stocked(3);
        let later = T0 + 9 * 3600;
        run(&mut dev, &mut st, &cfg(), Wake::Timer, at(later));
        assert_eq!(dev.online_calls, vec![0], "weather + calendar only");
        assert_eq!(dev.shown, vec![Some(1)]);
        assert_eq!(dev.info.as_ref().map(|i| i.fetched_at), Some(later));
    }

    #[test]
    fn side_buttons_browse_and_wrap_around() {
        let (mut dev, mut st) = stocked(3);
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Previous), at(T0));
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Next), at(T0 + schedule::PANEL_REST_SECS));
        assert_eq!(dev.shown, vec![Some(2), Some(0)]);
        assert!(dev.online_calls.is_empty());
        assert_eq!(st.seen, stock::mark(stock::mark(0, 2), 0), "browsing counts as seen");
    }

    #[test]
    fn browsing_with_nothing_stored_beeps_an_error() {
        let mut dev = Fake::default();
        let mut st = State::default();
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Next), at(T0));
        assert!(dev.shown.is_empty());
        assert_eq!(dev.beeps, vec!["error"]);
    }

    #[test]
    fn a_press_while_awake_is_ignored_with_the_busy_pips() {
        for p in [Press::Update, Press::Next, Press::Previous] {
            assert_eq!(press_while_awake(p), beep::BUSY);
        }
    }

    #[test]
    fn a_press_while_the_panel_rests_is_ignored_with_a_triple_beep() {
        let (mut dev, mut st) = stocked(3);
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Next), at(T0));
        let target = st.target;
        dev.beeps.clear();
        dev.leds.clear();
        let secs = run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Next), at(T0 + 20));
        assert_eq!(dev.beeps, vec!["busy"]);
        assert_eq!(dev.shown.len(), 1, "no refresh");
        assert_eq!(dev.leds, vec![Led::On], "still busy");
        assert_eq!(secs, 160, "back to sleep until the rest ends");
        assert_eq!((st.current, st.target, st.last_refresh), (1, target, Some(T0)), "nothing changed");
    }

    #[test]
    fn the_final_beep_comes_when_the_rest_ends() {
        let (mut dev, mut st) = stocked(3);
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Next), at(T0));
        assert_eq!(dev.beeps, Vec::<&str>::new());
        run(&mut dev, &mut st, &cfg(), Wake::Timer, at(T0 + schedule::PANEL_REST_SECS));
        assert_eq!(dev.beeps, vec!["ok"]);
        assert_eq!(st.ready_beep, None, "played once");
        assert_eq!(dev.saved.as_ref().map(|s| s.ready_beep), Some(None));
        run(&mut dev, &mut st, &cfg(), Wake::Timer, at(T0 + schedule::PANEL_REST_SECS + 60));
        assert_eq!(dev.beeps.len(), 1, "not again");
    }

    #[test]
    fn a_failed_update_ends_with_the_error_beep_when_the_rest_ends() {
        let (mut dev, mut st) = stocked(3);
        dev.offline = true;
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
        assert_eq!(dev.beeps, Vec::<&str>::new(), "the failure screen is on the panel, which now rests");
        run(&mut dev, &mut st, &cfg(), Wake::Timer, at(T0 + schedule::PANEL_REST_SECS));
        assert_eq!(dev.beeps, vec!["error"]);
    }

    #[test]
    fn timer_wake_during_panel_rest_sleeps_quietly() {
        let (mut dev, mut st) = stocked(3);
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Next), at(T0));
        dev.beeps.clear();
        let secs = run(&mut dev, &mut st, &cfg(), Wake::PowerOn, at(T0 + 30));
        assert_eq!(secs as i64, schedule::PANEL_REST_SECS - 30);
        assert!(dev.beeps.is_empty());
        assert_eq!(dev.shown.len(), 1);
    }

    #[test]
    fn led_is_on_while_working_and_while_the_panel_rests() {
        let (mut dev, mut st) = stocked(3);
        let secs = run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
        assert_eq!(dev.leds, vec![Led::On]);
        assert_eq!(secs as i64, schedule::PANEL_REST_SECS, "wake when the rest ends");
        assert_eq!(st.target, schedule::next_update(T0, &[(6, 0)]), "the scheduled update stays planned");
    }

    #[test]
    fn the_wake_at_the_end_of_the_rest_switches_the_led_off() {
        let (mut dev, mut st) = stocked(3);
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
        dev.leds.clear();
        let now = T0 + schedule::PANEL_REST_SECS;
        let secs = run(&mut dev, &mut st, &cfg(), Wake::Timer, at(now));
        assert_eq!(dev.leds, vec![Led::Off]);
        assert_eq!(dev.beeps, vec!["ok"], "ready: the final beep");
        assert_eq!(secs as i64, st.target - now, "back to sleep until the scheduled update");
        assert_eq!(dev.shown.len(), 1, "no refresh");
    }

    #[test]
    fn led_is_off_after_a_failed_update() {
        let mut dev = Fake { offline: true, ..Fake::default() };
        let mut st = State::default();
        run(&mut dev, &mut st, &cfg(), Wake::PowerOn, at(T0));
        assert_eq!(dev.leds, vec![Led::On, Led::Off]);
        assert_eq!(dev.beeps, vec!["error"], "nothing to show, so ready at once: the final beep now");
    }

    #[test]
    fn led_while_asleep_follows_the_panel_rest() {
        let st = State { last_refresh: Some(T0), ..State::default() };
        assert_eq!(led_while_asleep(Some(T0 + 30), &st, 3600), (Led::On, 150));
        assert_eq!(led_while_asleep(Some(T0 + 30), &st, 60), (Led::On, 60), "an earlier wake stays");
        assert_eq!(led_while_asleep(Some(T0 + 180), &st, 3600), (Led::Off, 3600));
        assert_eq!(led_while_asleep(None, &st, 3600), (Led::Off, 3600), "time unknown");
    }

    #[test]
    fn without_panel_rest_every_press_refreshes() {
        let (mut dev, mut st) = stocked(3);
        let cfg = Config { panel_rest: false, ..cfg() };
        run(&mut dev, &mut st, &cfg, Wake::Button(Press::Next), at(T0));
        run(&mut dev, &mut st, &cfg, Wake::Button(Press::Next), at(T0 + 1));
        assert_eq!(dev.shown, vec![Some(1), Some(2)]);
        assert_eq!(dev.leds.last(), Some(&Led::Off), "no rest, nothing to wait for");
        assert_eq!(dev.beeps, vec!["ok", "ok"], "ready at once: the final beep right away");
    }

    #[test]
    fn on_the_charger_the_device_comes_back_in_30_minutes() {
        let (mut dev, mut st) = stocked(3);
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Next), charging(T0));
        assert_eq!(st.charge_at, Some(T0 + CHARGE_REDRAW_SECS as i64));
        // the wake at the end of the panel's rest sleeps until then
        let e = early_wake(Wake::Timer, Some(T0 + 180), &mut st, true).expect("early");
        assert_eq!(e.secs, CHARGE_REDRAW_SECS - 180);
        // off the charger: no extra wakes
        let (mut dev, mut st) = stocked(3);
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Next), at(T0));
        assert_eq!(st.charge_at, None);
    }

    #[test]
    fn a_charge_wake_draws_the_same_photo_again_with_the_battery_now() {
        let (mut dev, mut st) = stocked(3);
        (st.current, st.target, st.last_refresh, st.charge_at) = (1, T0 + 10 * 3600, Some(T0 - 1800), Some(T0));
        assert!(early_wake(Wake::Timer, Some(T0), &mut st.clone(), true).is_none(), "not back to sleep");
        let secs = run(&mut dev, &mut st, &cfg(), Wake::Timer, Readings { battery_mv: Some(3700), ..charging(T0) });
        assert_eq!(dev.shown, vec![Some(1)], "the photo on the panel, not a new one");
        assert!(dev.online_calls.is_empty(), "no Wi-Fi");
        assert!(dev.beeps.is_empty(), "silent");
        assert_eq!((st.current, st.last_refresh, st.target), (1, Some(T0), T0 + 10 * 3600));
        assert_eq!(st.charge_at, Some(T0 + CHARGE_REDRAW_SECS as i64), "and again in 30 minutes");
        assert_eq!(secs, schedule::PANEL_REST_SECS as u64, "busy while the panel rests");
        assert_eq!(dev.saved, Some(st));
    }

    #[test]
    fn charged_full_the_battery_is_drawn_once_more_then_no_more_charge_wakes() {
        let (mut dev, mut st) = stocked(3);
        (st.target, st.last_refresh, st.charge_at) = (T0 + 10 * 3600, Some(T0 - 1800), Some(T0));
        run(&mut dev, &mut st, &cfg(), Wake::Timer, at(T0));
        assert_eq!(dev.shown.len(), 1, "shows full");
        assert_eq!(st.charge_at, None);
        let e = early_wake(Wake::Timer, Some(T0 + 180), &mut st, false).expect("early");
        assert_eq!(e.secs, 10 * 3600 - 180, "until the planned update");
    }

    #[test]
    fn the_charger_done_between_charge_wakes_still_gets_the_last_one() {
        let (_, mut st) = stocked(3);
        (st.target, st.last_refresh, st.charge_at) = (T0 + 10 * 3600, Some(T0 - 180), Some(T0 + 1620));
        let e = early_wake(Wake::Timer, Some(T0), &mut st, false).expect("early");
        assert_eq!(e.secs, 1620);
        assert_eq!(st.charge_at, Some(T0 + 1620));
    }

    #[test]
    fn early_timer_wake_sleeps_on() {
        let (mut dev, mut st) = stocked(3);
        st.target = T0 + 600;
        assert_eq!(run(&mut dev, &mut st, &cfg(), Wake::Timer, at(T0)), 600);
        assert!(dev.shown.is_empty() && dev.beeps.is_empty());
    }

    #[test]
    fn failed_update_retries_in_30_minutes() {
        let mut dev = Fake { offline: true, ..Fake::default() };
        let mut st = State::default();
        let secs = run(&mut dev, &mut st, &cfg(), Wake::PowerOn, at(T0));
        assert_eq!(secs, 1800);
        assert_eq!((st.attempt, st.target), (1, T0 + 1800));
        assert_eq!(dev.beeps, vec!["error"]);
    }

    /// 3 %: below the sync limit.
    fn low(now: i64) -> Readings {
        Readings { battery_mv: Some(3290), ..at(now) }
    }

    #[test]
    fn below_5_percent_no_sync_the_warning_is_drawn_once() {
        let (mut dev, mut st) = stocked(3);
        (st.current, st.target) = (1, T0);
        run(&mut dev, &mut st, &cfg(), Wake::Timer, low(T0));
        assert!(dev.online_calls.is_empty(), "no Wi-Fi");
        assert_eq!(dev.shown, vec![Some(1)], "the photo on the panel, with the warning");
        assert!(st.low_battery_shown);
        assert_eq!(dev.saved, Some(st.clone()));
        // the next updates: nothing more to draw
        let t = st.target;
        run(&mut dev, &mut st, &cfg(), Wake::Timer, low(t));
        assert_eq!(dev.shown.len(), 1, "no refresh");
        assert!(dev.online_calls.is_empty());
        // a press: the warning again, the error beep
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), low(t + 3600));
        assert_eq!(dev.shown, vec![Some(1), Some(1)]);
        assert!(dev.online_calls.is_empty());
        assert_eq!(st.ready_beep, Some(false), "the error beep once the panel's rest is over");
        // charged: syncs again
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(t + 7200));
        assert_eq!(dev.online_calls.len(), 1);
        assert!(!st.low_battery_shown);
    }

    #[test]
    fn the_battery_warning_replaces_the_boxes() {
        let info = fresh_info(T0, None, Some((vec![], vec![])), None);
        let draw = |r: Readings, boxes: bool| {
            compose(&Config { show_boxes: boxes, ..cfg() }, FrameBuffer::new(Ink::Green), &info, T0, r, (1, 3), Failed::default(), None)
        };
        let w = crate::layout::low_battery_rect();
        let reds = |fb: &FrameBuffer| {
            (w.top_left.y..w.top_left.y + w.size.height as i32)
                .flat_map(|y| (w.top_left.x..w.top_left.x + w.size.width as i32).map(move |x| (x as u32, y as u32)))
                .filter(|&(x, y)| fb.get(x, y) == Ink::Red)
                .count()
        };
        for boxes in [true, false] {
            let fb = draw(low(T0), boxes);
            assert!(reds(&fb) > 50, "a red warning, boxes {boxes}");
            assert_eq!(fb.as_bytes(), draw(low(T0), !boxes).as_bytes(), "the same with the boxes off");
        }
        assert_ne!(draw(at(T0), true).as_bytes(), draw(low(T0), true).as_bytes());
        assert_eq!(reds(&draw(at(T0), false)), 0, "no warning above 5 %");
    }

    #[test]
    fn failed_fetches_keep_the_stored_weather_and_same_day_events() {
        let ev = vec![DayEvent { start: Some((9, 0)), end: None, title: "Swim".into() }];
        let stored = fresh_info(T0 - 3600, None, Some((ev.clone(), vec![])), None);
        let i = fresh_info(T0, None, None, Some(stored.clone()));
        assert_eq!((i.fetched_at, i.events), (T0, Some(ev)));
        let next_day = fresh_info(T0 + 86_400, None, None, Some(stored.clone()));
        assert_eq!(next_day.events, Some(vec![]), "yesterday's events are not today's: its tomorrow is");
        assert_eq!(next_day.tomorrow, None);
        let later = fresh_info(T0 + 2 * 86_400, None, None, Some(stored));
        assert_eq!(later.events, None, "nothing known about this day");
    }

    #[test]
    fn failed_sync_redraws_the_current_photo_with_a_crossed_out_wifi_icon() {
        let (mut dev, mut st) = stocked(3);
        st.current = 1;
        dev.offline = true;
        // stored info is old: the timer wake needs Wi-Fi
        run(&mut dev, &mut st, &cfg(), Wake::Timer, at(T0 + 9 * 3600));
        assert_eq!(dev.shown, vec![Some(1)], "the photo that was on the panel");
        assert_eq!(dev.no_wifi, vec![true]);
        assert_eq!(st.failed, Failed::WIFI);
        assert_eq!(badges(dev.last.as_ref().unwrap(), 0), [false, false], "no Wi-Fi: no badges");
        assert_eq!((st.attempt, st.last_refresh), (1, Some(T0 + 9 * 3600)));
        assert!(dev.beeps.is_empty(), "the error beep comes when the panel's rest ends");
        assert_eq!(st.ready_beep, Some(false));
    }

    #[test]
    fn failed_sync_with_nothing_stored_shows_nothing() {
        let mut dev = Fake { offline: true, ..Fake::default() };
        let mut st = State::default();
        run(&mut dev, &mut st, &cfg(), Wake::PowerOn, at(T0));
        assert!(dev.shown.is_empty());
        assert_eq!(st.failed, Failed::WIFI);
    }

    #[test]
    fn no_wifi_keeps_what_failed_before() {
        let (mut dev, mut st) = stocked(3);
        dev.weather_down = true;
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
        dev.offline = true;
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0 + 600));
        assert_eq!(st.failed, Failed::WIFI | Failed::WEATHER);
        assert_eq!(dev.no_wifi, vec![false, true]);
        assert_eq!(badges(dev.last.as_ref().unwrap(), 0), [false, true]);
    }

    #[test]
    fn the_icon_stays_while_browsing_and_goes_after_a_good_sync() {
        let (mut dev, mut st) = stocked(3);
        dev.offline = true;
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Next), at(T0 + 600));
        dev.offline = false;
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0 + 1200));
        assert_eq!(dev.no_wifi, vec![true, true, false]);
        assert!(!st.failed.any());
    }

    #[test]
    fn a_good_sync_shows_no_icon() {
        let (mut dev, mut st) = stocked(3);
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
        assert_eq!(dev.no_wifi, vec![false]);
        assert!(!st.failed.any());
        let fb = dev.last.as_ref().unwrap();
        assert!(!red_counter(fb));
        assert_eq!(badges(fb, 0), [false, false]);
    }

    #[test]
    fn a_partly_failed_sync_shows_the_photo_with_a_badge_on_the_box_that_failed() {
        for (weather_down, missing, failed, shown) in
            [(true, vec![], Failed::WEATHER, [false, true]), (false, vec!["a calendar"], Failed::CALENDAR, [true, false])]
        {
            let (mut dev, mut st) = stocked(3);
            dev.next_batch = 10;
            dev.weather_down = weather_down;
            dev.missing = missing;
            run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
            assert_eq!(dev.shown, vec![Some(1)]);
            assert_eq!(dev.no_wifi, vec![false], "Wi-Fi worked");
            assert_eq!(st.failed, failed);
            assert_eq!(badges(dev.last.as_ref().unwrap(), 0), shown);
            assert_eq!(st.attempt, 0, "not a failed update: no retry");
        }
    }

    #[test]
    fn fewer_photos_than_asked_for_count_as_a_partly_failed_sync() {
        let (mut dev, mut st) = stocked(3);
        st.seen = (0..3).fold(0, stock::mark);
        dev.next_batch = 10;
        dev.photos_lost = 1;
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
        assert_eq!(dev.shown, vec![Some(10)]);
        assert_eq!(dev.no_wifi, vec![false]);
        assert_eq!(st.failed, Failed::PHOTOS);
        assert!(red_counter(dev.last.as_ref().unwrap()));
        assert_eq!(marker(&dev.screens[&2]), Some(2), "the old photo stays in the slot that got none");
        assert_eq!((st.stock_count, st.seen), (3, stock::mark(stock::mark(0, 0), 2)), "and still counts as seen");
    }

    #[test]
    fn a_sync_without_new_photos_shows_one_not_seen_yet() {
        let (mut dev, mut st) = stocked(3);
        st.seen = stock::mark(0, 0);
        dev.photos_lost = 1;
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Update), at(T0));
        assert_eq!(dev.online_calls, vec![1]);
        assert_eq!(dev.shown, vec![Some(1)]);
        assert_eq!(dev.no_wifi, vec![false]);
        assert!(red_counter(dev.last.as_ref().unwrap()));
        assert_eq!((st.stock_count, st.current), (3, 1));
    }

    #[test]
    fn hold_sounds_come_where_a_hold_does_something() {
        for p in [Press::Update, Press::Next, Press::Previous] {
            assert!(hold_sounds(p, false, false), "asleep: every button");
            assert!(!hold_sounds(p, true, false), "busy: the busy pips instead");
        }
        assert!(hold_sounds(Press::Update, true, true), "settings mode: green finishes or switches");
        assert!(hold_sounds(Press::Next, true, true));
        assert!(!hold_sounds(Press::Previous, true, true), "left does nothing there");
    }

    /// 28.11.2026 19:50 in Israel (17:50 UTC).
    const UPDATED: i64 = 1_795_888_200;

    #[test]
    fn a_new_firmware_is_noted_with_its_time() {
        let mut st = State::default();
        assert!(!note_firmware(&mut st, "112", None, false), "time unknown: at a later wake");
        assert!(note_firmware(&mut st, "112", Some(UPDATED), false));
        assert_eq!((st.firmware.as_str(), st.updated_at), ("112", Some(UPDATED)));
        assert!(!note_firmware(&mut st, "112", Some(UPDATED + 60), false), "the same one: nothing new");
        assert_eq!(st.updated_at, Some(UPDATED));
        assert!(!note_firmware(&mut st, "", Some(UPDATED + 60), false), "no version (the emulator)");
        assert!(note_firmware(&mut st, "113", Some(UPDATED + 99), false));
        assert_eq!(st.updated_at, Some(UPDATED + 99));
    }

    #[test]
    fn a_firmware_flashed_by_cable_is_not_announced() {
        let mut st = State { firmware: "112".into(), updated_at: Some(UPDATED), ..State::default() };
        assert!(note_firmware(&mut st, "113", Some(UPDATED + 60), true));
        assert_eq!((st.firmware.as_str(), st.updated_at), ("113", None), "noted, no line (also not the last update's)");
        assert_eq!(update_notice(&st, UPDATED + 120), None);
        // the same version (a local build) flashed by cable over an announced one
        let mut st = State { firmware: "121".into(), updated_at: Some(UPDATED), ..State::default() };
        assert!(note_firmware(&mut st, "121", Some(UPDATED + 60), true));
        assert_eq!(st.updated_at, None);
        assert!(!note_firmware(&mut st, "121", Some(UPDATED + 120), true), "nothing more to change");
        // an update over Wi-Fi to the same version leaves its line alone
        let mut st = State { firmware: "121".into(), updated_at: Some(UPDATED), ..State::default() };
        assert!(!note_firmware(&mut st, "121", Some(UPDATED + 60), false));
        assert_eq!(st.updated_at, Some(UPDATED));
    }

    #[test]
    fn the_update_shows_on_the_screen_for_12_hours() {
        let st = State { firmware: "112".into(), updated_at: Some(UPDATED), ..State::default() };
        assert_eq!(
            update_notice(&st, UPDATED + 60).as_deref(),
            Some("Updated 28.11.2026 19:50 · version 112. This message will be hidden after 12h")
        );
        assert!(update_notice(&st, UPDATED + 12 * 3600 - 1).is_some());
        assert_eq!(update_notice(&st, UPDATED + 12 * 3600), None, "hidden after 12 h");
        assert_eq!(update_notice(&State::default(), UPDATED), None);
    }

    #[test]
    fn the_update_line_is_drawn_with_or_without_the_boxes() {
        let info = fresh_info(UPDATED, None, Some((vec![], vec![])), None);
        let draw = |notice: Option<&str>, boxes: bool| {
            compose(
                &Config { show_boxes: boxes, ..cfg() },
                FrameBuffer::new(Ink::Green),
                &info,
                UPDATED,
                at(UPDATED),
                (1, 3),
                Failed::default(),
                notice,
            )
        };
        for boxes in [true, false] {
            let line = "Updated 28.11.2026 19:50 · version 112. This message will be hidden after 12h";
            assert_ne!(draw(Some(line), boxes).as_bytes(), draw(None, boxes).as_bytes(), "boxes {boxes}");
            let r = crate::layout::update_notice_rect();
            assert!(crate::layout::small_text_width(line) < r.size.width as i32, "the whole line fits");
            assert!(r.top_left.x + (r.size.width as i32) <= crate::framebuf::WIDTH as i32, "on the screen");
        }
    }

    #[test]
    fn a_left_hold_turns_the_boxes_on_or_off() {
        assert_eq!(hold_action(Press::Previous), HoldAction::ToggleBoxes);
        assert_eq!(hold_action(Press::Update), HoldAction::Settings(Via::AccessPoint));
        assert_eq!(hold_action(Press::Next), HoldAction::Settings(Via::HomeWifi));
    }

    #[test]
    fn without_the_boxes_the_photo_shows_whole() {
        let photo = FrameBuffer::new(Ink::Green);
        let info = fresh_info(T0, Some(forecast()), Some((vec![], vec![])), None);
        // solid boxes: their inside is white (a see-through one shows the photo)
        let solid = Config { opacity: 100, ..cfg() };
        let with = compose(&solid, photo.clone(), &info, T0, at(T0), (1, 3), Failed::default(), None);
        let without = compose(&Config { show_boxes: false, ..solid }, photo.clone(), &info, T0, at(T0), (1, 3), Failed::default(), None);
        let inside = |fb: &FrameBuffer, r: Rectangle| {
            let p = r.center();
            fb.get(p.x as u32, p.y as u32)
        };
        for r in [crate::layout::events_rect(), crate::layout::weather_rect()] {
            assert_ne!(inside(&with, r), Ink::Green, "a box is drawn there");
            assert_eq!(inside(&without, r), Ink::Green, "only the photo");
        }
    }

    #[test]
    fn a_redraw_without_wifi_heads_the_weather_with_its_own_time() {
        // a day of stored hours, each its own temperature
        let slots = (0..crate::weather::HOURS as u8)
            .map(|i| crate::weather::HourSlot {
                hour: (10 + i) % 24,
                temp_c: f32::from(i),
                precip_pct: 0,
                uv: 0.0,
                is_day: true,
                moon: 0.0,
                icon: crate::weather::Icon::Clear,
                humidity_pct: None,
                wind_kmh: None,
            })
            .collect();
        let f = Forecast { slots, ..forecast() };
        let later = T0 + 6 * 3600 + 5 * 60;
        let draw = |fetched_at: i64| {
            let info = fresh_info(fetched_at, Some(f.clone()), Some((vec![], vec![])), None);
            compose(&cfg(), FrameBuffer::new(Ink::Green), &info, later, at(later), (1, 3), Failed::default(), None)
        };
        // drawn at 16:05 from a sync at 10:00: the same as just synced at 16:05
        assert!(draw(T0).as_bytes() == draw(later).as_bytes(), "the hours and the time of 16:05, not 10:00");
    }

    #[test]
    fn holds_choose_the_network() {
        assert_eq!(via_for(Press::Update), Some(Via::AccessPoint));
        assert_eq!(via_for(Press::Next), Some(Via::HomeWifi));
        assert_eq!(via_for(Press::Previous), None);
        assert_eq!((AP_SSID, AP_ADDRESS, SETTINGS_IDLE_SECS), ("frogterm-setup", "http://192.168.4.1/", 900));
    }

    #[test]
    fn settings_mode_draws_at_once_even_while_the_panel_rests() {
        let (mut dev, mut st) = stocked(3);
        run(&mut dev, &mut st, &cfg(), Wake::Button(Press::Next), at(T0));
        dev.beeps.clear();
        dev.leds.clear();
        start_settings(&mut dev);
        show_settings(&mut dev, &mut st, AP_SSID, AP_ADDRESS, "112", Some(T0 + 20)).unwrap();
        assert_eq!(dev.beeps, Vec::<&str>::new());
        assert_eq!(dev.leds, vec![Led::On]);
        assert_eq!(dev.shown.len(), 2, "drawn although the panel rests");
        assert_eq!(st.last_refresh, Some(T0 + 20));
        assert_eq!(dev.saved, Some(st));
    }

    #[test]
    fn settings_that_could_not_start_beep_an_error_and_sleep_on() {
        let (mut dev, mut st) = stocked(3);
        st.target = T0 + 3600;
        let secs = settings_failed(&mut dev, &mut st, Some(T0));
        assert_eq!(dev.beeps, vec!["error"]);
        assert_eq!(secs, 3600, "until the planned wake");
        assert_eq!(dev.leds, vec![Led::Off]);
        assert!(dev.shown.is_empty(), "the panel as it was");
    }

    #[test]
    fn leaving_settings_syncs_once_the_panel_rest_is_over() {
        let (mut dev, mut st) = stocked(3);
        st.seen = stock::mark(0, 0);
        show_settings(&mut dev, &mut st, AP_SSID, AP_ADDRESS, "112", Some(T0)).unwrap();
        dev.next_batch = 10;
        let secs = leave_settings(&mut dev, &mut st, &cfg(), at(T0 + 60));
        assert_eq!(secs, 120, "waits for the panel's rest");
        assert!(dev.online_calls.is_empty() && dev.beeps.is_empty());
        assert_eq!(dev.leds.last(), Some(&Led::On), "busy while the panel rests");
        assert_eq!(dev.saved.as_ref().map(|s| s.pending_sync), Some(true), "kept through deep sleep");
        run(&mut dev, &mut st, &cfg(), Wake::Timer, at(T0 + 180));
        assert_eq!(dev.online_calls, vec![1], "then a full sync, as after a green press");
        assert_eq!(dev.shown.last(), Some(&Some(1)));
        assert!(!st.pending_sync, "once");
        assert_eq!(st.target, schedule::next_update(T0 + 180, &[(6, 0)]));
    }

    #[test]
    fn in_settings_mode_green_finishes_and_holds_choose_the_network() {
        assert_eq!(in_settings(Gesture::Press(Press::Update)), InSettings::Finish);
        assert_eq!(in_settings(Gesture::Hold(Press::Update)), InSettings::Open(Via::AccessPoint));
        assert_eq!(in_settings(Gesture::Hold(Press::Next)), InSettings::Open(Via::HomeWifi));
        assert_eq!(in_settings(Gesture::Press(Press::Next)), InSettings::Busy);
        assert_eq!(in_settings(Gesture::Press(Press::Previous)), InSettings::Busy);
    }

    #[test]
    fn ending_settings_sleeps_until_the_rest_is_over() {
        let (mut dev, mut st) = stocked(3);
        show_settings(&mut dev, &mut st, AP_SSID, AP_ADDRESS, "112", Some(T0)).unwrap();
        assert_eq!(end_settings(&mut dev, &mut st, &cfg(), Some(T0 + 60)), 120);
        assert!(st.pending_sync);
        assert_eq!(st.target, T0 + 180);
        assert_eq!(dev.saved, Some(st.clone()), "kept through deep sleep");
        assert!(dev.online_calls.is_empty() && dev.beeps.is_empty(), "nothing else yet");
        assert_eq!(end_settings(&mut dev, &mut st, &cfg(), Some(T0 + 600)), 1, "rest over: wake at once");
        assert_eq!(st.target, T0 + 600);
        assert_eq!(end_settings(&mut dev, &mut st, &cfg(), None), 1, "time unknown: wake at once");
    }

    #[test]
    fn leaving_settings_after_the_rest_syncs_at_once() {
        let (mut dev, mut st) = stocked(3);
        st.seen = stock::mark(0, 0);
        show_settings(&mut dev, &mut st, AP_SSID, AP_ADDRESS, "112", Some(T0)).unwrap();
        leave_settings(&mut dev, &mut st, &cfg(), at(T0 + 600));
        assert_eq!(dev.online_calls, vec![1]);
        assert!(!st.pending_sync);
    }
}
