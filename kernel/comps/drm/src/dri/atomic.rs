// SPDX-License-Identifier: MPL-2.0

//! DRM/KMS property, property-blob, and atomic modesetting support.

use alloc::{vec, vec::Vec};

use aster_core::prelude::*;

pub(super) const DRM_MODE_OBJECT_CRTC: u32 = 0xcccc_cccc;
pub(super) const DRM_MODE_OBJECT_CONNECTOR: u32 = 0xc0c0_c0c0;
pub(super) const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;
pub(super) const DRM_MODE_OBJECT_FB: u32 = 0xfbfb_fbfb;
pub(super) const DRM_MODE_OBJECT_ANY: u32 = 0;

pub(super) const DRM_MODE_PROP_RANGE: u32 = 1 << 1;
pub(super) const DRM_MODE_PROP_IMMUTABLE: u32 = 1 << 2;
pub(super) const DRM_MODE_PROP_ENUM: u32 = 1 << 3;
pub(super) const DRM_MODE_PROP_BLOB: u32 = 1 << 4;
pub(super) const DRM_MODE_PROP_OBJECT: u32 = 1 << 6;
pub(super) const DRM_MODE_PROP_SIGNED_RANGE: u32 = 1 << 7;
pub(super) const DRM_MODE_PROP_ATOMIC: u32 = 0x8000_0000;

pub(super) const DRM_MODE_ATOMIC_TEST_ONLY: u32 = 0x0100;
pub(super) const DRM_MODE_ATOMIC_NONBLOCK: u32 = 0x0200;
pub(super) const DRM_MODE_ATOMIC_ALLOW_MODESET: u32 = 0x0400;

/// Supported primary-plane pixel formats (DRM FourCCs).
pub(super) const SUPPORTED_PLANE_FORMATS: [u32; 5] = [
    u32::from_le_bytes(*b"XR24"),
    u32::from_le_bytes(*b"AR24"),
    u32::from_le_bytes(*b"XB24"),
    u32::from_le_bytes(*b"AB24"),
    u32::from_le_bytes(*b"RG16"),
];

// Stable property IDs (distinct from CRTC=1, CONNECTOR=2, ENCODER=3, PLANE=4).
pub(super) const PROP_CONN_CRTC_ID: u32 = 10;
pub(super) const PROP_CONN_DPMS: u32 = 11;
pub(super) const PROP_CRTC_ACTIVE: u32 = 20;
pub(super) const PROP_CRTC_MODE_ID: u32 = 21;
pub(super) const PROP_PLANE_TYPE: u32 = 30;
pub(super) const PROP_PLANE_FB_ID: u32 = 31;
pub(super) const PROP_PLANE_CRTC_ID: u32 = 32;
pub(super) const PROP_PLANE_SRC_X: u32 = 33;
pub(super) const PROP_PLANE_SRC_Y: u32 = 34;
pub(super) const PROP_PLANE_SRC_W: u32 = 35;
pub(super) const PROP_PLANE_SRC_H: u32 = 36;
pub(super) const PROP_PLANE_CRTC_X: u32 = 37;
pub(super) const PROP_PLANE_CRTC_Y: u32 = 38;
pub(super) const PROP_PLANE_CRTC_W: u32 = 39;
pub(super) const PROP_PLANE_CRTC_H: u32 = 40;
pub(super) const PROP_PLANE_FB_DAMAGE_CLIPS: u32 = 41;

pub(super) const MAX_PROP_BLOB_LEN: usize = 64 * 1024;
pub(super) const MAX_ATOMIC_OBJS: usize = 32;
pub(super) const MAX_ATOMIC_PROPS: usize = 256;

/// `struct drm_mode_property_enum` (40 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DrmModePropertyEnum {
    pub value: u64,
    pub name: [u8; 32],
}

/// `struct drm_mode_get_property` (64 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DrmModeGetProperty {
    pub values_ptr: u64,
    pub enum_blob_ptr: u64,
    pub prop_id: u32,
    pub flags: u32,
    pub name: [u8; 32],
    pub count_values: u32,
    pub count_enum_blobs: u32,
}

/// `struct drm_mode_connector_set_property` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DrmModeConnectorSetProperty {
    pub value: u64,
    pub prop_id: u32,
    pub connector_id: u32,
}

/// `struct drm_mode_obj_set_property` (24 bytes on LP64).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DrmModeObjSetProperty {
    pub value: u64,
    pub prop_id: u32,
    pub obj_id: u32,
    pub obj_type: u32,
    pub _pad: u32,
}

