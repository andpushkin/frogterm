//! reTerminal E1002 photo + weather + calendar frame.

mod app;
mod board;
mod crash;
mod epd;
mod net;
mod ota;
mod portal;
mod rtc;
mod serial;
mod settings;
mod sleep;
mod store;
mod ulp;

use esp_idf_svc::hal::task::thread::{MallocCap, ThreadSpawnConfiguration};

fn main() {
    esp_idf_svc::sys::link_patches();
    let logger = esp_idf_svc::log::init_from_esp_idf();
    // EspOta logs "Dropped" each time it is let go
    let _ = logger.filter().set_target_level("esp_idf_svc::ota", log::LevelFilter::Warn);
    crash::install();
    stacks_in_psram();
    app::run()
}

/// New threads (and the threads they start, e.g. jpeg-decoder's workers) get
/// their stacks from PSRAM; internal RAM stays free for Wi-Fi and drivers.
/// Such threads must not touch flash (see `spawn_with_internal_stack`).
fn stacks_in_psram() {
    set_stack_memory(MallocCap::Spiram);
}

/// Where new threads' stacks go: PSRAM or internal RAM.
fn set_stack_memory(memory: MallocCap) {
    let cfg = ThreadSpawnConfiguration { stack_alloc_caps: memory | MallocCap::Cap8bit, inherit: true, ..Default::default() };
    if cfg.set().is_err() {
        log::warn!("could not set thread stack memory");
    }
}

/// A thread with its stack in internal RAM: needed for flash access, which
/// turns the cache (and so PSRAM) off while it runs.
pub fn spawn_with_internal_stack<T: Send + 'static>(
    name: &str,
    stack: usize,
    f: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<T>> {
    set_stack_memory(MallocCap::Internal);
    let handle = std::thread::Builder::new().name(name.into()).stack_size(stack).spawn(f);
    stacks_in_psram();
    handle
}
