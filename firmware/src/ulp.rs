//! The room watch on the low-power core (ULP-RISC-V, program `ulp/`, built
//! by build.rs): while the main core sleeps it reads the room sensor every
//! 30 min and wakes the device when the room differs from what the screen
//! shows (`frogterm_core::room_watch`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use esp_idf_svc::sys;
use frogterm_core::room_watch::{self, Room, Shared};
use frogterm_core::tz;

static PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ulp.bin"));
// SHARED_OFFSET: `ULP_SHARED` in the program, from RTC slow memory's start
include!(concat!(env!("OUT_DIR"), "/ulp_shared.rs"));
/// RTC slow memory, where ESP-IDF loads the program (the main core's view).
const RTC_SLOW_MEM: usize = 0x5000_0000;
const SDA: i32 = 19;
const SCL: i32 = 20;

/// Not a wake from deep sleep (a reset, a flash): RTC memory may still hold
/// an older program, so it is loaded again.
static FRESH: AtomicBool = AtomicBool::new(true);
/// The room on the panel, as last saved (`watch`): what the watch compares with.
static SHOWN: Mutex<Option<Room>> = Mutex::new(None);
/// The RTC's time at the start of the wake and when it was read (`clock`).
static CLOCK: Mutex<Option<(i64, Instant)>> = Mutex::new(None);

fn shared() -> *mut Shared {
    (RTC_SLOW_MEM + SHARED_OFFSET) as *mut Shared
}

fn read_shared() -> Shared {
    // SAFETY: inside the memory reserved for the ULP (sdkconfig), which is stopped
    unsafe { shared().read_volatile() }
}

/// At boot, before I2C: the ULP stopped (a run in progress ends within
/// ~25 ms), its pins back to GPIO, what it measured logged. True if the ULP
/// woke the device.
pub fn on_boot() -> bool {
    // SAFETY: plain ESP-IDF calls
    let cause = unsafe {
        sys::ulp_riscv_timer_stop();
        sys::esp_sleep_get_wakeup_cause()
    };
    FRESH.store(cause == sys::esp_sleep_source_t_ESP_SLEEP_WAKEUP_UNDEFINED, Ordering::Relaxed);
    std::thread::sleep(std::time::Duration::from_millis(30));
    // SAFETY: the two I2C pins, not used yet
    unsafe {
        sys::rtc_gpio_deinit(SDA);
        sys::rtc_gpio_deinit(SCL);
    }
    let woke = cause == sys::esp_sleep_source_t_ESP_SLEEP_WAKEUP_ULP;
    let s = read_shared();
    if s.magic == room_watch::MAGIC {
        let last = room_watch::from_raw(s.last_t_raw as u16, s.last_rh_raw as u16);
        log::info!(
            "room watch: woke us {woke}; shown {:?} (armed {}), last read {last:?}, reads {} ok {} failed, wakes {}, runs {}, day tick {}",
            s.shown(),
            s.armed,
            s.reads_ok,
            s.reads_failed,
            s.wakes,
            s.runs,
            s.day_tick
        );
    } else {
        log::info!("room watch: not loaded (wake cause {cause})");
    }
    woke
}

/// The room the panel shows now (from the saved state): watched from the
/// next deep sleep on; `None`: nothing to watch.
pub fn watch(shown: Option<Room>) {
    if let Ok(mut s) = SHOWN.lock() {
        *s = shown;
    }
}

/// The time read from the RTC at `read`: the watch's time of day (its quiet
/// hours) is taken from it.
pub fn clock(now: Option<i64>, read: Instant) {
    if let Ok(mut c) = CLOCK.lock() {
        *c = now.map(|t| (t, read));
    }
}

/// The time now: the RTC's, else the system clock if it was set.
fn now() -> Option<i64> {
    let rtc = CLOCK.lock().ok().and_then(|c| *c).map(|(t, read)| t + read.elapsed().as_secs() as i64);
    let system = SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs() as i64).filter(|&t| t > 1_700_000_000);
    rtc.or(system)
}

/// Before deep sleep: with a room on the panel, the ULP given the pins (RTC
/// IO, open drain) and what is shown, the program loaded if it is not (its
/// counters kept otherwise), its timer started and its wake armed; without
/// one, the ULP stays stopped.
pub fn arm() {
    let shown = SHOWN.lock().ok().and_then(|s| *s);
    let Some(room) = shown else {
        // SAFETY: plain ESP-IDF call
        unsafe { sys::ulp_riscv_timer_stop() };
        log::info!("room watch: off (no room on the panel)");
        return;
    };
    let fresh = FRESH.load(Ordering::Relaxed) || read_shared().magic != room_watch::MAGIC;
    // SAFETY: plain ESP-IDF calls; the I2C driver is not used any more; the
    // shared words are written while the ULP is stopped
    unsafe {
        for g in [SDA, SCL] {
            sys::rtc_gpio_init(g);
            sys::rtc_gpio_set_level(g, 1);
            sys::rtc_gpio_set_direction(g, sys::rtc_gpio_mode_t_RTC_GPIO_MODE_INPUT_OUTPUT_OD);
            sys::rtc_gpio_pullup_dis(g);
            sys::rtc_gpio_pulldown_dis(g);
        }
        let period = sys::ulp_set_wakeup_period(0, room_watch::PERIOD_SECS * 1_000_000);
        if fresh {
            let loaded = sys::ulp_riscv_load_binary(PROGRAM.as_ptr(), PROGRAM.len());
            log::info!("room watch: program loaded, {} bytes ({loaded})", PROGRAM.len());
        }
        let s = shared();
        core::ptr::addr_of_mut!((*s).shown_centi_c).write_volatile(room.centi_c);
        core::ptr::addr_of_mut!((*s).shown_rh).write_volatile(u32::from(room.rh_pct));
        core::ptr::addr_of_mut!((*s).runs).write_volatile(0);
        let day_tick = now().map_or(room_watch::NO_CLOCK, |t| room_watch::tick_before(tz::to_local(t).1));
        core::ptr::addr_of_mut!((*s).day_tick).write_volatile(day_tick);
        core::ptr::addr_of_mut!((*s).armed).write_volatile(1);
        let started = if fresh {
            sys::ulp_riscv_run()
        } else {
            sys::ulp_riscv_timer_resume();
            0
        };
        // the RTC IO pads keep their setup only while RTC_PERIPH is powered:
        // ESP-IDF powers it off in deep sleep unless an EXT0/GPIO wake is on
        let powered =
            sys::esp_sleep_pd_config(sys::esp_sleep_pd_domain_t_ESP_PD_DOMAIN_RTC_PERIPH, sys::esp_sleep_pd_option_t_ESP_PD_OPTION_ON);
        let armed = sys::esp_sleep_enable_ulp_wakeup();
        log::info!(
            "room watch: on for {room:?}, day tick {day_tick} (period {period}, started {started}, RTC_PERIPH {powered}, wake {armed})"
        );
    }
}