/// `struct drm_mode_get_blob` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DrmModeGetBlob {
    pub blob_id: u32,
    pub length: u32,
    pub data: u64,
}

/// `struct drm_mode_create_blob` (16 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DrmModeCreateBlob {
    pub data: u64,
    pub length: u32,
    pub blob_id: u32,
}

/// `struct drm_mode_destroy_blob` (4 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DrmModeDestroyBlob {
    pub blob_id: u32,
}

/// `struct drm_mode_rect` (16 bytes) used by `FB_DAMAGE_CLIPS`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DrmModeRect {
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}

/// `struct drm_mode_atomic` (56 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod)]
pub(super) struct DrmModeAtomic {
    pub flags: u32,
    pub count_objs: u32,
    pub objs_ptr: u64,
    pub count_props_ptr: u64,
    pub props_ptr: u64,
    pub prop_values_ptr: u64,
    pub reserved: u64,
    pub user_data: u64,
}

const _: () = {
    assert!(size_of::<DrmModePropertyEnum>() == 40);
    assert!(size_of::<DrmModeGetProperty>() == 64);
    assert!(size_of::<DrmModeConnectorSetProperty>() == 16);
    assert!(size_of::<DrmModeObjSetProperty>() == 24);
    assert!(size_of::<DrmModeGetBlob>() == 16);
    assert!(size_of::<DrmModeCreateBlob>() == 16);
    assert!(size_of::<DrmModeDestroyBlob>() == 4);
    assert!(size_of::<DrmModeAtomic>() == 56);
};

#[derive(Clone, Copy, Debug)]
pub(super) struct PropSpec {
    pub name: &'static [u8],
    pub flags: u32,
    pub values: &'static [u64],
    pub enums: &'static [(u64, &'static [u8])],
}

const DPMS_ENUMS: [(u64, &[u8]); 4] = [(0, b"On"), (1, b"Standby"), (2, b"Suspend"), (3, b"Off")];

const PLANE_TYPE_ENUMS: [(u64, &[u8]); 3] = [(0, b"Overlay"), (1, b"Primary"), (2, b"Cursor")];

const RANGE_BOOL: [u64; 2] = [0, 1];
const RANGE_U32: [u64; 2] = [0, u32::MAX as u64];
const RANGE_I32_POS: [u64; 2] = [0, i32::MAX as u64];
const RANGE_I32_SIGNED: [u64; 2] = [i32::MIN as i64 as u64, i32::MAX as u64];
const OBJ_CRTC_VAL: [u64; 1] = [DRM_MODE_OBJECT_CRTC as u64];
const OBJ_FB_VAL: [u64; 1] = [DRM_MODE_OBJECT_FB as u64];

pub(super) fn prop_spec(prop_id: u32) -> Option<PropSpec> {
    Some(match prop_id {
        PROP_CONN_CRTC_ID => PropSpec {
            name: b"CRTC_ID",
            flags: DRM_MODE_PROP_OBJECT | DRM_MODE_PROP_ATOMIC,
            values: &OBJ_CRTC_VAL,
            enums: &[],
        },
        PROP_CONN_DPMS => PropSpec {
            name: b"DPMS",
            flags: DRM_MODE_PROP_ENUM,
            values: &[],
            enums: &DPMS_ENUMS,
        },
        PROP_CRTC_ACTIVE => PropSpec {
            name: b"ACTIVE",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            values: &RANGE_BOOL,
            enums: &[],
        },
        PROP_CRTC_MODE_ID => PropSpec {
            name: b"MODE_ID",
            flags: DRM_MODE_PROP_BLOB | DRM_MODE_PROP_ATOMIC,
            values: &[],
            enums: &[],
        },
        PROP_PLANE_TYPE => PropSpec {
            name: b"type",
            flags: DRM_MODE_PROP_ENUM | DRM_MODE_PROP_IMMUTABLE,
            values: &[],
            enums: &PLANE_TYPE_ENUMS,
        },
        PROP_PLANE_FB_ID => PropSpec {
            name: b"FB_ID",
            flags: DRM_MODE_PROP_OBJECT | DRM_MODE_PROP_ATOMIC,
            values: &OBJ_FB_VAL,
            enums: &[],
        },
        PROP_PLANE_CRTC_ID => PropSpec {
            name: b"CRTC_ID",
            flags: DRM_MODE_PROP_OBJECT | DRM_MODE_PROP_ATOMIC,
            values: &OBJ_CRTC_VAL,
            enums: &[],
        },
        PROP_PLANE_SRC_X => PropSpec {
            name: b"SRC_X",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            values: &RANGE_U32,
            enums: &[],
        },
        PROP_PLANE_SRC_Y => PropSpec {
            name: b"SRC_Y",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            values: &RANGE_U32,
            enums: &[],
        },
        PROP_PLANE_SRC_W => PropSpec {
            name: b"SRC_W",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            values: &RANGE_U32,
            enums: &[],
        },
        PROP_PLANE_SRC_H => PropSpec {
            name: b"SRC_H",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            values: &RANGE_U32,
            enums: &[],
        },
        PROP_PLANE_CRTC_X => PropSpec {
            name: b"CRTC_X",
            flags: DRM_MODE_PROP_SIGNED_RANGE | DRM_MODE_PROP_ATOMIC,
            values: &RANGE_I32_SIGNED,
            enums: &[],
        },
        PROP_PLANE_CRTC_Y => PropSpec {
            name: b"CRTC_Y",
            flags: DRM_MODE_PROP_SIGNED_RANGE | DRM_MODE_PROP_ATOMIC,
            values: &RANGE_I32_SIGNED,
            enums: &[],
        },
        PROP_PLANE_CRTC_W => PropSpec {
            name: b"CRTC_W",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            values: &RANGE_I32_POS,
            enums: &[],
        },
        PROP_PLANE_CRTC_H => PropSpec {
            name: b"CRTC_H",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            values: &RANGE_I32_POS,
            enums: &[],
        },
        PROP_PLANE_FB_DAMAGE_CLIPS => PropSpec {
            name: b"FB_DAMAGE_CLIPS",
            flags: DRM_MODE_PROP_BLOB | DRM_MODE_PROP_ATOMIC,
            values: &[],
            enums: &[],
        },
        _ => return None,
    })
}

