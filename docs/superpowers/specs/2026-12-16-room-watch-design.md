# Room watch: the low-power core redraws when the room changes

## Why

The room temperature and humidity on the frame are measured only when the
main core wakes: on a sync, a button or a charge redraw, which can be hours
apart. The owner wants what is shown to follow the room: checked every
30 minutes, and redrawn when it has drifted, without spending the battery
on waking the main core for every check.

## Goals

- Every 30 min the room sensor (SHT4x) is read while the main core sleeps.
- The panel is redrawn when the room differs from what the screen shows:
  - **temperature**: by more than 2 °C (owner);
  - **humidity**: when its colour changes (crossing 60 % or 80 %: plain,
    bold red, bold yellow), or by 5 points or more (proposal).
- The redraw is the current photo drawn again, with fresh room values (and
  battery, weather and events as stored), like the redraw after left held:
  no Wi-Fi, no other photo, no beep.
- The check runs on the ESP32-S3's ULP-RISC-V coprocessor, written in Rust
  (owner's choice; the spike on branch `spike/ulp` proved it works).

## Non-goals

- No new photo, no sync, no change to the planned sync time.
- No reading more often than every 30 min, no trend or history of the room.
- No watch when nothing room-related is on screen.

## Anti-goals

- The battery life noticeably shorter (days left today: ~500 at
  0.16 %/day). A watch that costs more than a redraw saves is a failure.
- Redraws in a loop (a value sitting on a threshold flipping back and forth
  every 30 min). Each comparison is against what is shown, which updates
  with the redraw, so one change gives one redraw.
- A redraw while the panel rests (`panel_rest`): the panel's rule wins.

## Constraints

- ESP-IDF's RTC I2C for the ULP only works on GPIO0–3; the sensor is on
  GPIO19/20 (shared with the PCF8563 RTC): the ULP bit-bangs I2C on RTC IO.
- ULP timer: at most ~2 min per period (24-bit slow-clock count). The ULP
  wakes every ~2 min and reads every 15th run.
- Spike gotchas (all three must be handled):
  1. esp-lp-hal 0.3's halt omits `COCPU_SHUT_RESET_EN`: own halt, as ESP-IDF.
  2. `esp_sleep_pd_config(RTC_PERIPH, ON)` before every deep sleep, or the
     pads lose their RTC IO setup.
  3. `ulp_riscv_timer_resume` starts a run at once while the main core is
     still going to sleep, so a wake sent then is lost. Fix: the ULP never
     wakes the main core in the first run after an arm (it only reads),
     or arm with a fresh load each time; builder's pick, with the reason.
  Also reload the program after any reset that is not a deep-sleep wake
  (RTC memory survives a flash).
- Core stays small-crate and testable on the PC.

## Approaches

1. **ULP-RISC-V watch (chosen).** The coprocessor reads every 30 min and
   wakes the main core only on a change. Cost: RTC_PERIPH powered in deep
   sleep plus a few ms of ULP every 2 min; a second Rust target to build.
2. **Main-core timer wake every 30 min.** No coprocessor: the main core
   wakes, reads, and sleeps again or redraws. Simplest, but every check
   boots the main core (~0.3 s at tens of mA) 48 times a day. The fallback
   if (1) costs more than it saves.
3. **Room values only at the existing wakes (today).** No cost, but the
   screen can be hours stale: what the owner wants changed.

## Design

### What is shown

At every draw the main core notes the room values it drew (temperature
in centi-°C, humidity as the rounded % on screen). Before each deep sleep
it hands the ULP: those values, and whether to watch at all: only when the
boxes are on, the low-battery warning is not shown, and the draw had a
sensor reading. Settings mode does not arm the watch.

### The rule

One pure function, `room_changed(shown, measured) -> bool`, in `core`
(no allocation, `no_std`-friendly), unit-tested on the PC and compiled
into the ULP program too (shared source, so the two never disagree):

- `|measured.t − shown.t| > 2.00 °C`, or
- the humidity's band (below 60, 60–80, above 80, on the rounded value)
  differs, or `|measured.rh − shown.rh| ≥ 5`.

### The ULP program

- `ulp/` crate in the repo (target `riscv32imc-unknown-none-elf`,
  esp-lp-hal), outside the workspace; built in the Docker image (add the
  target) by `make firmware` before the firmware, which embeds the binary.
- Every run: count; on the 15th run (≈30 min) read the SHT4x (CRC checked,
  one bus recovery and retry), store the reading; if `room_changed`, wake
  the main core. A failed read is skipped (the next one comes 30 min later).
- Shared memory (RTC slow memory, fixed layout with a magic and version):
  armed flag, shown values, run counter, last reading, read errors.

### The main core

- `ulp::arm(shown)` before each deep sleep (from `sleep.rs`), with the
  counter reset: the 30 min count from the latest draw.
- `ulp::on_boot()` stops the ULP timer first thing (it shares the I2C bus).
- A ULP wake: logged with the ULP's reading; the main core reads the sensor
  itself, and if the panel is not resting, runs `redraw` without the beep;
  then sleeps to the planned target as before. A ULP wake during the
  panel's rest sleeps again (the next check redraws if still needed).
- `Wake::Room` added in core, so the emulator and tests cover the path
  (the emulator: a key or `--once room` to pretend the ULP woke it).

### Proof

- Core tests: the rule (thresholds at 2.00/2.01 °C, bands at 59/60/80/81,
  ±5), the wake path (redraws the current photo, keeps the target, no
  redraw during the rest, no watch with the boxes off or low battery).
- On the device: a room change (a warm hand or breath on the sensor) gives
  a redraw within 30 min; several quiet hours give no wake (log).
- Battery: days left over the following week compared with today's ~500;
  if clearly worse, fall back to approach 2.

## Left to the builder

- The fix for gotcha 3 (see Constraints), the shared-memory layout, the
  ULP code layout, how the binary is embedded and built in CI.
