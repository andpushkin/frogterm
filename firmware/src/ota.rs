//! Firmware updates: frogterm's version tag (which every update check looks
//! for), installing a firmware into the other app slot piece by piece (an
//! upload on the settings page, or a newer release at a sync), and
//! confirming a new firmware once it works (else the bootloader goes back to
//! the previous one at the next restart).

use anyhow::{anyhow, bail, Result};
use esp_idf_svc::nvs::{EspNvs, NvsDefault};
use esp_idf_svc::ota::{EspOta, EspOtaUpdate, Slot, SlotState};
use frogterm_core::firmware::{self, HashCheck, TagScanner, UPDATE_SITE};

use crate::net::{HttpStatus, Net};

/// In every frogterm firmware; read at start so the linker keeps it.
static VERSION_TAG: &str = concat!("<frogterm-version:", env!("FT_VERSION"), ">");
/// NVS: the release an automatic update installed last (not tried again if
/// it was rolled back).
const TRIED_KEY: &str = "fw_tried";

/// This firmware's version (`FT_VERSION`: commits pushed to GitHub, or
/// "dev" for a plain cargo build).
pub fn version() -> &'static str {
    let tag = core::hint::black_box(VERSION_TAG);
    tag.trim_start_matches("<frogterm-version:").trim_end_matches('>')
}

/// The running firmware's slot, or None (logged) if ESP-IDF cannot tell.
fn running_slot() -> Option<Slot> {
    EspOta::new().and_then(|ota| ota.get_running_slot()).inspect_err(|e| log::warn!("firmware slot: {e}")).ok()
}

/// This firmware was flashed by cable: it runs from the factory slot (a
/// cable flash erases otadata), not from an update's slot (ota_0/ota_1).
pub fn flashed_by_cable() -> bool {
    running_slot().is_some_and(|s| s.state == SlotState::Factory)
}

/// This firmware works (it reached a planned deep sleep): keep it. A new
/// firmware that never gets here is rolled back at the next restart.
pub fn confirm() {
    // only a new firmware on trial needs it (asking for the USB-flashed
    // factory one logs an error)
    if running_slot().is_some_and(|s| s.state == SlotState::Unverified) {
        match EspOta::new().and_then(|mut ota| ota.mark_running_slot_valid()) {
            Ok(()) => log::info!("the new firmware works: kept"),
            Err(e) => log::warn!("could not keep the new firmware: {e}"),
        }
    }
}

/// Logs an update that was thrown out (its firmware did not confirm itself).
pub fn log_rollback() {
    if let Ok(Some(slot)) = EspOta::new().and_then(|ota| ota.get_last_invalid_slot()) {
        log::warn!("a firmware update in {} did not work and was rolled back", slot.label);
    }
}

/// A firmware being written into the other app slot, piece by piece. It is
/// checked as it comes (refused before anything is erased if its start is
/// wrong) and becomes the one to boot only with `finish`; dropped before,
/// nothing changes (the update is aborted).
pub struct Install<'a> {
    /// The size, if known (an upload); a download erases the whole slot.
    size: Option<usize>,
    /// The start, until `check_header` has enough of it.
    head: Vec<u8>,
    /// ESP-IDF's OTA access, until the update begins with it.
    ota: Option<&'a mut EspOta>,
    update: Option<EspOtaUpdate<'a>>,
    written: usize,
    scanner: TagScanner,
    /// The checksum at the end (a SHA-256 of all before it), checked as it comes.
    hash: HashCheck,
}

