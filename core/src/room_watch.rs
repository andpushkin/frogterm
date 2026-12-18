//! The room watch: while the main core sleeps the low-power core (ULP) reads
//! the room sensor every 20 min and wakes the main core when the room
//! differs from what the screen shows (`changed`).
//!
//! The ULP program (`ulp/`) compiles this file too: it uses nothing outside
//! `core::` and no floating point (the ULP has no FPU).

use core::ops::RangeInclusive;

/// Room values as the watch compares them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// Temperature in hundredths of a °C.
    pub centi_c: i32,
    /// Relative humidity, rounded to whole % as the screen shows it.
    pub rh_pct: u8,
}

/// Normal room humidity (owner): above it the screen shows the value bold
/// red (damp), below it bold orange (dry).
pub const NORMAL_RH_PCT: RangeInclusive<u8> = 60..=80;

/// The temperature differs by more than this (1.1 °C, owner): redrawn.
pub const MAX_CENTI_C: i32 = 110;
/// The humidity differs by this many points or more: redrawn.
pub const MAX_RH_PCT: u8 = 5;

/// The ULP's timer period (its most is ~2 min) and the runs between reads:
/// a read every 20 min (owner). The first run after the timer starts (at once) never
/// reads, so it never wakes the main core while that is going to sleep.
pub const PERIOD_SECS: u32 = 120;
pub const READ_EVERY_RUNS: u32 = 10;

/// The ULP's runs in a day: it keeps the time of day (`Shared::day_tick`)
/// by counting them.
pub const TICKS_PER_DAY: u32 = 86_400 / PERIOD_SECS;
/// From 23:00 to 05:00 local the watch does nothing (owner).
pub const QUIET_FROM_SECS: u32 = 23 * 3600;
pub const QUIET_UNTIL_SECS: u32 = 5 * 3600;
/// `Shared::day_tick` when the time is unknown: never quiet.
pub const NO_CLOCK: u32 = u32::MAX;

/// What the main core sets `Shared::day_tick` to when it arms the watch
/// at `secs_of_day` local: one before the tick of now, which the run at
/// once when the timer starts advances to.
pub fn tick_before(secs_of_day: u32) -> u32 {
    (secs_of_day / PERIOD_SECS + TICKS_PER_DAY - 1) % TICKS_PER_DAY
}

/// The next run's tick.
pub fn next_tick(tick: u32) -> u32 {
    if tick == NO_CLOCK {
        NO_CLOCK
    } else {
        (tick + 1) % TICKS_PER_DAY
    }
}

/// The run at this tick is in the night's quiet hours.
pub fn quiet(tick: u32) -> bool {
    let secs = tick.saturating_mul(PERIOD_SECS);
    tick != NO_CLOCK && !(QUIET_UNTIL_SECS..QUIET_FROM_SECS).contains(&secs)
}

/// -1 dry, 0 normal, 1 damp (`NORMAL_RH_PCT`).
pub fn band(rh_pct: u8) -> i8 {
    if rh_pct < *NORMAL_RH_PCT.start() {
        -1
    } else if rh_pct > *NORMAL_RH_PCT.end() {
        1
    } else {
        0
    }
}

/// The room `now` differs from the `shown` one enough to draw it again:
/// the temperature by more than 1.1 °C, the humidity in another colour or by
/// 5 points or more.
pub fn changed(shown: Room, now: Room) -> bool {
    (now.centi_c - shown.centi_c).abs() > MAX_CENTI_C
        || band(now.rh_pct) != band(shown.rh_pct)
        || now.rh_pct.abs_diff(shown.rh_pct) >= MAX_RH_PCT
}

/// The SHT4x's raw ticks (see `sht4x::decode`) in integer arithmetic.
pub fn from_raw(t_raw: u16, rh_raw: u16) -> Room {
    let scaled = |k: u32, raw: u16| (k * u32::from(raw) + 32_767) / 65_535;
    let rh = scaled(125, rh_raw) as i32 - 6;
    Room { centi_c: scaled(17_500, t_raw) as i32 - 4_500, rh_pct: rh.clamp(0, 100) as u8 }
}

/// Written by the main core before deep sleep (`armed`, `shown_*`, `runs`
/// zeroed) and by the ULP (the rest); at the ULP program's `ULP_SHARED`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Shared {
    /// `MAGIC`: this program's layout is loaded.
    pub magic: u32,
    /// 1: compare and wake; 0: read only.
    pub armed: u32,
    pub shown_centi_c: i32,
    pub shown_rh: u32,
    /// Runs since the last read (or since the main core armed it).
    pub runs: u32,
    pub reads_ok: u32,
    pub reads_failed: u32,
    pub last_t_raw: u32,
    pub last_rh_raw: u32,
    /// Wakes sent to the main core.
    pub wakes: u32,
    /// The time of day in runs (`tick_before`, `next_tick`), or `NO_CLOCK`.
    pub day_tick: u32,
}

/// "RW" + layout version.
pub const MAGIC: u32 = 0x5257_0002;

