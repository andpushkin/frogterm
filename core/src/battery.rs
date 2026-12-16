//! Li-ion battery level from the measured voltage.

/// Approximate charge in percent for a cell voltage in millivolts.
pub fn percent(mv: u32) -> u8 {
    // (mV, %) - Seeed's calibration for the reTerminal E-series (ESPHome
    // cookbook), measured the same way (ADC1 GPIO1 x2), except the top point:
    // Seeed uses 4.15 V = 100 %, but a fully charged battery reads 4.08-4.09 V
    // on this board, so 4.08 V = 100 %.
    const CURVE: [(u32, u32); 12] = [
        (3270, 0),
        (3300, 5),
        (3410, 10),
        (3490, 20),
        (3580, 30),
        (3680, 40),
        (3750, 50),
        (3800, 60),
        (3850, 70),
        (3910, 80),
        (3960, 90),
        (4080, 100),
    ];
    if mv <= CURVE[0].0 {
        return 0;
    }
    for w in CURVE.windows(2) {
        let ((v0, p0), (v1, p1)) = (w[0], w[1]);
        if mv <= v1 {
            return (p0 + (mv - v0) * (p1 - p0) / (v1 - v0)) as u8;
        }
    }
    100
}

/// SY6974B charger (I2C 0x6B, on E1002 boards from V1.2; older ones have a
/// charger without I2C): its status register REG08 says if it charges.
pub const CHARGER_ADDR: u8 = 0x6B;
pub const CHARGER_STATUS_REG: u8 = 0x08;

/// REG08 bits 4:3 (CHRG_STAT): 1 pre-charge, 2 fast charge = charging;
/// 0 not charging (no power), 3 done (full).
pub fn charging(status: u8) -> bool {
    matches!((status >> 3) & 0b11, 1 | 2)
}

/// The level shown: while charging the cell reads higher than it holds, so
/// 100 % only once the charger says it is done.
pub fn shown_percent(mv: u32, charging: bool) -> u8 {
    if charging {
        percent(mv).min(99)
    } else {
        percent(mv)
    }
}

/// Below this charge no sync (Wi-Fi draws far more than a panel refresh):
/// the screen asks for the charger instead.
pub const MIN_SYNC_PERCENT: u8 = 5;

pub fn too_low_to_sync(mv: u32) -> bool {
    percent(mv) < MIN_SYNC_PERCENT
}

/// How far back the discharge is looked at.
pub const HISTORY_SECS: i64 = 7 * 86_400;
/// At most one sample this often (wakes come more often).
const SAMPLE_SECS: i64 = 4 * 3600;
/// Samples kept: a week at one every `SAMPLE_SECS`, with room to spare.
const MAX_SAMPLES: usize = 48;
/// A level this much above the last sample: it was charged (a reading jitters
/// by a point or two).
const CHARGE_RISE: u8 = 4;
/// An estimate needs samples over at least a day.
const MIN_SPAN_SECS: i64 = 86_400;
/// The most days shown.
pub const MAX_DAYS: u16 = 999;

/// The battery level (`percent` of the voltage) now and then over the last
/// week since the last charge: how fast it runs down with the device used as
/// it is (updates, syncs, browsing), so how many days are left.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    /// (Unix time, percent), oldest first.
    pub samples: Vec<(i64, u8)>,
}

impl History {
    /// Notes the level at a wake. Charging (or a level that rose: charged)
    /// starts it over. True if it changed (to be saved).
    pub fn record(&mut self, now: i64, pct: u8, charging: bool) -> bool {
        let before = self.samples.clone();
        let last = self.samples.last().copied();
        if charging || last.is_some_and(|(t, p)| now < t || pct >= p.saturating_add(CHARGE_RISE)) {
            self.samples.clear();
        }
        self.samples.retain(|&(t, _)| now - t <= HISTORY_SECS);
        if !charging && self.samples.last().is_none_or(|&(t, _)| now - t >= SAMPLE_SECS) {
            self.samples.push((now, pct));
            if self.samples.len() > MAX_SAMPLES {
                self.samples.remove(0);
            }
        }
        self.samples != before
    }