impl<'a> Install<'a> {
    pub fn new(ota: &'a mut EspOta, size: Option<usize>) -> Result<Install<'a>> {
        match size {
            Some(0) => bail!("no file came"),
            Some(n) if n > firmware::MAX_IMAGE => {
                bail!("this file is larger than the {} MB a firmware may have", firmware::MAX_IMAGE / (1024 * 1024))
            }
            _ => Ok(Install {
                size,
                head: Vec::new(),
                ota: Some(ota),
                update: None,
                written: 0,
                scanner: TagScanner::new(),
                hash: HashCheck::new(),
            }),
        }
    }

    pub fn feed(&mut self, piece: &[u8]) -> Result<()> {
        self.scanner.feed(piece);
        self.hash.feed(piece);
        if self.update.is_some() {
            return self.write(piece);
        }
        self.head.extend_from_slice(piece);
        if self.head.len() < firmware::HEADER_LEN {
            return Ok(());
        }
        firmware::check_header(&self.head)?;
        let Some(ota) = self.ota.take() else { bail!("the update was already started") };
        if ota.get_update_slot().is_err() {
            bail!("this device needs one USB flash (make flash) before it can install firmware itself");
        }
        let update = match self.size {
            Some(n) => ota.initiate_update_with_known_size(n),
            None => ota.initiate_update(),
        };
        self.update = Some(update.map_err(|e| anyhow!("could not start the update ({e})"))?);
        let head = std::mem::take(&mut self.head);
        self.write(&head)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let Some(update) = &mut self.update else { return Ok(()) };
        self.written += bytes.len();
        if self.written > self.size.unwrap_or(firmware::MAX_IMAGE) {
            bail!("the firmware is larger than it should be");
        }
        update.write(bytes).map_err(|e| anyhow!("writing the firmware failed ({e})"))
    }

    /// The whole firmware came: checked (its checksum, frogterm's tag; then
    /// ESP-IDF's own check) and made the one to boot. Returns its version.
    pub fn finish(mut self) -> Result<String> {
        let complete = self.update.is_some() && self.size.is_none_or(|n| n == self.written);
        if !complete {
            bail!("the firmware was cut off");
        }
        std::mem::take(&mut self.hash).finish()?;
        let Some(version) = self.scanner.version().map(str::to_string) else { bail!("this is not frogterm firmware") };
        let Some(update) = self.update.take() else { bail!("the firmware was cut off") };
        let finished = update.finish().map_err(|e| anyhow!("the firmware did not pass the device's check ({e})"))?;
        finished.activate().map_err(|e| anyhow!("could not switch to the new firmware ({e})"))?;
        Ok(version)
    }
}

/// An upload of `len` bytes read with `read` (the settings page).
pub fn install(len: usize, read: &mut dyn FnMut(&mut [u8]) -> Result<usize>, progress: &mut dyn FnMut()) -> Result<String> {
    let mut ota = EspOta::new()?;
    let mut install = Install::new(&mut ota, Some(len))?;
    let mut buf = vec![0u8; 4096];
    let mut done = 0;
    while done < len {
        let n = read(&mut buf[..(len - done).min(4096)])?;
        if n == 0 {
            bail!("the upload was cut off");
        }
        install.feed(&buf[..n])?;
        done += n;
        progress();
    }
    install.finish()
}

/// At a sync (`auto_update` on): installs the newest release if it is newer
/// than this firmware. True if one was installed (the caller restarts into
/// it at once); a failed check never fails the sync.
pub fn auto_update(net: &mut Net, nvs: &EspNvs<NvsDefault>) -> bool {
    match update_from_site(net, nvs) {
        Ok(Some(v)) => {
            log::info!("firmware {v} installed");
            true
        }
        Ok(None) => false,
        Err(e) => {
            log::warn!("firmware update check: {e:#}");
            false
        }
    }
}

/// Restarts the chip (into a firmware just installed, or a settings mode).
pub fn restart() -> ! {
    log::info!("restarting");
    esp_idf_svc::hal::reset::restart()
}

fn update_from_site(net: &mut Net, nvs: &EspNvs<NvsDefault>) -> Result<Option<String>> {
    let running = version();
    if running.parse::<u32>().is_err() {
        log::info!("firmware {running} has no release number: no automatic update");
        return Ok(None);
    }
    let mut text = Vec::new();
    let r = net.get(&format!("{UPDATE_SITE}version.txt"), &mut |c| {
        if text.len() < 64 {
            text.extend_from_slice(c);
        }
        Ok(())
    })?;
    if r.status != 200 {
        bail!(HttpStatus(r.status));
    }
    let latest = String::from_utf8_lossy(&text).trim().to_string();
    if !firmware::newer(running, &latest) {
        log::info!("firmware {running} is the newest (published: {latest})");
        return Ok(None);
    }
    let mut buf = [0u8; 16];
    if nvs.get_str(TRIED_KEY, &mut buf).ok().flatten() == Some(latest.as_str()) {
        log::warn!("release {latest} was installed before and did not work: not again");
        return Ok(None);
    }
    log::info!("release {latest} is out (this is {running}): installing");
    let mut ota = EspOta::new()?;
    let mut install = Install::new(&mut ota, None)?;
    let r = net.get(&format!("{UPDATE_SITE}firmware.bin"), &mut |c| install.feed(c))?;
    if r.status != 200 {
        bail!(HttpStatus(r.status));
    }
    let version = install.finish()?;
    // a release that rolls back is not downloaded again at every sync
    if let Err(e) = nvs.set_str(TRIED_KEY, &version) {
        log::warn!("could not note the installed release: {e}");
    }
    Ok(Some(version))
}
