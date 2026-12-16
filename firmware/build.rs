//! The firmware's version (`FT_VERSION`); the settings are not built in
//! (the device keeps them in NVS: the settings page, `make settings`). The
//! low-power core's program (`ulp/`) built and handed to `src/ulp.rs`.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context};

fn main() -> anyhow::Result<()> {
    build_ulp()?;
    embuild::espidf::sysenv::output();
    // the version: commits pushed to GitHub (origin/main), set by the Makefile
    // and CI; "dev" only for a cargo build without it
    println!("cargo:rerun-if-env-changed=FT_VERSION");
    let version = std::env::var("FT_VERSION").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "dev".into());
    println!("cargo:rustc-env=FT_VERSION={version}");
    Ok(())
}

/// `ulp/` built for the ULP-RISC-V with its own toolchain (the outer build's
/// cargo settings left out): `OUT_DIR/ulp.bin`, and `OUT_DIR/ulp_shared.rs`
/// with where its `ULP_SHARED` is.
fn build_ulp() -> anyhow::Result<()> {
    let ulp = Path::new(&std::env::var("CARGO_MANIFEST_DIR")?).join("../ulp");
    for p in ["src", "Cargo.toml", "Cargo.lock", ".cargo", "rust-toolchain.toml", "../core/src/room_watch.rs", "../core/src/sht4x.rs"] {
        println!("cargo:rerun-if-changed={}", ulp.join(p).display());
    }
    let out = PathBuf::from(std::env::var("OUT_DIR")?);
    let target_dir = out.join("ulp-target");
    let mut cargo = Command::new("cargo");
    cargo.env_clear();
    for k in ["PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME"] {
        if let Ok(v) = std::env::var(k) {
            cargo.env(k, v);
        }
    }
    let status = cargo
        .current_dir(&ulp)
        .args(["build", "--release", "--locked", "--target-dir"])
        .arg(&target_dir)
        .status()
        .context("cargo for ulp/")?;
    if !status.success() {
        bail!("ulp/ did not build ({status})");
    }
    let elf = target_dir.join("riscv32imc-unknown-none-elf/release/frogterm-ulp");
    let objcopy = Command::new("riscv32-esp-elf-objcopy").args(["-O", "binary"]).arg(&elf).arg(out.join("ulp.bin")).status()?;
    if !objcopy.success() {
        bail!("objcopy ({objcopy})");
    }
    let nm = Command::new("riscv32-esp-elf-nm").arg(&elf).output()?;
    let symbols = String::from_utf8(nm.stdout)?;
    let addr = symbols
        .lines()
        .find_map(|l| l.strip_suffix(" ULP_SHARED").and_then(|l| l.split(' ').next()))
        .context("no ULP_SHARED in the ULP program")?;
    let offset = usize::from_str_radix(addr, 16)?;
    std::fs::write(out.join("ulp_shared.rs"), format!("const SHARED_OFFSET: usize = {offset:#x};\n"))?;
    Ok(())
}
