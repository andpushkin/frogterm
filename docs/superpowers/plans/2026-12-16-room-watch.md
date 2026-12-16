# Room Watch Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The ULP-RISC-V reads the room sensor every 30 min in deep sleep and wakes the main core to redraw the current photo when the room differs from what the screen shows.

**Architecture:** One integer-only, `no_std`-clean rule module in `core` (`room_watch.rs`) shared by source with a `ulp/` crate; core's wake logic records what room values it drew (`State::shown_room`) and handles a room wake; the firmware hands the shown values to the ULP before each deep sleep and builds the ULP program from its `build.rs`.

**Tech Stack:** Rust; esp-lp-hal 0.3 (esp32s3) on `riscv32imc-unknown-none-elf`; esp-idf-sys ULP API.

**Spec:** docs/superpowers/specs/2026-12-16-room-watch-design.md

## Global Constraints

- Temperature: redraw when `|measured − shown| > 2.00 °C` (strictly more).
- Humidity: redraw when the band changes (below 60 / 60–80 / above 80, on the rounded %) or `|Δ| ≥ 5` points.
- Read every 30 min: ULP period 120 s, read on the 15th run.
- No watch when boxes are off, the low-battery warning shows, settings screen, or no sensor reading at the draw.
- Core uses only small embedded-friendly crates; commit after each green step; fmt + clippy `-D warnings` + tests before push.

## Review Focus

- A room wake while the panel rests: sleeps again, no refresh (test in Task 2).
- A ULP reading that the main core's own reading does not confirm: no redraw (test in Task 2).
- The first ULP run right after arming (timer resume runs at once): it never reads, so it never sends a wake the main core misses (Task 3: the counter starts at 0, reads at 15).
- A firmware flash / reset leaves an older ULP program in RTC memory: reloaded on any non-deep-sleep boot (Task 4).
- No reading drawn (sensor failed at the draw): `shown_room` None, ULP not started (test in Task 2).

---

### Task 1: The rule (`core/src/room_watch.rs`)

**Files:** Create `core/src/room_watch.rs`; modify `core/src/lib.rs`, `core/src/layout.rs` (room humidity colour uses `room_watch::band`).

**Produces:**
- `pub struct Room { pub centi_c: i32, pub rh_pct: u8 }` (Copy, Eq, Debug)
- `pub fn from_raw(t_raw: u16, rh_raw: u16) -> Room` (SHT4x ticks, integer math, rh rounded, clamped 0..=100)
- `pub fn from_reading(c: f32, rh: f32) -> Room`
- `pub const NORMAL_RH_PCT: RangeInclusive<u8> = 60..=80;` `pub fn band(rh: u8) -> i8` (-1 dry, 0, 1 damp)
- `pub fn changed(shown: Room, now: Room) -> bool`
- `pub const PERIOD_SECS: u32 = 120; pub const READ_EVERY_RUNS: u32 = 15;`
- `#[repr(C)] pub struct Shared { magic, armed, shown_centi_c: i32, shown_rh, runs, reads_ok, reads_failed, last_t_raw, last_rh_raw, wakes }` (all u32 except shown_centi_c), `pub const MAGIC: u32`.
- The file uses nothing outside `core::` (the ULP includes it with `#[path]`).

- [ ] Tests: `changed` at 2.00/2.01 °C both directions; bands 59/60/80/81; ±4/±5 points; `from_raw(0x6666, 0x6666)` = 2500 centi-°C, 44 %; rh clamped at raw 0 and 0xFFFF.
- [ ] Implement, move `ROOM_HUMIDITY_NORMAL_PCT` use in layout to `room_watch::band`; tests green; commit.

### Task 2: Core wake logic

**Files:** `core/src/app.rs`, `pc/src/emulator.rs`, `firmware/src/app.rs` (NVS keys `room_c100` i32, `room_rh` u8; removed when None).

**Produces:**
- `State::shown_room: Option<room_watch::Room>`: set after every successful `compose` + `show` to `shown_room(cfg, &r)` (Some only with boxes on, not low battery, both readings known); `None` after the settings screen.
- `pub fn room_wake(dev, state, cfg, r: Readings) -> u64`: if the panel rests, or `r`'s room is unknown, or `!changed(shown, now)` (main core's own reading confirms): sleep to the target as a quiet timer wake would; else `redraw_photo(.., beep: false)`.
- Emulator: `--once room`; state file line `shown_room <centi> <rh>` or `-`.

- [ ] Tests: compose-draws set `shown_room` (sync, browse, redraw); boxes off / low battery / no reading → None; settings screen → None; room wake redraws when changed, keeps `target`, no beep; no refresh while resting; no refresh when not confirmed.
- [ ] Implement; tests green; commit.

### Task 3: The ULP program

**Files:** Create `ulp/Cargo.toml`, `ulp/.cargo/config.toml`, `ulp/src/main.rs` (from the spike: bit-banged I2C, own halt); root `Cargo.toml` excludes `ulp`; `Dockerfile` final layer adds the target; `firmware/build.rs` builds it.

- ULP: `ULP_SHARED: room_watch::Shared` (`#[no_mangle]`); each run `runs += 1`; at `READ_EVERY_RUNS` reset `runs = 0`, read (one recovery + retry), store raw; if `armed` and `changed(shown, from_raw(..))` set `wakes += 1` and wake the main core; halt.
- `firmware/build.rs`: `cargo +1.100.0 build --release` in `ulp/` (outer cargo env removed, own target dir under OUT_DIR), `riscv32-esp-elf-objcopy -O binary`, `riscv32-esp-elf-nm` → `OUT_DIR/ulp.bin` and `OUT_DIR/ulp_shared.rs` (`pub const SHARED_OFFSET: usize`); `rerun-if-changed` on `ulp/` and `core/src/room_watch.rs`.

- [ ] Docker image rebuilt; `make firmware` builds; commit.

### Task 4: Firmware glue

**Files:** `firmware/src/ulp.rs` (create), `firmware/src/main.rs`, `firmware/src/app.rs`, `firmware/src/sleep.rs`, `firmware/sdkconfig.defaults`.

- `ulp::on_boot() -> bool` (timer stopped, pins back to GPIO, the ULP's numbers logged; true if the ULP woke us), before I2C.
- `ulp::arm(shown: Option<Room>)` from `deep_sleep`: None → ULP not started; Some → pins to RTC IO open drain, shared values written, `runs = 0`, program (re)loaded after a non-deep-sleep boot or a missing magic, else timer resumed; `RTC_PERIPH` on; ULP wake enabled.
- A ULP wake runs `app::room_wake` and deep-sleeps.

- [ ] `make firmware`; flash; device: breath on the sensor → redraw within 30 min; quiet → no wake (log); commit; push.