/// Committed KMS atomic state for the single CRTC/Connector/Primary-Plane pipeline.
#[derive(Clone, Copy, Debug)]
pub(super) struct AtomicState {
    pub conn_crtc_id: u64,
    pub conn_dpms: u64,
    pub crtc_active: u64,
    pub crtc_mode_id: u64,
    pub plane_fb_id: u64,
    pub plane_crtc_id: u64,
    pub plane_src_x: u64,
    pub plane_src_y: u64,
    pub plane_src_w: u64,
    pub plane_src_h: u64,
    pub plane_crtc_x: u64,
    pub plane_crtc_y: u64,
    pub plane_crtc_w: u64,
    pub plane_crtc_h: u64,
    pub plane_fb_damage_clips: u64,
    pub cursor_fb_id: u64,
    pub cursor_crtc_id: u64,
    pub cursor_src_x: u64,
    pub cursor_src_y: u64,
    pub cursor_src_w: u64,
    pub cursor_src_h: u64,
    pub cursor_crtc_x: u64,
    pub cursor_crtc_y: u64,
    pub cursor_crtc_w: u64,
    pub cursor_crtc_h: u64,
}

impl AtomicState {
    pub(super) fn new(crtc_id: u32, width: u32, height: u32) -> Self {
        Self {
            conn_crtc_id: u64::from(crtc_id),
            conn_dpms: 0,
            crtc_active: 1,
            crtc_mode_id: 0,
            plane_fb_id: 0,
            plane_crtc_id: u64::from(crtc_id),
            plane_src_x: 0,
            plane_src_y: 0,
            plane_src_w: u64::from(width) << 16,
            plane_src_h: u64::from(height) << 16,
            plane_crtc_x: 0,
            plane_crtc_y: 0,
            plane_crtc_w: u64::from(width),
            plane_crtc_h: u64::from(height),
            plane_fb_damage_clips: 0,
            cursor_fb_id: 0,
            cursor_crtc_id: 0,
            cursor_src_x: 0,
            cursor_src_y: 0,
            cursor_src_w: 64 << 16,
            cursor_src_h: 64 << 16,
            cursor_crtc_x: 0,
            cursor_crtc_y: 0,
            cursor_crtc_w: 64,
            cursor_crtc_h: 64,
        }
    }

