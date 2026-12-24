// SPDX-License-Identifier: MPL-2.0

use core::sync::atomic::{AtomicBool, Ordering};

use component::{ComponentInfo, ComponentInitError, InitStage, init_all, init_component};

static INITIALIZED: AtomicBool = AtomicBool::new(false);

#[init_component]
fn initialize() -> Result<(), ComponentInitError> {
    INITIALIZED.store(true, Ordering::Relaxed);
    Ok(())
}

#[test]
fn match_manifest_directory_independently_of_source_path() {
    let info = ComponentInfo::new("component", env!("CARGO_MANIFEST_DIR"), 0);
    init_all(InitStage::Bootstrap, vec![info]).unwrap();
    assert!(INITIALIZED.load(Ordering::Relaxed));
}
