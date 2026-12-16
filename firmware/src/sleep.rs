//! Deep sleep with timer + button wake. The three top buttons (active low):
//! green = update, the side buttons = browse the stored photos.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::OnceLock;
use std::time::Instant;

use esp_idf_svc::hal::reset::{ResetReason, WakeupReason};
use esp_idf_svc::sys;
use frogterm_core::app;
pub use frogterm_core::app::Wake;
use frogterm_core::beep;
use frogterm_core::buttons::{self, Gesture, HoldSound, HoldSounds, Holds, Press};

/// All buttons, in `buttons::ALL` order (green first).
pub const BUTTON_GPIOS: [i32; 3] = [buttons::ALL[0].1 as i32, buttons::ALL[1].1 as i32, buttons::ALL[2].1 as i32];

pub fn wake_cause() -> Wake {
    match WakeupReason::get() {
        WakeupReason::Timer => Wake::Timer,
        WakeupReason::Button => {
            // SAFETY: a plain getter (no safe wrapper): the pins that woke it
            let mask = unsafe { sys::esp_sleep_get_ext1_wakeup_status() };
            buttons::press_from_pins(mask).map_or(Wake::PowerOn, Wake::Button)
        }
        _ => Wake::PowerOn,
    }
}

/// After a wake from deep sleep the buttons' pins are still RTC IO (set up
/// for the button wake): plain GPIO reads do not see them until they are
/// given back (ESP-IDF: "reconfigure it using rtc_gpio_deinit"). Call after
/// `wake_cause`, before reading any button.
pub fn buttons_to_gpio() {
    for &g in &BUTTON_GPIOS {
        // SAFETY: plain ESP-IDF calls on the three button pins
        unsafe {
            sys::rtc_gpio_deinit(g);
            sys::gpio_set_direction(g, sys::gpio_mode_t_GPIO_MODE_INPUT);
            sys::gpio_set_pull_mode(g, sys::gpio_pull_mode_t_GPIO_PULLUP_ONLY);
        }
    }
}

/// A real power-on (or a reset from the USB port), not one of the
/// firmware's own restarts (an update, a switch of settings mode).
pub fn power_on_reset() -> bool {
    ResetReason::get() == ResetReason::PowerOn
}

/// Why the chip restarted, if it was a crash (panic, watchdog, brownout)
/// rather than a power-on or a wake from deep sleep.
pub fn crash_reset() -> Option<&'static str> {
    match ResetReason::get() {
        ResetReason::Panic => Some("panic"),
        ResetReason::InterruptWatchdog => Some("interrupt watchdog"),
        ResetReason::TaskWatchdog => Some("task watchdog"),
        ResetReason::Watchdog => Some("watchdog"),
        ResetReason::Brownout => Some("brownout"),
        _ => None,
    }
}

fn is_down(gpio: i32) -> bool {
    unsafe {
        sys::gpio_set_direction(gpio, sys::gpio_mode_t_GPIO_MODE_INPUT);
        sys::gpio_set_pull_mode(gpio, sys::gpio_pull_mode_t_GPIO_PULLUP_ONLY);
        sys::gpio_get_level(gpio) == 0
    }
}

/// True while any of the buttons is pressed.
pub fn button_held() -> bool {
    BUTTON_GPIOS.iter().any(|&g| is_down(g))
}

/// The buttons down now: pressed, or held by a serial command (testing).
fn levels() -> [bool; 3] {
    let (real, typed) = (BUTTON_GPIOS.map(is_down), crate::serial::simulated());
    [real[0] || typed[0], real[1] || typed[1], real[2] || typed[2]]
}