impl Shared {
    pub const fn new() -> Shared {
        Shared {
            magic: MAGIC,
            armed: 0,
            shown_centi_c: 0,
            shown_rh: 0,
            runs: 0,
            reads_ok: 0,
            reads_failed: 0,
            last_t_raw: 0,
            last_rh_raw: 0,
            wakes: 0,
            day_tick: NO_CLOCK,
        }
    }

    pub fn shown(&self) -> Room {
        Room { centi_c: self.shown_centi_c, rh_pct: self.shown_rh.min(100) as u8 }
    }
}

impl Default for Shared {
    fn default() -> Shared {
        Shared::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(c: f32, rh: u8) -> Room {
        Room { centi_c: (c * 100.0).round() as i32, rh_pct: rh }
    }

    #[test]
    fn temperature_more_than_1_1_degrees_apart() {
        let shown = room(20.0, 70);
        assert!(!changed(shown, room(21.1, 70)), "1.10 is not more than 1.1");
        assert!(!changed(shown, room(18.9, 70)));
        assert!(changed(shown, room(21.11, 70)));
        assert!(changed(shown, room(18.89, 70)));
    }

    #[test]
    fn read_every_20_minutes() {
        assert_eq!(PERIOD_SECS * READ_EVERY_RUNS, 20 * 60);
    }

    #[test]
    fn humidity_in_another_colour() {
        assert!(changed(room(20.0, 60), room(20.0, 59)), "dry");
        assert!(changed(room(20.0, 80), room(20.0, 81)), "damp");
        assert!(!changed(room(20.0, 61), room(20.0, 64)));
        assert!(!changed(room(20.0, 59), room(20.0, 55)), "still dry, 4 points");
        assert_eq!((band(59), band(60), band(80), band(81)), (-1, 0, 0, 1));
    }

    #[test]
    fn humidity_5_points_apart() {
        assert!(changed(room(20.0, 65), room(20.0, 70)));
        assert!(changed(room(20.0, 75), room(20.0, 70)));
        assert!(!changed(room(20.0, 66), room(20.0, 70)));
        assert!(changed(room(20.0, 40), room(20.0, 45)), "dry, 5 points");
    }

    #[test]
    fn raw_ticks_as_the_sensor_decodes_them() {
        assert_eq!(from_raw(0x6666, 0x6666), Room { centi_c: 2500, rh_pct: 44 });
        assert_eq!(from_raw(0, 0), Room { centi_c: -4500, rh_pct: 0 }, "clamped at 0 %");
        assert_eq!(from_raw(0xFFFF, 0xFFFF), Room { centi_c: 13000, rh_pct: 100 }, "clamped at 100 %");
        // as `sht4x::decode`, to the hundredth
        for (t, h) in [(0x5a3c, 0x8e21), (0x6123, 0x9f00), (0x4000, 0x5555)] {
            let b = |raw: u16| raw.to_be_bytes();
            let (c, rh) =
                crate::sht4x::decode([b(t)[0], b(t)[1], crate::sht4x::crc8(&b(t)), b(h)[0], b(h)[1], crate::sht4x::crc8(&b(h))]).unwrap();
            let r = from_raw(t, h);
            assert!((r.centi_c - (c * 100.0).round() as i32).abs() <= 1, "{r:?} {c}");
            assert_eq!(r.rh_pct, rh.round() as u8, "{r:?} {rh}");
        }
    }

    #[test]
    fn quiet_from_23_to_5() {
        let at = |h: u32, m: u32| (h * 3600 + m * 60) / PERIOD_SECS;
        assert!(!quiet(at(22, 58)) && quiet(at(23, 0)) && quiet(at(0, 0)) && quiet(at(4, 58)) && !quiet(at(5, 0)));
        assert!(!quiet(NO_CLOCK), "the time unknown: watched");
        assert_eq!(next_tick(NO_CLOCK), NO_CLOCK);
    }

    #[test]
    fn counted_runs_keep_the_time_of_day() {
        // armed at any time: run k (the first at once) is at that time + k periods
        for armed in [0, 3 * 3600 + 17, 22 * 3600 + 50 * 60, 86_399] {
            let mut tick = tick_before(armed);
            for k in 0..3 * TICKS_PER_DAY {
                tick = next_tick(tick);
                let secs = (armed + k * PERIOD_SECS) % 86_400;
                let night = !(QUIET_UNTIL_SECS..QUIET_FROM_SECS).contains(&secs);
                // within one period of the boundaries the tick rounds down
                let near = |b: u32| secs.abs_diff(b) < PERIOD_SECS;
                if !near(QUIET_FROM_SECS) && !near(QUIET_UNTIL_SECS) {
                    assert_eq!(quiet(tick), night, "armed {armed}, run {k}");
                }
            }
        }
    }

    #[test]
    fn shared_layout_is_eleven_words() {
        assert_eq!(core::mem::size_of::<Shared>(), 44);
        assert_eq!(Shared::new().magic, MAGIC);
    }
}