    /// Returns `(prop_id, current_value)` pairs for a given KMS object.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn properties_for(
        &self,
        obj_type: u32,
        obj_id: u32,
        crtc_id: u32,
        connector_id: u32,
        plane_id: u32,
        cursor_plane_id: Option<u32>,
        current_fb_id: Option<u32>,
    ) -> Option<Vec<(u32, u64)>> {
        if (obj_type == DRM_MODE_OBJECT_CONNECTOR || obj_type == DRM_MODE_OBJECT_ANY)
            && obj_id == connector_id
        {
            return Some(vec![
                (PROP_CONN_CRTC_ID, self.conn_crtc_id),
                (PROP_CONN_DPMS, self.conn_dpms),
            ]);
        }
        if (obj_type == DRM_MODE_OBJECT_CRTC || obj_type == DRM_MODE_OBJECT_ANY)
            && obj_id == crtc_id
        {
            return Some(vec![
                (PROP_CRTC_ACTIVE, self.crtc_active),
                (PROP_CRTC_MODE_ID, self.crtc_mode_id),
            ]);
        }
        if (obj_type == DRM_MODE_OBJECT_PLANE || obj_type == DRM_MODE_OBJECT_ANY)
            && obj_id == plane_id
        {
            let fb_val = current_fb_id.map(u64::from).unwrap_or(self.plane_fb_id);
            return Some(vec![
                (PROP_PLANE_TYPE, 1), // Primary plane
                (PROP_PLANE_FB_ID, fb_val),
                (PROP_PLANE_CRTC_ID, self.plane_crtc_id),
                (PROP_PLANE_SRC_X, self.plane_src_x),
                (PROP_PLANE_SRC_Y, self.plane_src_y),
                (PROP_PLANE_SRC_W, self.plane_src_w),
                (PROP_PLANE_SRC_H, self.plane_src_h),
                (PROP_PLANE_CRTC_X, self.plane_crtc_x),
                (PROP_PLANE_CRTC_Y, self.plane_crtc_y),
                (PROP_PLANE_CRTC_W, self.plane_crtc_w),
                (PROP_PLANE_CRTC_H, self.plane_crtc_h),
                (PROP_PLANE_FB_DAMAGE_CLIPS, 0),
            ]);
        }
        if (obj_type == DRM_MODE_OBJECT_PLANE || obj_type == DRM_MODE_OBJECT_ANY)
            && cursor_plane_id == Some(obj_id)
        {
            return Some(vec![
                (PROP_PLANE_TYPE, 2), // Cursor plane
                (PROP_PLANE_FB_ID, self.cursor_fb_id),
                (PROP_PLANE_CRTC_ID, self.cursor_crtc_id),
                (PROP_PLANE_SRC_X, self.cursor_src_x),
                (PROP_PLANE_SRC_Y, self.cursor_src_y),
                (PROP_PLANE_SRC_W, self.cursor_src_w),
                (PROP_PLANE_SRC_H, self.cursor_src_h),
                (PROP_PLANE_CRTC_X, self.cursor_crtc_x),
                (PROP_PLANE_CRTC_Y, self.cursor_crtc_y),
                (PROP_PLANE_CRTC_W, self.cursor_crtc_w),
                (PROP_PLANE_CRTC_H, self.cursor_crtc_h),
            ]);
        }
        None
    }

    /// Stages one property update into `self` with validation.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn stage_property(
        &mut self,
        obj_id: u32,
        prop_id: u32,
        value: u64,
        crtc_id: u32,
        connector_id: u32,
        plane_id: u32,
        cursor_plane_id: Option<u32>,
        has_fb: impl Fn(u32) -> bool,
        has_blob: impl Fn(u32) -> bool,
    ) -> Result<()> {
        if obj_id == connector_id {
            match prop_id {
                PROP_CONN_CRTC_ID => {
                    if value != 0 && value != u64::from(crtc_id) {
                        return Err(errno!(EINVAL, "invalid connector CRTC_ID"));
                    }
                    self.conn_crtc_id = value;
                    return Ok(());
                }
                PROP_CONN_DPMS => {
                    if value > 3 {
                        return Err(errno!(EINVAL, "invalid connector DPMS value"));
                    }
                    self.conn_dpms = value;
                    return Ok(());
                }
                _ => return Err(errno!(EINVAL, "unknown connector property")),
            }
        }
        if obj_id == crtc_id {
            match prop_id {
                PROP_CRTC_ACTIVE => {
                    if value > 1 {
                        return Err(errno!(EINVAL, "CRTC ACTIVE must be 0 or 1"));
                    }
                    self.crtc_active = value;
                    return Ok(());
                }
                PROP_CRTC_MODE_ID => {
                    if value != 0 && !has_blob(value as u32) {
                        return Err(errno!(ENOENT, "unknown CRTC MODE_ID blob"));
                    }
                    self.crtc_mode_id = value;
                    return Ok(());
                }
                _ => return Err(errno!(EINVAL, "unknown CRTC property")),
            }
        }
        if obj_id == plane_id {
            match prop_id {
                PROP_PLANE_TYPE => {
                    return Err(errno!(EINVAL, "plane type property is immutable"));
                }
                PROP_PLANE_FB_ID => {
                    if value != 0 && !has_fb(value as u32) {
                        return Err(errno!(ENOENT, "unknown plane FB_ID"));
                    }
                    self.plane_fb_id = value;
                    return Ok(());
                }
                PROP_PLANE_CRTC_ID => {
                    if value != 0 && value != u64::from(crtc_id) {
                        return Err(errno!(EINVAL, "invalid plane CRTC_ID"));
                    }
                    self.plane_crtc_id = value;
                    return Ok(());
                }
                PROP_PLANE_SRC_X => self.plane_src_x = value,
                PROP_PLANE_SRC_Y => self.plane_src_y = value,
                PROP_PLANE_SRC_W => self.plane_src_w = value,
                PROP_PLANE_SRC_H => self.plane_src_h = value,
                PROP_PLANE_CRTC_X => self.plane_crtc_x = value,
                PROP_PLANE_CRTC_Y => self.plane_crtc_y = value,
                PROP_PLANE_CRTC_W => self.plane_crtc_w = value,
                PROP_PLANE_CRTC_H => self.plane_crtc_h = value,
                PROP_PLANE_FB_DAMAGE_CLIPS => {
                    if value != 0 && !has_blob(value as u32) {
                        return Err(errno!(ENOENT, "unknown plane FB_DAMAGE_CLIPS blob"));
                    }
                    self.plane_fb_damage_clips = value;
                }
                _ => return Err(errno!(EINVAL, "unknown plane property")),
            }
            return Ok(());
        }
        if cursor_plane_id == Some(obj_id) {
            match prop_id {
                PROP_PLANE_TYPE => {
                    return Err(errno!(EINVAL, "cursor plane type property is immutable"));
                }
                PROP_PLANE_FB_ID => {
                    if value != 0 && !has_fb(value as u32) {
                        return Err(errno!(ENOENT, "unknown cursor plane FB_ID"));
                    }
                    self.cursor_fb_id = value;
                }
                PROP_PLANE_CRTC_ID => {
                    if value != 0 && value != u64::from(crtc_id) {
                        return Err(errno!(EINVAL, "invalid cursor plane CRTC_ID"));
                    }
                    self.cursor_crtc_id = value;
                }
                PROP_PLANE_SRC_X => self.cursor_src_x = value,
                PROP_PLANE_SRC_Y => self.cursor_src_y = value,
                PROP_PLANE_SRC_W => self.cursor_src_w = value,
                PROP_PLANE_SRC_H => self.cursor_src_h = value,
                PROP_PLANE_CRTC_X => self.cursor_crtc_x = value,
                PROP_PLANE_CRTC_Y => self.cursor_crtc_y = value,
                PROP_PLANE_CRTC_W => self.cursor_crtc_w = value,
                PROP_PLANE_CRTC_H => self.cursor_crtc_h = value,
                _ => return Err(errno!(EINVAL, "unknown cursor plane property")),
            }
            return Ok(());
        }
        Err(errno!(ENOENT, "unknown KMS object id"))
    }
}