/// Milliseconds since the first call (only differences are used: how long a
/// button is held, the time since a request).
pub fn ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// What the button that woke the chip does: let go already or later, a
/// press; green or right still down at 10 s, a hold (settings mode). Every
/// button acts on release, so this waits for it.
pub fn gesture_after_wake(p: Press) -> Gesture {
    // the beep when pressed (then ticks from 5 s; the long beep at 10 s comes
    // with the hold, see `app.rs`)
    crate::board::play(beep::PRESS);
    let Some(i) = buttons::ALL.iter().position(|(q, _)| *q == p) else { return Gesture::Press(p) };
    let down = levels();
    if !down[i] {
        return Gesture::Press(p);
    }
    let start = ms();
    let mut holds = Holds::new(down, start);
    let mut sounds = HoldSounds::new();
    sounds.poll(Some(0)); // its beep: played above
    loop {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let now = ms();
        match holds.poll(levels(), now) {
            Some(g @ (Gesture::Press(q) | Gesture::Hold(q))) if q == p => return g,
            _ => {}
        }
        if sounds.poll(holds.held_ms(i, now)) == Some(HoldSound::Tick) {
            crate::board::play(beep::TICK);
        }
        // `Holds` ends every gesture by then; this only guards the loop
        if now - start > buttons::HOLD_MS + 1000 {
            return Gesture::Press(p);
        }
    }
}

/// Settings mode is on: green goes to the settings loop, not to the busy pips.
static SETTINGS_MODE: AtomicBool = AtomicBool::new(false);

pub fn set_settings_mode(on: bool) {
    SETTINGS_MODE.store(on, Ordering::Relaxed);
}

/// While the device is awake: every gesture gets the busy pips
/// (`app::press_while_awake`, as in the emulator), except in settings mode
/// the one that ends it, which comes out of the returned receiver. A button
/// still down now (the one that woke the device) counts from its next press.
pub fn spawn_gesture_listener() -> Receiver<Gesture> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("buttons".into()).stack_size(4096).spawn(move || {
        let mut holds = Holds::ignoring(levels());
        let mut sounds: [HoldSounds; 3] = Default::default();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let now = ms();
            let gesture = holds.poll(levels(), now);
            let settings = SETTINGS_MODE.load(Ordering::Relaxed);
            // in settings mode green and right beep when pressed and tick
            // from 5 s, as from sleep; the long beep comes with their hold
            for (i, (p, _)) in buttons::ALL.iter().enumerate() {
                let audible = app::hold_sounds(*p, true, settings);
                match sounds[i].poll(holds.held_ms(i, now)) {
                    Some(HoldSound::Down) if audible => crate::board::play(beep::PRESS),
                    Some(HoldSound::Tick) if audible => crate::board::play(beep::TICK),
                    _ => {}
                }
            }
            let Some(g) = gesture else { continue };
            if settings && app::in_settings(g) != app::InSettings::Busy {
                if matches!(g, Gesture::Hold(_)) {
                    crate::board::play(beep::LONG);
                }
                let _ = tx.send(g);
            } else {
                let (Gesture::Press(p) | Gesture::Hold(p)) = g;
                crate::board::play(app::press_while_awake(p));
            }
        }
    });
    if let Err(e) = spawned {
        log::warn!("button listener: {e}");
    }
    rx
}

/// Sleep `secs`; the buttons also wake the device if `arm_buttons`.
pub fn deep_sleep(secs: u64, arm_buttons: bool) -> ! {
    log::info!("deep sleep for {secs} s (button wake {})", if arm_buttons { "on" } else { "off" });
    crate::board::hold_led_for_sleep();
    crate::ulp::arm();
    unsafe {
        sys::esp_sleep_enable_timer_wakeup(secs.max(1) * 1_000_000);
        if arm_buttons {
            let mut mask = 0u64;
            for &g in &BUTTON_GPIOS {
                sys::rtc_gpio_pullup_en(g);
                sys::rtc_gpio_pulldown_dis(g);
                mask |= 1 << g;
            }
            sys::esp_sleep_enable_ext1_wakeup(mask, sys::esp_sleep_ext1_wakeup_mode_t_ESP_EXT1_WAKEUP_ANY_LOW);
        }
        sys::esp_deep_sleep_start()
    }
}