    /// Stored: 5 bytes a sample (Unix time u32, percent), little-endian.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.samples.iter().flat_map(|&(t, p)| (t as u32).to_le_bytes().into_iter().chain([p])).collect()
    }

    pub fn from_bytes(b: &[u8]) -> History {
        let samples = b
            .as_chunks::<5>()
            .0
            .iter()
            .map(|c| (i64::from(u32::from_le_bytes([c[0], c[1], c[2], c[3]])), c[4]))
            .take(MAX_SAMPLES)
            .collect();
        History { samples }
    }

    /// The most bytes `to_bytes` gives.
    pub const MAX_BYTES: usize = MAX_SAMPLES * 5;

    /// Days until the battery is too low to sync (`MIN_SYNC_PERCENT`), at the
    /// rate it ran down over the last week (a straight line through the
    /// samples and `pct` now): `None` until a day of discharge is known.
    pub fn days_left(&self, now: i64, pct: u8) -> Option<u16> {
        let mut points: Vec<(f32, f32)> = Vec::new();
        let first = self.samples.iter().find(|&&(t, _)| now - t <= HISTORY_SECS && t <= now)?.0;
        let day = |t: i64| (t - first) as f32 / 86_400.0;
        points.extend(self.samples.iter().filter(|&&(t, _)| t >= first && t < now).map(|&(t, p)| (day(t), f32::from(p))));
        points.push((day(now), f32::from(pct)));
        let span = now - first;
        if span < MIN_SPAN_SECS {
            return None;
        }
        // least squares: the slope in points per day
        let n = points.len() as f32;
        let (mx, my) = (points.iter().map(|p| p.0).sum::<f32>() / n, points.iter().map(|p| p.1).sum::<f32>() / n);
        let sxx: f32 = points.iter().map(|p| (p.0 - mx).powi(2)).sum();
        let sxy: f32 = points.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
        let per_day = -sxy / sxx;
        // no drop yet (or the reading rose a little): the most days
        if per_day <= 0.0 {
            return Some(MAX_DAYS);
        }
        let usable = f32::from(pct.saturating_sub(MIN_SYNC_PERCENT));
        Some(((usable / per_day) as u16).min(MAX_DAYS))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_percent_follows_seeeds_calibration() {
        // Seeed's reTerminal E-series table (ESPHome cookbook, same ADC x2 measurement)
        assert_eq!(percent(3960), 90);
        assert_eq!(percent(3750), 50);
        assert_eq!(percent(3490), 20);
        assert_eq!(percent(3270), 0);
        // a full battery reads 4.082-4.088 V on this board after hours on the
        // charger: that is 100 %
        assert_eq!(percent(4082), 100);
        assert_eq!(percent(4020), 95);
        assert_eq!(percent(4200), 100);
        assert_eq!(percent(5000), 100);
        assert_eq!(percent(3000), 0);
        let mut last = 0;
        for mv in (3000..=4300).step_by(10) {
            let p = percent(mv);
            assert!(p >= last, "not monotonic at {mv}");
            last = p;
        }
    }

    #[test]
    #[allow(clippy::unusual_byte_groupings)] // grouped as REG08's fields
    fn charger_status_says_if_it_charges() {
        assert!(!charging(0b000_00_100), "power good, not charging");
        assert!(charging(0b001_01_100), "pre-charge");
        assert!(charging(0b001_10_100), "fast charge");
        assert!(!charging(0b001_11_100), "done");
        assert!(!charging(0), "no power");
    }

    #[test]
    fn full_only_when_the_charger_is_done() {
        assert_eq!(shown_percent(4150, true), 99);
        assert_eq!(shown_percent(4150, false), 100);
        assert_eq!(shown_percent(3750, true), 50);
    }

    #[test]
    fn too_low_to_sync_below_5_percent() {
        assert!(too_low_to_sync(3299), "{} %", percent(3299));
        assert!(!too_low_to_sync(3300), "5 %");
        assert!(too_low_to_sync(3000));
        assert!(!too_low_to_sync(3700));
    }
    const DAY: i64 = 86_400;
    const T0: i64 = 1_796_000_000;

    /// A sample every 8 h from `T0` for `days`, running down `per_day`
    /// points a day from `start`; returns it and the time and level after.
    fn discharge(start: f32, per_day: f32, days: i64) -> (History, i64, u8) {
        let mut h = History::default();
        let level = |t: i64| (start - per_day * (t - T0) as f32 / DAY as f32).round() as u8;
        let mut t = T0;
        while t < T0 + days * DAY {
            h.record(t, level(t), false);
            t += 8 * 3600;
        }
        (h, t, level(t))
    }

    #[test]
    fn days_left_follow_the_last_weeks_discharge() {
        // 2 points a day, 60 % now: 55 points left above the sync limit
        let (h, now, pct) = discharge(74.0, 2.0, 7);
        assert_eq!(pct, 60);
        assert_eq!(h.days_left(now, pct), Some(27));
        // 5 points a day from 100 %, after 3 days
        let (h, now, pct) = discharge(100.0, 5.0, 3);
        assert_eq!(h.days_left(now, pct), Some(16));
    }

    #[test]
    fn a_day_of_discharge_is_needed_first() {
        let (h, now, pct) = discharge(100.0, 3.0, 0);
        assert_eq!(h.days_left(now, pct), None, "nothing recorded");
        let mut h = History::default();
        h.record(T0, 90, false);
        assert_eq!(h.days_left(T0 + 20 * 3600, 88), None, "less than a day");
        assert_eq!(h.days_left(T0 + DAY, 87), Some(27));
    }

    #[test]
    fn after_a_day_there_is_always_an_estimate_little_drop_the_most_days() {
        // a slow battery shows a number after a day too (not only after a week)
        let (h, now, pct) = discharge(90.0, 0.2, 1);
        assert_eq!(h.days_left(now, pct), Some(MAX_DAYS));
        let (h, now, pct) = discharge(90.0, 0.0, 1);
        assert_eq!(h.days_left(now, pct), Some(MAX_DAYS), "no drop yet");
        assert_eq!(MAX_DAYS, 999);
        // half a point a day: some 180 days, shown as they are (was: 99 at most)
        let (h, now, pct) = discharge(100.0, 0.5, 7);
        let days = h.days_left(now, pct).unwrap();
        assert!((170..=200).contains(&days), "{days}");
        // a fortieth of a point a day: thousands of days, shown as the most
        let (h, now, pct) = discharge(95.0, 0.025, 7);
        assert_eq!(h.days_left(now, pct), Some(MAX_DAYS), "{pct}");
        // 83 points at a point a day (whole-percent readings: roughly)
        let (h, now, pct) = discharge(90.0, 1.0, 2);
        let days = h.days_left(now, pct).unwrap();
        assert!((70..=95).contains(&days), "{days}");
    }

    #[test]
    fn a_reading_that_jitters_still_gives_the_rate() {
        let mut h = History::default();
        let jitter = [0i32, 2, -1, 1, -2, 0, 1, -1];
        for i in 0..21 {
            let t = T0 + i * 8 * 3600;
            let level = 80.0 - 3.0 * (t - T0) as f32 / DAY as f32;
            h.record(t, (level.round() as i32 + jitter[i as usize % jitter.len()]) as u8, false);
        }
        let now = T0 + 7 * DAY;
        let days = h.days_left(now, 59).unwrap();
        assert!((17..=19).contains(&days), "{days}: 54 points at 3 a day");
    }

    #[test]
    fn only_the_last_week_counts() {
        // a week at 1 point a day, then a week at 4: 4 a day now
        let mut h = History::default();
        let mut t = T0;
        let mut level = 100.0f32;
        while t < T0 + 14 * DAY {
            h.record(t, level.round() as u8, false);
            level -= if t < T0 + 7 * DAY { 1.0 } else { 4.0 } / 3.0;
            t += 8 * 3600;
        }
        let last = h.samples.last().unwrap().0;
        assert!(h.samples.iter().all(|&(s, _)| last - s <= HISTORY_SECS), "older ones dropped");
        let pct = level.round() as u8;
        let days = h.days_left(t, pct).unwrap();
        assert!((14..=15).contains(&days), "{days}: {} points at 4 a day", pct - MIN_SYNC_PERCENT);
    }

    #[test]
    fn a_sample_at_most_every_4_hours() {
        let mut h = History::default();
        assert!(h.record(T0, 90, false));
        assert!(!h.record(T0 + 3600, 90, false), "an hour later: not kept");
        assert!(h.record(T0 + 4 * 3600, 89, false));
        assert_eq!(h.samples, [(T0, 90), (T0 + 4 * 3600, 89)]);
    }

    #[test]
    fn a_charge_starts_it_over() {
        let (mut h, now, _) = discharge(80.0, 3.0, 5);
        assert!(h.record(now, 95, false), "risen: charged");
        assert_eq!(h.samples, [(now, 95)]);
        let (mut h, now, pct) = discharge(80.0, 3.0, 5);
        assert!(h.record(now, pct + 2, false));
        assert!(h.samples.len() > 10, "a point or two higher is the reading's jitter");
        let (mut h, now, pct) = discharge(80.0, 3.0, 5);
        assert!(h.record(now, pct, true));
        assert!(h.samples.is_empty(), "on the charger nothing is kept");
        assert!(!h.record(now + 3600, pct, true));
    }

    #[test]
    fn it_is_stored_in_5_bytes_a_sample() {
        let (h, _, _) = discharge(90.0, 2.0, 7);
        let b = h.to_bytes();
        assert_eq!(b.len(), h.samples.len() * 5);
        assert!(b.len() <= History::MAX_BYTES);
        assert_eq!(History::from_bytes(&b), h);
        assert_eq!(History::from_bytes(&[]), History::default());
        assert_eq!(History::from_bytes(&b[..7]).samples.len(), 1, "a cut-off sample is left out");
    }

    #[test]
    fn a_clock_set_back_starts_it_over() {
        let (mut h, now, _) = discharge(80.0, 3.0, 2);
        h.record(now - 10 * DAY, 70, false);
        assert_eq!(h.samples, [(now - 10 * DAY, 70)]);
    }
}
