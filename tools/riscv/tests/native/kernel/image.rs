// SPDX-License-Identifier: MPL-2.0

//! Reuse OSDK's Linux Image encoder without building the host-only SDK.

#![forbid(unsafe_code)]

use std::{env, path::PathBuf};

#[path = "../osdk/src/commands/build/riscv.rs"]
mod riscv;

fn main() -> Result<(), String> {
    let elf = env::args_os()
        .nth(1)
        .ok_or("expected the kernel ELF path")?;
    let image = riscv::make_riscv_image(&PathBuf::from(elf))?;
    println!("{}", image.display());
    Ok(())
}