#[cfg(ktest)]
mod test {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn atomic_state_staging_and_validation() {
        let mut st = AtomicState::new(1, 1280, 800);
        // Valid FB_ID & ACTIVE staging.
        assert!(
            st.stage_property(
                4,
                PROP_PLANE_FB_ID,
                7,
                1,
                2,
                4,
                None,
                |id| id == 7,
                |_| false
            )
            .is_ok()
        );
        assert_eq!(st.plane_fb_id, 7);
        // Unknown FB_ID must fail.
        assert!(
            st.stage_property(
                4,
                PROP_PLANE_FB_ID,
                99,
                1,
                2,
                4,
                None,
                |id| id == 7,
                |_| false
            )
            .is_err()
        );
        // Immutable plane type must fail.
        assert!(
            st.stage_property(4, PROP_PLANE_TYPE, 0, 1, 2, 4, None, |_| true, |_| true)
                .is_err()
        );
        // Unknown MODE_ID blob must fail, known blob succeeds.
        assert!(
            st.stage_property(
                1,
                PROP_CRTC_MODE_ID,
                100,
                1,
                2,
                4,
                None,
                |_| true,
                |b| b == 100
            )
            .is_ok()
        );
        assert!(
            st.stage_property(
                1,
                PROP_CRTC_MODE_ID,
                101,
                1,
                2,
                4,
                None,
                |_| true,
                |b| b == 100
            )
            .is_err()
        );
    }
}
