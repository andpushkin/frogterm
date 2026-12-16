//! The room watch on the low-power core (ULP-RISC-V): started by the main
//! core before deep sleep, run by its timer every `PERIOD_SECS`. Every
//! `READ_EVERY_RUNS`-th run reads the SHT4x on GPIO19 (SDA) / GPIO20 (SCL),
//! by bit-banging (ESP-IDF's RTC I2C only has GPIO0-3), and wakes the main
//! core if the room differs from what the screen shows (`room_watch`).
//! From 23:00 to 05:00 it does nothing.
#![no_std]
#![no_main]

use esp_lp_hal::{
    delay::Delay,
    gpio::{Input, Output},
    prelude::*,
};
use panic_halt as _;

#[allow(dead_code)]
#[path = "../../core/src/room_watch.rs"]
mod room_watch;
#[allow(dead_code)]
#[path = "../../core/src/sht4x.rs"]
mod sht4x;

use room_watch::Shared;

/// Read and written by the main core (`firmware/src/ulp.rs`), which finds it
/// by its symbol (firmware/build.rs).
#[no_mangle]
pub static mut ULP_SHARED: Shared = Shared::new();

const SDA: u8 = 19;
const SCL: u8 = 20;
/// µs: ~100 kHz
const HALF: u32 = 5;

struct Bus {
    sda_o: Output<SDA>,
    scl_o: Output<SCL>,
    sda_i: Input<SDA>,
    scl_i: Input<SCL>,
}

impl Bus {
    fn d(&self) {
        Delay.delay_micros(HALF);
    }
    fn scl_high(&mut self) {
        self.scl_o.set_output(true);
        // clock stretching, bounded
        let mut n = 0;
        while !self.scl_i.input_state() && n < 1000 {
            n += 1;
        }
        self.d();
    }
    fn scl_low(&mut self) {
        self.scl_o.set_output(false);
        self.d();
    }
    fn start(&mut self) {
        self.sda_o.set_output(true);
        self.scl_high();
        self.sda_o.set_output(false);
        self.d();
        self.scl_low();
    }
    fn stop(&mut self) {
        self.sda_o.set_output(false);
        self.d();
        self.scl_high();
        self.sda_o.set_output(true);
        self.d();
    }
    /// 9 clocks with SDA released, then a stop: a device stuck mid-byte lets go.
    fn recover(&mut self) {
        self.sda_o.set_output(true);
        for _ in 0..9 {
            self.scl_high();
            self.scl_low();
        }
        self.stop();
    }
    /// True: acked.
    fn write(&mut self, b: u8) -> bool {
        for i in (0..8).rev() {
            self.sda_o.set_output(b >> i & 1 != 0);
            self.scl_high();
            self.scl_low();
        }
        self.sda_o.set_output(true);
        self.scl_high();
        let ack = !self.sda_i.input_state();
        self.scl_low();
        ack
    }
    fn read(&mut self, ack: bool) -> u8 {
        let mut b = 0u8;
        self.sda_o.set_output(true);
        for _ in 0..8 {
            self.scl_high();
            b = b << 1 | u8::from(self.sda_i.input_state());
            self.scl_low();
        }
        self.sda_o.set_output(!ack);
        self.scl_high();
        self.scl_low();
        self.sda_o.set_output(true);
        b
    }
}

/// The raw (temperature, humidity) ticks, CRC checked.
fn measure(bus: &mut Bus) -> Option<(u16, u16)> {
    bus.start();
    let acked = bus.write(sht4x::ADDR << 1) && bus.write(sht4x::MEASURE_HIGH_PRECISION);
    bus.stop();
    if !acked {
        return None;
    }
    Delay.delay_micros(sht4x::MEASURE_MS * 1000);
    bus.start();
    if !bus.write(sht4x::ADDR << 1 | 1) {
        bus.stop();
        return None;
    }
    let mut b = [0u8; 6];
    for (i, x) in b.iter_mut().enumerate() {
        *x = bus.read(i < 5);
    }
    bus.stop();
    if sht4x::crc8(&b[0..2]) != b[2] || sht4x::crc8(&b[3..5]) != b[5] {
        return None;
    }
    Some((u16::from_be_bytes([b[0], b[1]]), u16::from_be_bytes([b[3], b[4]])))
}

/// As ESP-IDF's `ulp_riscv_wakeup_main_processor`: RTC_CNTL_STATE0_REG
/// (RTC_CNTL + 0x18), RTC_CNTL_SW_CPU_INT (bit 0).
fn wake_main() {
    let state0 = (esp_lp_hal::pac::RTC_CNTL::PTR as usize + 0x18) as *mut u32;
    // SAFETY: a register of the RTC controller
    unsafe { state0.write_volatile(state0.read_volatile() | 1) };
}

/// As ESP-IDF's `ulp_riscv_halt`: done, and the core reset so that the next
/// timer period starts the program again (esp-lp-hal 0.3 leaves the reset
/// out: the core then never runs again).
fn halt() -> ! {
    // SAFETY: the RTC controller's registers, only this core writes these
    let rtc = unsafe { &*esp_lp_hal::pac::RTC_CNTL::PTR };
    rtc.cocpu_ctrl().modify(|_, w| unsafe { w.cocpu_shut_2_clk_dis().bits(0x3f) });
    rtc.cocpu_ctrl().modify(|_, w| w.cocpu_done().set_bit().cocpu_shut_reset_en().set_bit());
    // the RTC controller stops this core
    loop {
        core::hint::spin_loop();
    }
}

#[entry]
fn main() -> ! {
    // SAFETY: the main core sleeps while this core runs
    let s = unsafe { &mut *core::ptr::addr_of_mut!(ULP_SHARED) };
    // the time of day kept by counting runs: from 23:00 to 05:00 nothing
    s.day_tick = room_watch::next_tick(s.day_tick);
    if room_watch::quiet(s.day_tick) {
        halt();
    }
    // the first run comes at once when the timer starts, while the main core
    // is still going to sleep: it only counts
    s.runs += 1;
    if s.runs < room_watch::READ_EVERY_RUNS {
        halt();
    }
    s.runs = 0;
    let mut bus = Bus { sda_o: Output, scl_o: Output, sda_i: Input, scl_i: Input };
    let reading = measure(&mut bus).or_else(|| {
        bus.recover();
        Delay.delay_micros(1000);
        measure(&mut bus)
    });
    let Some((t, rh)) = reading else {
        s.reads_failed += 1;
        halt();
    };
    s.reads_ok += 1;
    s.last_t_raw = u32::from(t);
    s.last_rh_raw = u32::from(rh);
    if s.armed != 0 && room_watch::changed(s.shown(), room_watch::from_raw(t, rh)) {
        s.wakes += 1;
        wake_main();
    }
    halt()
}
