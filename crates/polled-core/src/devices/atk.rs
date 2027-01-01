// Polled - Windows input health check & per-game peripheral profiles
// Copyright (C) 2026 k1jaa
// SPDX-License-Identifier: AGPL-3.0-or-later

//! ATK / VXE (`VID 0x373B`) mouse driver supporting both vendor HID protocols:
//!
//! 1. **ATK Bitmouse V2** (`usage_page 0xFF05`, `usage 0x0001`, 64-byte Output/Input Report ID `0x08`,
//!    command marker `0x72`):
//!    - Covers **ATK Phantom Ultimate** (`373b:12f5` 8K wireless dongle-M1, `373b:12ce`/`1312`/`137e` wired),
//!      **ATK ZERO / ZERO+**, **ATK A9 Ultimate 3.0 / A9 Plus 2.0+ & 3.0 NK / A9 Pro Max 2.0 & 3.0 NK /
//!      A9 Mini+ / A9 Air+**, **ATK Ghost Ultimate**, **ATK F1 V3 Ultimate+**, **ATK X1 Ultimate 2.0+ / Air+**,
//!      **VXE R1 NK / R1 S NK / R1 SE+ HyperCore 26K / R2 SE NK / V3 NK**, and shared 1K/8K Bitmouse receivers.
//! 2. **ATK V1 / CompX-WE** (`usage_page 0xFF02`, `usage 0x0002`, 17-byte Output/Input Report ID `0x08`,
//!    `0x55` complement checksum):
//!    - Covers **ATK A9 Ultimate / Ultra Max 2.0 / NB Ultra / Plus NearLink**, **ATK F1 Pro / Pro Max /
//!      Ultimate / Extreme / Ultimate 2.0 / V3 Ultimate+**, **ATK X1 / Z1 / U2**, **MAD R / MAD R+ /
//!      MAD R Major / Major+**, and **VXE R1 / SE / SE+ / NK** (`0x373B` links).
//!    - Older `0x3554` CompX VXE R1 links remain owned by [`crate::devices::compx`], so the two
//!      drivers never overlap.
//!
//! # Protocol Attribution & Licenses (all AGPL-3.0 compatible)
//! Every USB VID/PID, HID report ID, frame layout, checksum, command ID, register address,
//! sensor DPI grid, and CID/MID catalog entry comes from verified open-source implementations:
//! - `OpenMouse-Project/mouse-protocol` (<https://github.com/OpenMouse-Project/mouse-protocol>)
//!   - `src/bitmouse/index.ts`, `src/drivers/atk/bitmouse-hid.ts`,
//!     `src/atk/index.ts`, `src/drivers/atk/hid.ts`, `src/drivers/atk/products.ts`,
//!     `src/drivers/atk/device-catalog.generated.ts`
//!   - **AGPL-3.0-or-later**, Copyright (C) OpenMouse Project Contributors
//! - `NasirA1991/atk-control` (<https://github.com/NasirA1991/atk-control>)
//!   - `atk_control/protocol.py`, `atk_control/devices.py`, `atk_control/controller.py`
//!   - **MIT License**, Copyright (c) NasirA1991
//!
//! No HID bytes are guessed. Destructive opcodes (Bitmouse V2 reset `0x13`, V1 factory reset
//! `0x09`, USB bootloader upgrade `0x0D`, and dongle pairing commands) are never encoded or sent.
//!
//! # Flash-Wear Protection
//! Both ATK protocols persist settings to onboard profile storage (`supports_volatile_writes = false`).
//! [`crate::devices::SafeDeviceController`] diffs settings and enforces the 4-writes / 60 s window,
//! and `apply_settings` sends only commands for settings that actually changed.

use std::collections::HashSet;
use std::thread;
use std::time::{Duration, Instant};

use hidapi::{HidApi, HidDevice};

use crate::devices::{
    BatteryStatus, DeviceCapabilities, DeviceDriver, DeviceInfo, LiftOffDistance, MouseDevice,
    MouseSettings, SupportTier, WriteMode,
};
use crate::error::{PolledError, Result};
use crate::hid::parse_hid_report_descriptor;

/// ATK / VXE native USB Vendor ID.
pub const ATK_VID: u16 = 0x373B;

/// Shared HID Report ID for both ATK V1 (17B) and Bitmouse V2 (64B) config channels.
pub const ATK_REPORT_ID: u8 = 0x08;

// ── Bitmouse V2 (0xFF05:0x0001, 64-byte Report ID 0x08) ─────────────────────

pub const BITMOUSE_USAGE_PAGE: u16 = 0xFF05;
pub const BITMOUSE_USAGE: u16 = 0x0001;
pub const BITMOUSE_FRAME_LEN: usize = 63;
pub const BITMOUSE_REPORT_LEN: usize = 64;
pub const BITMOUSE_MARKER: u8 = 0x72;
const BITMOUSE_EVENT_STATUS: u8 = 0x73;
const BITMOUSE_ERROR_STATUS: u8 = 0xFF;

pub const BITMOUSE_TARGET_DEVICE: u8 = 0x00;
pub const BITMOUSE_TARGET_MOUSE: u8 = 0x01;

const V2_CMD_SET_RATE: u8 = 0x01;
const V2_CMD_SET_DPI: u8 = 0x02;
const V2_CMD_SET_LOD: u8 = 0x03;
const V2_CMD_GET_BATTERY: u8 = 0x07;
const V2_CMD_READ_CONFIG: u8 = 0x09;
const V2_CMD_SET_ANGLE_SNAP: u8 = 0x0B;
const V2_CMD_SET_RIPPLE: u8 = 0x0C;
const V2_CMD_SET_MOTION_SYNC: u8 = 0x0D;
const V2_CMD_GET_CHARGING: u8 = 0x0F;
const V2_CMD_SET_SLEEP: u8 = 0x15;
const V2_CMD_SET_DEBOUNCE: u8 = 0x16;
const V2_CMD_READ_MEMORY: u8 = 0x17;
const V2_CMD_GET_FIRMWARE: u8 = 0x1C;
const V2_CMD_GET_CID_MID: u8 = 0x4A;
const V2_CMD_GET_ONLINE: u8 = 0x81;
const V2_CMD_GET_DONGLE_VERSION: u8 = 0x88;
const V2_CMD_GET_DONGLE_CID_MID: u8 = 0x89;

const V2_DPI_BLOCK_ADDR: u16 = 1;
const V2_DPI_BLOCK_CHUNK: u8 = 10;
const V2_DPI_BLOCK_CHUNKS: usize = 7;
const V2_DPI_STAGE_COUNT: usize = 8;
const V2_DPI_STAGE_BYTES: usize = 8;
const V2_ADDR_DATA_OFFSET: usize = 3;

const V2_TIMEOUT_MS: u64 = 700;
const V2_PROBE_TIMEOUT_MS: u64 = 350;
const V2_WRITE_SETTLE_MS: u64 = 80;

// ── ATK V1 / CompX-WE (0xFF02:0x0002, 17-byte Report ID 0x08) ───────────────

pub const ATK_V1_USAGE_PAGE: u16 = 0xFF02;
pub const ATK_V1_USAGE: u16 = 0x0002;
pub const ATK_V1_REPORT_LEN: usize = 17;
const ATK_V1_CHECKSUM_TOTAL: u8 = 0x55;

const V1_CMD_BATTERY: u8 = 0x04;
const V1_CMD_WRITE_EEPROM: u8 = 0x07;
const V1_CMD_READ_EEPROM: u8 = 0x08;
const V1_CMD_CID_MID: u8 = 0x10;

const V1_ADDR_SYSTEM: u16 = 0x0000;
const V1_ADDR_LOD: u16 = 0x000A;
const V1_ADDR_DPI_BASE: u16 = 0x000C;
const V1_ADDR_MASTER_DPI_BASE: u16 = 0x1B00;
const V1_ADDR_ADVANCED: u16 = 0x00A9;

const V1_TIMEOUT_MS: i32 = 800;
const V1_MAX_SKIPPED: usize = 10;
const V1_WRITE_SETTLE_MS: u64 = 35;

// ── Shared Sensor, LOD & Polling Metadata ───────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtkSensor {
    Paw3955Master,
    Paw3955Step50,
    Paw3950Ultra,
    Paw3950,
    Paw3950Dm,
    Paw3395Ultra,
    Paw3395,
    Core26k,
    Paw3395Se,
    Paw3315,
    Paw3311,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtkLodScale {
    /// Continuous tenths-mm offset by 6 (`1 = 0.7 mm`, `4 = 1.0 mm`, `11 = 1.7 mm` max).
    SliderFine,
    /// PAW3950 discrete codes (`3 = 0.7 mm`, `1 = 1.0 mm`, `2 = 2.0 mm`).
    Paw3950Discrete,
    /// Whole-millimetre codes (`1 = 1.0 mm`, `2 = 2.0 mm`).
    Millimetres12,
}

impl AtkSensor {
    pub const fn bitmouse_dpi_bounds(self) -> (u16, u16, u16) {
        match self {
            AtkSensor::Paw3955Master => (10, 50_000, 10),
            AtkSensor::Paw3955Step50 => (50, 50_000, 50),
            AtkSensor::Paw3950Ultra => (10, 42_000, 10),
            AtkSensor::Paw3950 | AtkSensor::Paw3950Dm => (50, 36_000, 50),
            AtkSensor::Paw3395Ultra | AtkSensor::Paw3395 => (100, 30_000, 50),
            AtkSensor::Core26k => (50, 26_000, 50),
            AtkSensor::Paw3395Se => (200, 18_000, 50),
            AtkSensor::Paw3315 => (200, 16_000, 100),
            AtkSensor::Paw3311 => (200, 15_000, 100),
        }
    }

    pub const fn v1_dpi_bounds(self) -> (u16, u16, u16) {
        match self {
            AtkSensor::Paw3955Master => (50, 40_000, 10),
            AtkSensor::Paw3955Step50 => (50, 50_000, 50),
            AtkSensor::Paw3950Ultra => (10, 42_000, 10),
            AtkSensor::Paw3950 | AtkSensor::Paw3950Dm => (50, 36_000, 50),
            AtkSensor::Paw3395Ultra | AtkSensor::Paw3395 => (100, 30_000, 50),
            AtkSensor::Core26k => (50, 26_000, 50),
            AtkSensor::Paw3395Se => (200, 18_000, 50),
            AtkSensor::Paw3315 => (200, 16_000, 100),
            AtkSensor::Paw3311 => (200, 15_000, 100),
        }
    }

    /// Validates that `dpi` lies on the exact multi-segment step grid accepted by Bitmouse V2 firmware.
    pub const fn is_bitmouse_dpi_on_grid(self, dpi: u16) -> bool {
        let (min, max, _) = self.bitmouse_dpi_bounds();
        if dpi < min || dpi > max {
            return false;
        }
        match self {
            AtkSensor::Paw3955Master => {
                if dpi < 10_000 {
                    (dpi - 10).is_multiple_of(10)
                } else if dpi < 40_000 {
                    (dpi - 10_000).is_multiple_of(50)
                } else {
                    (dpi - 40_000).is_multiple_of(100)
                }
            }
            AtkSensor::Paw3950Ultra => {
                if dpi < 10_000 {
                    (dpi - 10).is_multiple_of(10)
                } else if dpi < 30_000 {
                    (dpi - 10_000).is_multiple_of(50)
                } else {
                    (dpi - 30_000).is_multiple_of(100)
                }
            }
            AtkSensor::Core26k => {
                if dpi < 10_000 {
                    (dpi - 50).is_multiple_of(50)
                } else {
                    (dpi - 10_000).is_multiple_of(100)
                }
            }
            AtkSensor::Paw3955Step50
            | AtkSensor::Paw3950
            | AtkSensor::Paw3950Dm
            | AtkSensor::Paw3395Ultra
            | AtkSensor::Paw3395
            | AtkSensor::Paw3395Se => (dpi - min).is_multiple_of(50),
            AtkSensor::Paw3315 | AtkSensor::Paw3311 => (dpi - min).is_multiple_of(100),
        }
    }

    pub const fn default_bitmouse_lod_scale(self) -> AtkLodScale {
        match self {
            AtkSensor::Paw3955Master | AtkSensor::Paw3950Ultra => AtkLodScale::SliderFine,
            AtkSensor::Paw3950 | AtkSensor::Paw3950Dm => AtkLodScale::Paw3950Discrete,
            _ => AtkLodScale::Millimetres12,
        }
    }

    pub const fn default_v1_lod_scale(self) -> AtkLodScale {
        match self {
            AtkSensor::Paw3955Master | AtkSensor::Paw3955Step50 | AtkSensor::Paw3950Ultra => {
                AtkLodScale::SliderFine
            }
            AtkSensor::Paw3950 | AtkSensor::Paw3950Dm => AtkLodScale::Paw3950Discrete,
            _ => AtkLodScale::Millimetres12,
        }
    }
}

impl AtkLodScale {
    pub fn options(self) -> Vec<LiftOffDistance> {
        match self {
            AtkLodScale::SliderFine | AtkLodScale::Paw3950Discrete => LiftOffDistance::ALL.to_vec(),
            AtkLodScale::Millimetres12 => vec![LiftOffDistance::Mm10, LiftOffDistance::Mm20],
        }
    }

    /// Encodes a Polled LOD preset into the 1-based register level (`level`).
    pub fn encode_level(self, lod: LiftOffDistance) -> Option<u8> {
        match self {
            AtkLodScale::SliderFine => Some(match lod {
                LiftOffDistance::Mm07 => 1,
                LiftOffDistance::Mm10 => 4,
                LiftOffDistance::Mm20 => 11,
            }),
            AtkLodScale::Paw3950Discrete => Some(match lod {
                LiftOffDistance::Mm07 => 3,
                LiftOffDistance::Mm10 => 1,
                LiftOffDistance::Mm20 => 2,
            }),
            AtkLodScale::Millimetres12 => match lod {
                LiftOffDistance::Mm10 => Some(1),
                LiftOffDistance::Mm20 => Some(2),
                LiftOffDistance::Mm07 => None,
            },
        }
    }

    /// Decodes a 1-based register level (`offset_calibration + 1` on Bitmouse V2, or raw byte on V1).
    pub fn decode_level(self, level: u8) -> Option<LiftOffDistance> {
        if level == 0 {
            return None;
        }
        match self {
            AtkLodScale::SliderFine => {
                if level <= 3 {
                    Some(LiftOffDistance::Mm07)
                } else if level <= 8 {
                    Some(LiftOffDistance::Mm10)
                } else if level <= 14 {
                    Some(LiftOffDistance::Mm20)
                } else {
                    None
                }
            }
            AtkLodScale::Paw3950Discrete => match level {
                3 => Some(LiftOffDistance::Mm07),
                1 => Some(LiftOffDistance::Mm10),
                2 => Some(LiftOffDistance::Mm20),
                _ => None,
            },
            AtkLodScale::Millimetres12 => match level {
                1 => Some(LiftOffDistance::Mm10),
                2 => Some(LiftOffDistance::Mm20),
                _ => None,
            },
        }
    }
}

fn polling_rates_up_to(max_hz: u16) -> Vec<u16> {
    [125, 250, 500, 1000, 2000, 4000, 8000]
        .into_iter()
        .filter(|&hz| hz <= max_hz)
        .collect()
}

// ═══════════════════════════════════════════════════════════════════════════
// PART 1: ATK Bitmouse V2 Protocol (0xFF05:0x0001, 64-byte Report ID 0x08)
// ═══════════════════════════════════════════════════════════════════════════

/// Low-byte sum of `frame[1..63]` placed at `frame[0]` (wire byte 1 after Report ID `0x08`).
pub fn bitmouse_checksum(frame63: &[u8; BITMOUSE_FRAME_LEN]) -> u8 {
    frame63[1..].iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

/// Builds a 64-byte Bitmouse V2 Output report (Report ID `0x08` + 63-byte frame).
pub fn build_bitmouse_request(
    target: u8,
    command_id: u8,
    param_len: u8,
    cmd_len: u8,
    payload: &[u8],
) -> [u8; BITMOUSE_REPORT_LEN] {
    let mut frame = [0u8; BITMOUSE_FRAME_LEN];
    frame[1] = BITMOUSE_MARKER;
    frame[2] = param_len;
    frame[3] = 0x00;
    frame[4] = target;
    frame[5] = command_id;
    frame[6] = cmd_len;
    let copy_len = payload.len().min(BITMOUSE_FRAME_LEN - 7);
    frame[7..7 + copy_len].copy_from_slice(&payload[..copy_len]);
    frame[0] = bitmouse_checksum(&frame);

    let mut report = [0u8; BITMOUSE_REPORT_LEN];
    report[0] = ATK_REPORT_ID;
    report[1..].copy_from_slice(&frame);
    report
}

/// Decodes a raw Bitmouse V2 input report for `expected_cmd`.
///
/// - Returns `None` if the packet is unrelated, malformed, or an unsolicited `0x73` event.
/// - Returns `Some(Err(status))` if the device explicitly rejected the command (`0xFF`).
/// - Returns `Some(Ok(payload))` with the payload trimmed to the reply's declared length
///   (discarding stale tail bytes left over from earlier exchanges).
pub fn decode_bitmouse_reply(
    raw: &[u8],
    expected_cmd: u8,
) -> Option<std::result::Result<Vec<u8>, u8>> {
    if raw.is_empty() {
        return None;
    }
    let data = if raw[0] == ATK_REPORT_ID {
        &raw[1..]
    } else if raw[0] == BITMOUSE_MARKER {
        raw
    } else {
        return None;
    };
    if data.len() < 6 || data[0] != BITMOUSE_MARKER {
        return None;
    }
    let status = data[1];
    if status == BITMOUSE_EVENT_STATUS {
        return None;
    }
    if data[4] != expected_cmd {
        return None;
    }
    if status == BITMOUSE_ERROR_STATUS {
        return Some(Err(status));
    }
    if status != 0x00 {
        return None;
    }
    let declared = usize::from(data[5]);
    let available = data.len() - 6;
    if declared > available {
        return None;
    }
    Some(Ok(data[6..6 + declared].to_vec()))
}

pub fn decode_bitmouse_polling_rate(code: u8) -> Option<u16> {
    match code {
        0 => Some(1000),
        1 => Some(500),
        2 => Some(250),
        3 => Some(125),
        4 => Some(8000),
        5 => Some(4000),
        6 => Some(2000),
        _ => None,
    }
}

pub fn encode_bitmouse_polling_rate(hz: u16) -> Option<u8> {
    match hz {
        1000 => Some(0),
        500 => Some(1),
        250 => Some(2),
        125 => Some(3),
        8000 => Some(4),
        4000 => Some(5),
        2000 => Some(6),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitmouseConfig {
    pub profile: u8,
    pub config_version: u8,
    pub polling_rate_hz: Option<u16>,
    pub silent_height: u8,
    pub offset_calibration: u8,
    pub motion_sync: bool,
    pub angle_snapping: bool,
    pub ripple_control: bool,
    pub sleep_seconds: u16,
    pub debounce_ms: u8,
}

pub fn decode_bitmouse_config(payload: &[u8]) -> Option<BitmouseConfig> {
    if payload.len() < 12 {
        return None;
    }
    Some(BitmouseConfig {
        profile: payload[0],
        config_version: payload[1],
        polling_rate_hz: decode_bitmouse_polling_rate(payload[2]),
        silent_height: payload[4],
        offset_calibration: payload[5],
        motion_sync: payload[6] == 1,
        angle_snapping: payload[7] == 1,
        ripple_control: payload[8] == 1,
        sleep_seconds: u16::from_le_bytes([payload[9], payload[10]]),
        debounce_ms: payload[11],
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitmouseDpiStage {
    pub x: u16,
    pub y: u16,
    pub blue: u8,
    pub green: u8,
    pub red: u8,
    pub reserved: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitmouseDpiBlock {
    pub current_index: u8,
    pub table_size: u8,
    pub stages: [BitmouseDpiStage; V2_DPI_STAGE_COUNT],
}

impl BitmouseDpiBlock {
    /// Leading non-zero stages up to `table_size` (unused Bitmouse slots read as `0` DPI).
    pub fn enabled_stages(&self) -> Vec<BitmouseDpiStage> {
        let limit = usize::from(self.table_size).clamp(1, V2_DPI_STAGE_COUNT);
        let mut out = Vec::with_capacity(limit);
        for stage in self.stages.iter().take(limit) {
            if stage.x == 0 {
                break;
            }
            out.push(*stage);
        }
        out
    }
}

pub fn decode_bitmouse_dpi_block(bytes: &[u8]) -> Option<BitmouseDpiBlock> {
    const NEEDED: usize = 2 + V2_DPI_STAGE_COUNT * V2_DPI_STAGE_BYTES;
    if bytes.len() < NEEDED {
        return None;
    }
    let mut stages = [BitmouseDpiStage {
        x: 0,
        y: 0,
        blue: 0,
        green: 0,
        red: 0,
        reserved: 0,
    }; V2_DPI_STAGE_COUNT];
    for (idx, slot) in stages.iter_mut().enumerate() {
        let at = 2 + idx * V2_DPI_STAGE_BYTES;
        *slot = BitmouseDpiStage {
            x: u16::from_le_bytes([bytes[at], bytes[at + 1]]),
            y: u16::from_le_bytes([bytes[at + 2], bytes[at + 3]]),
            blue: bytes[at + 4],
            green: bytes[at + 5],
            red: bytes[at + 6],
            reserved: bytes[at + 7],
        };
    }
    Some(BitmouseDpiBlock {
        current_index: bytes[0],
        table_size: bytes[1],
        stages,
    })
}

/// Builds the 10-byte payload for `V2_CMD_SET_DPI (0x02)`.
pub fn encode_bitmouse_dpi_payload(
    stage_idx: u8,
    x: u16,
    y: u16,
    blue: u8,
    green: u8,
    red: u8,
    enable: bool,
) -> [u8; 10] {
    let xb = x.to_le_bytes();
    let yb = y.to_le_bytes();
    [
        stage_idx,
        xb[0],
        xb[1],
        yb[0],
        yb[1],
        blue,
        green,
        red,
        0x00,
        u8::from(enable),
    ]
}

/// Decodes a 6-byte Bitmouse V2 `mouseCidMid (0x4A)` / `getMouseCidMidDongle (0x89)` payload.
pub fn decode_bitmouse_cid_mid(payload: &[u8]) -> Option<(u8, u32)> {
    if payload.len() < 6 || payload[0] != 0 {
        return None;
    }
    let cid = payload[1];
    let mid = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    if cid == 0 && mid == 0 {
        return None;
    }
    Some((cid, mid))
}

pub fn decode_bitmouse_battery(
    level_payload: &[u8],
    charge_payload: &[u8],
) -> Option<BatteryStatus> {
    let percent = *level_payload.first()?;
    if percent > 100 {
        return None;
    }
    let charging = charge_payload
        .first()
        .copied()
        .is_some_and(|b| b == 1 || b == 0x3B);
    let voltage_mv = if level_payload.len() >= 3 {
        let mv = u16::from_le_bytes([level_payload[1], level_payload[2]]);
        (1000..=6000).contains(&mv).then_some(mv)
    } else {
        None
    };
    Some(BatteryStatus {
        percent,
        charging,
        voltage_mv,
    })
}

// ── Bitmouse V2 Product & CID/MID Catalog ───────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitmouseModelSpec {
    pub brand: &'static str,
    pub name: &'static str,
    pub sensor: AtkSensor,
    pub max_polling_hz: u16,
    pub debounce_min_ms: u8,
    pub debounce_max_ms: u8,
    pub lod_scale: AtkLodScale,
    pub supports_xy_dpi: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitmousePidSpec {
    pub pid: u16,
    pub brand: &'static str,
    pub name: &'static str,
    pub receiver: bool,
    pub nearlink: bool,
    pub sensor: AtkSensor,
    pub max_polling_hz: u16,
    pub debounce_min_ms: u8,
    pub debounce_max_ms: u8,
    pub lod_scale: AtkLodScale,
    pub supports_xy_dpi: bool,
}

const fn bm_model(
    brand: &'static str,
    name: &'static str,
    sensor: AtkSensor,
    max_polling_hz: u16,
    debounce_min_ms: u8,
    debounce_max_ms: u8,
    supports_xy_dpi: bool,
) -> BitmouseModelSpec {
    BitmouseModelSpec {
        brand,
        name,
        sensor,
        max_polling_hz,
        debounce_min_ms,
        debounce_max_ms,
        lod_scale: sensor.default_bitmouse_lod_scale(),
        supports_xy_dpi,
    }
}

/// Resolves a Bitmouse V2 mouse from its runtime `(cid, mid)` reply (`0x4A` / `0x89`).
pub fn lookup_bitmouse_by_cid_mid(cid: u8, mid: u32) -> Option<BitmouseModelSpec> {
    Some(match (cid, mid) {
        (1, 1) => bm_model(
            "ATK",
            "ATK ZERO",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        (1, 2) => bm_model(
            "ATK",
            "ATK A9 Ultimate 3.0",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        (1, 3) => bm_model(
            "ATK",
            "ATK Ghost Ultimate",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        (1, 4) => bm_model(
            "ATK",
            "ATK A9 Mini +",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        (1, 6) => bm_model(
            "ATK",
            "ATK A9 Air +",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        (1, 7) => bm_model(
            "ATK",
            "ATK A9 Ultra Max 2.0 +",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        (1, 8) | (8, 1) => bm_model(
            "ATK",
            "ATK ZERO +",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        (1, 9) | (1, 15) => bm_model(
            "ATK",
            "ATK A9 Ultimate +",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        (1, 10) | (1, 21) | (1, 36) => bm_model(
            "ATK",
            "ATK Phantom Ultimate",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        (1, 12) => bm_model(
            "ATK",
            "ATK X1 Ultimate 2.0+",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        (1, 13) => bm_model(
            "ATK",
            "ATK X1 Ultra Max 2.0+ Tri-Mode",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        (1, 14) => bm_model(
            "ATK",
            "ATK X1 Air+",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        (1, 16) => bm_model(
            "ATK",
            "ATK A9 Mini",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        (1, 17) | (1, 18) | (1, 28) => bm_model(
            "ATK",
            "ATK F1 V3 Ultimate+",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        (1, 19) => bm_model(
            "ATK",
            "ATK F1 V3 Ultra Max",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        (1, 22) => bm_model(
            "ATK",
            "ATK A9 Ultimate",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        (1, 24) => bm_model(
            "ATK",
            "ATK ZERO + Gengar Edition",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        (1, 26) => bm_model(
            "ATK",
            "ATK A9 Air",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        (1, 27) => bm_model(
            "ATK",
            "ATK F1 V3 Ultimate",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        (1, 11)
        | (1, 20)
        | (1, 23)
        | (1, 30)
        | (1, 31)
        | (1, 33)
        | (1, 34)
        | (1, 35)
        | (1, 38)
        | (5, 3) => bm_model(
            "ATK",
            "ATK PAW3955 Mouse",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        (1, 25) | (1, 29) => bm_model(
            "ATK",
            "ATK PAW3950 Ultra Mouse",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        (2, 1) => bm_model(
            "ATK",
            "ATK A9 Pro Max 2.0 NK",
            AtkSensor::Paw3395Ultra,
            8000,
            1,
            20,
            true,
        ),
        (2, 2) => bm_model(
            "ATK",
            "ATK A9 SE NK",
            AtkSensor::Paw3311,
            1000,
            1,
            20,
            false,
        ),
        (2, 3) => bm_model(
            "ATK",
            "ATK A9 2.0 NK",
            AtkSensor::Paw3395Se,
            1000,
            1,
            20,
            false,
        ),
        (2, 4) => bm_model(
            "ATK",
            "ATK A9 Plus NK",
            AtkSensor::Paw3395Ultra,
            1000,
            1,
            20,
            true,
        ),
        (2, 5) => bm_model("VXE", "VXE V3 NK", AtkSensor::Paw3311, 1000, 1, 20, false),
        (2, 6) => bm_model(
            "VXE",
            "VXE V3 Pro NK",
            AtkSensor::Paw3395Se,
            1000,
            1,
            20,
            false,
        ),
        (2, 7) => bm_model(
            "VXE",
            "VXE V3 Plus",
            AtkSensor::Paw3395Ultra,
            1000,
            1,
            20,
            true,
        ),
        (2, 8) => bm_model("VXE", "VXE R1 NK", AtkSensor::Paw3395Se, 1000, 1, 20, false),
        (2, 9) => bm_model("VXE", "VXE R1 S NK", AtkSensor::Paw3311, 1000, 1, 20, false),
        (2, 13) => bm_model(
            "ATK",
            "ATK A9 Plus 2.0+",
            AtkSensor::Paw3950Ultra,
            1000,
            1,
            20,
            true,
        ),
        (2, 14) => bm_model(
            "ATK",
            "ATK A9 Pro Max 2.0 NK",
            AtkSensor::Paw3950Ultra,
            8000,
            1,
            20,
            true,
        ),
        (2, 15) => bm_model(
            "VXE",
            "VXE V3 Pro Max",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        (2, 16) => bm_model(
            "ATK",
            "ATK X1 SE NearLink",
            AtkSensor::Paw3395Se,
            1000,
            1,
            20,
            false,
        ),
        (2, 17) => bm_model(
            "VXE",
            "VXE R1 Pro Max 2.0 NK",
            AtkSensor::Paw3950Ultra,
            8000,
            1,
            20,
            true,
        ),
        (2, 19) => bm_model(
            "VXE",
            "VXE R2 SE NK",
            AtkSensor::Paw3315,
            1000,
            1,
            20,
            false,
        ),
        (2, 20) => bm_model(
            "ATK",
            "ATK A9 NB Ultra",
            AtkSensor::Paw3950Ultra,
            8000,
            1,
            20,
            true,
        ),
        (2, 21) | (2, 45) => bm_model("VXE", "VXE V3 NK", AtkSensor::Paw3315, 1000, 1, 20, false),
        (2, 22) | (2, 42) => bm_model(
            "VXE",
            "VXE R1 SE+ (HyperCore 26K)",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        (2, 25) => bm_model(
            "ATK",
            "ATK U2 Plus NK",
            AtkSensor::Paw3950Ultra,
            1000,
            1,
            20,
            true,
        ),
        (2, 26) => bm_model(
            "ATK",
            "ATK A9 Plus NK",
            AtkSensor::Paw3950Dm,
            1000,
            1,
            20,
            true,
        ),
        (2, 27) => bm_model(
            "ATK",
            "ATK A9 Pro Max 2.0 NK",
            AtkSensor::Paw3950Dm,
            8000,
            1,
            20,
            true,
        ),
        (2, 28) | (2, 43) => bm_model("VXE", "VXE R1 NK", AtkSensor::Core26k, 1000, 1, 20, true),
        (2, 29) | (2, 38) => bm_model(
            "ATK",
            "ATK A9 3.0 NK",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        (2, 30) => bm_model(
            "VXE",
            "VXE V3 Pro NK",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        (2, 31) | (2, 44) => bm_model("VXE", "VXE R1 S NK", AtkSensor::Paw3315, 1000, 1, 20, false),
        (2, 32) | (2, 39) => bm_model(
            "ATK",
            "ATK A9 SE 3.0 NK",
            AtkSensor::Paw3315,
            1000,
            1,
            20,
            false,
        ),
        (2, 33) => bm_model("ATK", "ATK X1 SE NK", AtkSensor::Core26k, 1000, 1, 20, true),
        (2, 34) | (2, 40) => bm_model(
            "ATK",
            "ATK A9 Plus 3.0 NK",
            AtkSensor::Paw3950Ultra,
            1000,
            1,
            20,
            true,
        ),
        (2, 35) | (2, 41) => bm_model(
            "ATK",
            "ATK A9 Pro Max 3.0 NK",
            AtkSensor::Paw3950Ultra,
            8000,
            1,
            20,
            true,
        ),
        (2, 48) => bm_model(
            "VXE",
            "VXE V3 Silent NK",
            AtkSensor::Paw3315,
            1000,
            1,
            20,
            false,
        ),
        (2, 49) => bm_model(
            "VXE",
            "VXE V3 Pro Silent NK",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        (2, 50) => bm_model(
            "ATK",
            "ATK X1 V3 SE NK",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        (2, 18) | (2, 23) | (2, 36) | (2, 37) => bm_model(
            "ATK",
            "ATK PAW3950 Ultra NK",
            AtkSensor::Paw3950Ultra,
            8000,
            1,
            20,
            true,
        ),
        (2, 46) | (2, 47) => bm_model(
            "ATK",
            "ATK Core26K NK",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        _ => return None,
    })
}

#[allow(clippy::too_many_arguments)]
const fn bm_wired(
    pid: u16,
    brand: &'static str,
    name: &'static str,
    sensor: AtkSensor,
    max_polling_hz: u16,
    debounce_min_ms: u8,
    debounce_max_ms: u8,
    supports_xy_dpi: bool,
) -> BitmousePidSpec {
    BitmousePidSpec {
        pid,
        brand,
        name,
        receiver: false,
        nearlink: false,
        sensor,
        max_polling_hz,
        debounce_min_ms,
        debounce_max_ms,
        lod_scale: sensor.default_bitmouse_lod_scale(),
        supports_xy_dpi,
    }
}

const fn bm_rx(
    pid: u16,
    name: &'static str,
    nearlink: bool,
    sensor: AtkSensor,
    max_polling_hz: u16,
) -> BitmousePidSpec {
    BitmousePidSpec {
        pid,
        brand: "ATK",
        name,
        receiver: true,
        nearlink,
        sensor,
        max_polling_hz,
        debounce_min_ms: if nearlink { 1 } else { 0 },
        debounce_max_ms: if nearlink { 20 } else { 15 },
        lod_scale: sensor.default_bitmouse_lod_scale(),
        supports_xy_dpi: true,
    }
}

/// Resolves a known Bitmouse V2 (`0x373B` / `0xFF05`) USB Product ID.
pub fn lookup_bitmouse_by_pid(pid: u16) -> Option<BitmousePidSpec> {
    Some(match pid {
        // Receivers / 8K & NearLink dongles
        0x1155 => bm_rx(
            pid,
            "ATK ZERO (8K Receiver)",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x11DC => bm_rx(
            pid,
            "ATK NearLink 8K NANO Receiver",
            true,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x1216 => bm_rx(
            pid,
            "ATK / VXE NearLink 1K Receiver",
            true,
            AtkSensor::Paw3950Ultra,
            1000,
        ),
        0x124F => bm_rx(
            pid,
            "ATK 8K Receiver-L0",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x1290 => bm_rx(
            pid,
            "ATK 8K Receiver-M1",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x1291 => bm_rx(
            pid,
            "ATK 8K NANO Receiver-M1",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x12AF => bm_rx(
            pid,
            "ATK 8K NANO Receiver-L",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x12CD => bm_rx(
            pid,
            "ATK 8K NANO Receiver-M1",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x12D1 => bm_rx(
            pid,
            "ATK 8K Tower Receiver",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x12EA => bm_rx(
            pid,
            "ATK 8K Receiver-G",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        // Verified Windows HID dump: 373b:12f5 "ATK / Wireless mouse 8k dongle-M1"
        // (up=0xff05 u=0x0001 in:[0x08(64B)] out:[0x08(64B)]), ATK HUB catalog: ATK PHANTOM ULTIMATE.
        0x12F5 => bm_rx(
            pid,
            "ATK Phantom Ultimate",
            false,
            AtkSensor::Paw3955Master,
            8000,
        ),
        0x1302 => bm_rx(
            pid,
            "ATK 8K Receiver-O",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x1315 => bm_rx(
            pid,
            "ATK 8K NANO Receiver-M1",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x1332 => bm_rx(
            pid,
            "ATK 8K Receiver-G",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x133E => bm_rx(
            pid,
            "ATK 8K NANO Receiver-A1",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x133F => bm_rx(
            pid,
            "ATK / VXE NearLink NANO Receiver",
            true,
            AtkSensor::Core26k,
            1000,
        ),
        0x1346 => bm_rx(
            pid,
            "ATK 8K Receiver-M2",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x1347 | 0x1348 => bm_rx(
            pid,
            "ATK 8K NANO Receiver-M1",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x134B => bm_rx(
            pid,
            "ATK 8K Wireless Receiver",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),
        0x1375 => bm_rx(
            pid,
            "ATK 8K Receiver-O",
            false,
            AtkSensor::Paw3950Ultra,
            8000,
        ),

        // Wired Bitmouse V2 mice
        0x1154 => bm_wired(
            pid,
            "ATK",
            "ATK ZERO",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        0x11DB => bm_wired(
            pid,
            "ATK",
            "ATK A9 Pro Max 2.0 NK",
            AtkSensor::Paw3395Ultra,
            8000,
            1,
            20,
            true,
        ),
        0x1211 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Ultimate 3.0",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        0x1213 => bm_wired(
            pid,
            "VXE",
            "VXE V3 NK",
            AtkSensor::Paw3311,
            1000,
            1,
            20,
            false,
        ),
        0x1214 => bm_wired(
            pid,
            "VXE",
            "VXE V3 Pro NK",
            AtkSensor::Paw3395Se,
            1000,
            1,
            20,
            false,
        ),
        0x1215 => bm_wired(
            pid,
            "VXE",
            "VXE V3 Plus",
            AtkSensor::Paw3395Ultra,
            1000,
            1,
            20,
            true,
        ),
        0x1222 => bm_wired(
            pid,
            "ATK",
            "ATK A9 SE NK",
            AtkSensor::Paw3311,
            1000,
            1,
            20,
            false,
        ),
        0x1223 => bm_wired(
            pid,
            "ATK",
            "ATK A9 2.0 NK",
            AtkSensor::Paw3395Se,
            1000,
            1,
            20,
            false,
        ),
        0x1224 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Plus NK",
            AtkSensor::Paw3395Ultra,
            1000,
            1,
            20,
            true,
        ),
        0x123A => bm_wired(
            pid,
            "ATK",
            "ATK Ghost Ultimate",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        0x124C => bm_wired(
            pid,
            "VXE",
            "VXE R1 NK",
            AtkSensor::Paw3395Se,
            1000,
            1,
            20,
            false,
        ),
        0x124D => bm_wired(
            pid,
            "VXE",
            "VXE R1 S NK",
            AtkSensor::Paw3311,
            1000,
            1,
            20,
            false,
        ),
        0x1251 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Mini +",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        0x1263 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Plus 2.0+",
            AtkSensor::Paw3950Ultra,
            1000,
            1,
            20,
            true,
        ),
        0x1264 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Pro Max 2.0 NK",
            AtkSensor::Paw3950Ultra,
            8000,
            1,
            20,
            true,
        ),
        0x1268 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Mini",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        0x127B => bm_wired(
            pid,
            "VXE",
            "VXE V3 Pro Max",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        0x1287 | 0x12F1 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Ultimate +",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        0x1288 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Air +",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        0x128F => bm_wired(
            pid,
            "ATK",
            "ATK A9 Ultra Max 2.0 +",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        0x1299 => bm_wired(
            pid,
            "ATK",
            "ATK X1 SE NearLink",
            AtkSensor::Paw3395Se,
            1000,
            1,
            20,
            false,
        ),
        0x129A => bm_wired(
            pid,
            "VXE",
            "VXE R1 Pro Max 2.0 NK",
            AtkSensor::Paw3950Ultra,
            8000,
            1,
            20,
            true,
        ),
        0x129E => bm_wired(
            pid,
            "ATK",
            "ATK ZERO +",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        0x12B1 => bm_wired(
            pid,
            "VXE",
            "VXE R2 SE NK",
            AtkSensor::Paw3315,
            1000,
            1,
            20,
            false,
        ),
        0x12CE | 0x1312 | 0x137E => bm_wired(
            pid,
            "ATK",
            "ATK Phantom Ultimate",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        0x12D0 => bm_wired(
            pid,
            "ATK",
            "ATK A9 NB Ultra",
            AtkSensor::Paw3950Ultra,
            8000,
            1,
            20,
            true,
        ),
        0x12D2 | 0x135D => bm_wired(
            pid,
            "VXE",
            "VXE V3 NK",
            AtkSensor::Paw3315,
            1000,
            1,
            20,
            false,
        ),
        0x12D9 => bm_wired(
            pid,
            "ATK",
            "ATK X1 Ultimate 2.0+",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        0x12DC | 0x1368 => bm_wired(
            pid,
            "VXE",
            "VXE R1 SE+ (HyperCore 26K)",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        0x12DE => bm_wired(
            pid,
            "ATK",
            "ATK X1 Ultra Max 2.0+ Tri-Mode",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        0x12E3 => bm_wired(
            pid,
            "ATK",
            "ATK U2 Plus NK",
            AtkSensor::Paw3950Ultra,
            1000,
            1,
            20,
            true,
        ),
        0x12EC => bm_wired(
            pid,
            "ATK",
            "ATK X1 Air+",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        0x1300 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Plus NK",
            AtkSensor::Paw3950Dm,
            1000,
            1,
            20,
            true,
        ),
        0x1301 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Pro Max 2.0 NK",
            AtkSensor::Paw3950Dm,
            8000,
            1,
            20,
            true,
        ),
        0x1304 | 0x1308 | 0x1345 => bm_wired(
            pid,
            "ATK",
            "ATK F1 V3 Ultimate+",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        0x1305 | 0x134E => bm_wired(
            pid,
            "ATK",
            "ATK A9 3.0 NK",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        0x1306 => bm_wired(
            pid,
            "VXE",
            "VXE V3 Pro NK",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        0x1307 => bm_wired(
            pid,
            "ATK",
            "ATK F1 V3 Ultra Max",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        0x130E => bm_wired(
            pid,
            "ATK",
            "ATK X1 SE NK",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        0x130F | 0x134D => bm_wired(
            pid,
            "ATK",
            "ATK A9 SE 3.0 NK",
            AtkSensor::Paw3315,
            1000,
            1,
            20,
            false,
        ),
        0x1310 | 0x135B => bm_wired(
            pid,
            "VXE",
            "VXE R1 S NK",
            AtkSensor::Paw3315,
            1000,
            1,
            20,
            false,
        ),
        0x1311 | 0x135C => bm_wired(
            pid,
            "VXE",
            "VXE R1 NK",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        0x1314 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Ultimate",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        0x1331 => bm_wired(
            pid,
            "ATK",
            "ATK ZERO + Gengar Edition",
            AtkSensor::Paw3955Master,
            8000,
            0,
            15,
            true,
        ),
        0x1337 | 0x134F => bm_wired(
            pid,
            "ATK",
            "ATK A9 Plus 3.0 NK",
            AtkSensor::Paw3950Ultra,
            1000,
            1,
            20,
            true,
        ),
        0x1338 | 0x1350 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Pro Max 3.0 NK",
            AtkSensor::Paw3950Ultra,
            8000,
            1,
            20,
            true,
        ),
        0x1343 => bm_wired(
            pid,
            "ATK",
            "ATK A9 Air",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        0x1344 => bm_wired(
            pid,
            "ATK",
            "ATK F1 V3 Ultimate",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            15,
            true,
        ),
        0x1366 => bm_wired(
            pid,
            "VXE",
            "VXE V3 Silent NK",
            AtkSensor::Paw3315,
            1000,
            1,
            20,
            false,
        ),
        0x1367 => bm_wired(
            pid,
            "VXE",
            "VXE V3 Pro Silent NK",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        0x1376 => bm_wired(
            pid,
            "ATK",
            "ATK X1 V3 SE NK",
            AtkSensor::Core26k,
            1000,
            1,
            20,
            true,
        ),
        _ => return None,
    })
}

/// Hardware device speaking the ATK Bitmouse V2 (`0xFF05:0x0001`, 64-byte Report `0x08`) protocol.
pub struct AtkBitmouseDevice {
    hid: HidDevice,
    pid: u16,
    vid_pid: String,
    out_report_len: usize,
    is_receiver: bool,
    is_nearlink: bool,
    link_max_polling_hz: u16,
    model: BitmouseModelSpec,
    display_name: String,
    resolved_from_cid_mid: bool,
    /// Cached `(param_len, cmd_len)` for `V2_CMD_READ_CONFIG (0x09)`: `(20, 18)` or `(19, 17)`.
    config_cmd_lengths: (u8, u8),
}

impl AtkBitmouseDevice {
    fn dev_err(&self, message: impl Into<String>) -> PolledError {
        PolledError::Device {
            device: self.display_name.clone(),
            message: message.into(),
        }
    }

    fn mouse_target(&self) -> u8 {
        if self.is_receiver {
            BITMOUSE_TARGET_MOUSE
        } else {
            BITMOUSE_TARGET_DEVICE
        }
    }

    fn drain_input(hid: &HidDevice) {
        let mut scratch = [0u8; 65];
        for _ in 0..8 {
            match hid.read_timeout(&mut scratch, 2) {
                Ok(n) if n > 0 => continue,
                _ => break,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn exchange_raw(
        hid: &HidDevice,
        out_report_len: usize,
        target: u8,
        cmd: u8,
        param_len: u8,
        cmd_len: u8,
        payload: &[u8],
        timeout_ms: u64,
        attempts: usize,
    ) -> std::result::Result<Vec<u8>, String> {
        let req = build_bitmouse_request(target, cmd, param_len, cmd_len, payload);
        let mut send_buf = vec![0u8; out_report_len.max(BITMOUSE_REPORT_LEN)];
        send_buf[..BITMOUSE_REPORT_LEN].copy_from_slice(&req);

        let mut last_err = format!("Timed out waiting for Bitmouse V2 reply (cmd=0x{cmd:02x})");
        for _ in 0..attempts.max(1) {
            Self::drain_input(hid);
            hid.write(&send_buf)
                .map_err(|e| format!("HID write failed for Bitmouse V2 cmd 0x{cmd:02x}: {e}"))?;

            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let mut recv = [0u8; 65];
            while Instant::now() < deadline {
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .clamp(10, i32::MAX as u128) as i32;
                let n = hid
                    .read_timeout(&mut recv, rem)
                    .map_err(|e| format!("HID read failed for Bitmouse V2 cmd 0x{cmd:02x}: {e}"))?;
                if n == 0 {
                    break;
                }
                if let Some(decoded) = decode_bitmouse_reply(&recv[..n], cmd) {
                    return decoded.map_err(|status| {
                        format!(
                            "Bitmouse V2 device rejected cmd 0x{cmd:02x} (status 0x{status:02x})"
                        )
                    });
                }
            }
            last_err = format!(
                "Timed out waiting for Bitmouse V2 cmd 0x{cmd:02x} (move mouse to wake it)"
            );
        }
        Err(last_err)
    }

    /// Sends a mutating command once (never retried blindly to avoid double-applying on a shared dongle).
    fn write_cmd(&self, cmd: u8, param_len: u8, cmd_len: u8, payload: &[u8]) -> Result<()> {
        let _ = Self::exchange_raw(
            &self.hid,
            self.out_report_len,
            self.mouse_target(),
            cmd,
            param_len,
            cmd_len,
            payload,
            V2_TIMEOUT_MS,
            1,
        )
        .map_err(|msg| self.dev_err(msg))?;
        thread::sleep(Duration::from_millis(V2_WRITE_SETTLE_MS));
        Ok(())
    }

    fn read_config(&mut self) -> Result<BitmouseConfig> {
        let (p1, c1) = self.config_cmd_lengths;
        let alt = if (p1, c1) == (20, 18) {
            (19, 17)
        } else {
            (20, 18)
        };
        let target = self.mouse_target();
        if let Ok(payload) = Self::exchange_raw(
            &self.hid,
            self.out_report_len,
            target,
            V2_CMD_READ_CONFIG,
            p1,
            c1,
            &[],
            V2_TIMEOUT_MS,
            2,
        ) {
            if let Some(cfg) = decode_bitmouse_config(&payload) {
                return Ok(cfg);
            }
        }
        let payload = Self::exchange_raw(
            &self.hid,
            self.out_report_len,
            target,
            V2_CMD_READ_CONFIG,
            alt.0,
            alt.1,
            &[],
            V2_TIMEOUT_MS,
            2,
        )
        .map_err(|msg| self.dev_err(msg))?;
        self.config_cmd_lengths = alt;
        decode_bitmouse_config(&payload)
            .ok_or_else(|| self.dev_err("Short or malformed Bitmouse V2 configuration reply"))
    }

    fn read_memory(&self, start_addr: u16, total_len: usize) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(total_len);
        let target = self.mouse_target();
        while out.len() < total_len {
            let offset = start_addr + out.len() as u16;
            let count = (total_len - out.len()).min(usize::from(V2_DPI_BLOCK_CHUNK)) as u8;
            let addr_bytes = offset.to_le_bytes();
            let req = [addr_bytes[0], addr_bytes[1], count];

            let mut chunk_ok = None;
            for _ in 0..3 {
                let payload = Self::exchange_raw(
                    &self.hid,
                    self.out_report_len,
                    target,
                    V2_CMD_READ_MEMORY,
                    10,
                    13,
                    &req,
                    V2_TIMEOUT_MS,
                    1,
                )
                .map_err(|msg| self.dev_err(msg))?;
                if payload.len() >= V2_ADDR_DATA_OFFSET + usize::from(count)
                    && payload[0..2] == addr_bytes
                    && payload[2] >= count
                {
                    chunk_ok = Some(
                        payload[V2_ADDR_DATA_OFFSET..V2_ADDR_DATA_OFFSET + usize::from(count)]
                            .to_vec(),
                    );
                    break;
                }
            }
            let chunk = chunk_ok.ok_or_else(|| {
                self.dev_err(format!(
                    "Stale or short Bitmouse V2 memory reply at 0x{offset:04x}"
                ))
            })?;
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    fn read_dpi_block(&self) -> Result<BitmouseDpiBlock> {
        let raw = self.read_memory(
            V2_DPI_BLOCK_ADDR,
            V2_DPI_BLOCK_CHUNKS * usize::from(V2_DPI_BLOCK_CHUNK),
        )?;
        decode_bitmouse_dpi_block(&raw)
            .ok_or_else(|| self.dev_err("Failed to decode Bitmouse V2 DPI stage table"))
    }

    fn probe_cid_mid(
        hid: &HidDevice,
        out_report_len: usize,
        is_receiver: bool,
    ) -> Option<(u8, u32)> {
        if is_receiver {
            if let Ok(payload) = Self::exchange_raw(
                hid,
                out_report_len,
                BITMOUSE_TARGET_DEVICE,
                V2_CMD_GET_DONGLE_CID_MID,
                8,
                6,
                &[0],
                V2_PROBE_TIMEOUT_MS,
                1,
            ) {
                if let Some(pair) = decode_bitmouse_cid_mid(&payload) {
                    return Some(pair);
                }
            }
        }
        let target = if is_receiver {
            BITMOUSE_TARGET_MOUSE
        } else {
            BITMOUSE_TARGET_DEVICE
        };
        Self::exchange_raw(
            hid,
            out_report_len,
            target,
            V2_CMD_GET_CID_MID,
            8,
            6,
            &[0],
            V2_PROBE_TIMEOUT_MS,
            1,
        )
        .ok()
        .and_then(|payload| decode_bitmouse_cid_mid(&payload))
    }

    fn maybe_refresh_identity(&mut self) {
        if self.resolved_from_cid_mid {
            return;
        }
        if let Some((cid, mid)) =
            Self::probe_cid_mid(&self.hid, self.out_report_len, self.is_receiver)
        {
            if let Some(model) = lookup_bitmouse_by_cid_mid(cid, mid) {
                self.model = model;
                self.display_name = model.name.to_string();
                self.resolved_from_cid_mid = true;
            }
        }
    }

    fn effective_max_polling_hz(&self) -> u16 {
        self.model.max_polling_hz.min(self.link_max_polling_hz)
    }
}

impl MouseDevice for AtkBitmouseDevice {
    fn info(&self) -> DeviceInfo {
        let connection = if self.is_receiver {
            if self.is_nearlink {
                "Wireless NearLink (ATK Bitmouse V2)".to_string()
            } else {
                format!(
                    "Wireless 2.4 GHz ({}K ATK Bitmouse V2)",
                    (self.effective_max_polling_hz() / 1000).max(1)
                )
            }
        } else {
            "Wired USB (ATK Bitmouse V2)".to_string()
        };
        DeviceInfo {
            id: format!("atk_v2_{:04x}", self.pid),
            name: self.display_name.clone(),
            vendor: self.model.brand.to_string(),
            vid_pid: Some(self.vid_pid.clone()),
            connection,
            support_tier: SupportTier::ImplementedFromDocs,
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let (dpi_min, dpi_max, dpi_step) = self.model.sensor.bitmouse_dpi_bounds();
        DeviceCapabilities {
            dpi_min,
            dpi_max,
            dpi_step,
            supports_xy_dpi: self.model.supports_xy_dpi,
            polling_rates_hz: polling_rates_up_to(self.effective_max_polling_hz()),
            lod_options: self.model.lod_scale.options(),
            supports_debounce: true,
            debounce_min_ms: self.model.debounce_min_ms,
            debounce_max_ms: self.model.debounce_max_ms,
            supports_motion_sync: true,
            supports_angle_snapping: true,
            supports_ripple_control: true,
            supports_sleep_timeout: self.is_receiver,
            sleep_timeout_min_secs: if self.is_receiver { 30 } else { 0 },
            sleep_timeout_max_secs: if self.is_receiver { 1800 } else { 0 },
            dpi_stage_count: V2_DPI_STAGE_COUNT as u8,
            supports_dpi_lock: true,
            supports_glass_mode: false,
            supports_volatile_writes: false,
            flash_write_warning: Some(format!(
                "{} writes profile settings to onboard memory over ATK Bitmouse V2. Polled diffs unchanged fields and rate-limits writes.",
                self.display_name
            )),
        }
    }

    fn read_battery(&mut self) -> Option<BatteryStatus> {
        let target = self.mouse_target();
        let level = Self::exchange_raw(
            &self.hid,
            self.out_report_len,
            target,
            V2_CMD_GET_BATTERY,
            2,
            1,
            &[],
            V2_PROBE_TIMEOUT_MS,
            2,
        )
        .ok()?;
        let charge = Self::exchange_raw(
            &self.hid,
            self.out_report_len,
            target,
            V2_CMD_GET_CHARGING,
            2,
            1,
            &[],
            V2_PROBE_TIMEOUT_MS,
            2,
        )
        .unwrap_or_default();
        decode_bitmouse_battery(&level, &charge)
    }

    fn read_settings(&mut self) -> Result<MouseSettings> {
        self.maybe_refresh_identity();
        let config = self.read_config()?;
        let dpi_block = self.read_dpi_block()?;
        let enabled = dpi_block.enabled_stages();
        if enabled.is_empty() {
            return Err(self.dev_err("Mouse did not report any enabled DPI stages"));
        }
        let active_idx = usize::from(dpi_block.current_index).min(enabled.len() - 1);
        let active = enabled[active_idx];
        let lock_dpi_stages =
            (enabled.len() > 1).then(|| enabled.iter().all(|s| s.x == active.x && s.y == active.y));

        let lod = self
            .model
            .lod_scale
            .decode_level(config.offset_calibration.saturating_add(1));

        Ok(MouseSettings {
            dpi: Some(active.x),
            dpi_y: (active.y != active.x).then_some(active.y),
            polling_rate_hz: config.polling_rate_hz,
            lod,
            debounce_ms: Some(config.debounce_ms),
            motion_sync: Some(config.motion_sync),
            angle_snapping: Some(config.angle_snapping),
            ripple_control: Some(config.ripple_control),
            sleep_timeout_secs: (self.is_receiver && config.sleep_seconds > 0)
                .then_some(config.sleep_seconds),
            dpi_stage: Some((active_idx + 1) as u8),
            lock_dpi_stages,
            glass_mode: None,
        })
    }

    fn apply_settings(&mut self, settings: &MouseSettings, _mode: WriteMode) -> Result<()> {
        let current = self.read_settings()?;
        let dpi_block = self.read_dpi_block()?;
        let enabled = dpi_block.enabled_stages();
        if enabled.is_empty() {
            return Err(self.dev_err("Mouse did not report any enabled DPI stages"));
        }

        let current_stage_idx = usize::from(dpi_block.current_index).min(enabled.len() - 1);
        let target_stage_idx = settings
            .dpi_stage
            .map(|s| usize::from(s.saturating_sub(1)))
            .unwrap_or(current_stage_idx);
        if target_stage_idx >= enabled.len() {
            return Err(PolledError::UnsupportedSetting {
                device: self.display_name.clone(),
                detail: format!(
                    "DPI stage {} exceeds this mouse's {} active stages",
                    target_stage_idx + 1,
                    enabled.len()
                ),
            });
        }

        let lock_all = settings.lock_dpi_stages == Some(true);
        let stage_changed = target_stage_idx != current_stage_idx;
        let cur_x = enabled[target_stage_idx].x;
        let cur_y = enabled[target_stage_idx].y;
        let target_x = settings.dpi.unwrap_or(cur_x);
        let target_y = if self.model.supports_xy_dpi {
            settings.dpi_y.or(settings.dpi).unwrap_or(cur_y)
        } else {
            target_x
        };

        if settings.dpi.is_some() || settings.dpi_y.is_some() || stage_changed || lock_all {
            if !self.model.sensor.is_bitmouse_dpi_on_grid(target_x) {
                return Err(PolledError::UnsupportedSetting {
                    device: self.display_name.clone(),
                    detail: format!("DPI {target_x} is not on this sensor's supported step grid"),
                });
            }
            if !self.model.sensor.is_bitmouse_dpi_on_grid(target_y) {
                return Err(PolledError::UnsupportedSetting {
                    device: self.display_name.clone(),
                    detail: format!("Y DPI {target_y} is not on this sensor's supported step grid"),
                });
            }

            if lock_all {
                for (idx, st) in enabled.iter().enumerate() {
                    if idx == target_stage_idx {
                        continue;
                    }
                    if st.x != target_x || st.y != target_y {
                        let payload = encode_bitmouse_dpi_payload(
                            idx as u8, target_x, target_y, st.blue, st.green, st.red, false,
                        );
                        self.write_cmd(V2_CMD_SET_DPI, 12, 10, &payload)?;
                    }
                }
            }

            if target_x != cur_x || target_y != cur_y || stage_changed {
                let st = enabled[target_stage_idx];
                let payload = encode_bitmouse_dpi_payload(
                    target_stage_idx as u8,
                    target_x,
                    target_y,
                    st.blue,
                    st.green,
                    st.red,
                    true,
                );
                self.write_cmd(V2_CMD_SET_DPI, 12, 10, &payload)?;
            }
        }

        if let Some(target_hz) = settings.polling_rate_hz {
            if current.polling_rate_hz != Some(target_hz) {
                let code = encode_bitmouse_polling_rate(target_hz).ok_or_else(|| {
                    PolledError::UnsupportedSetting {
                        device: self.display_name.clone(),
                        detail: format!("Unsupported polling rate {target_hz} Hz"),
                    }
                })?;
                self.write_cmd(V2_CMD_SET_RATE, 3, 1, &[code])?;
            }
        }

        if let Some(target_lod) = settings.lod {
            if current.lod != Some(target_lod) {
                let level = self
                    .model
                    .lod_scale
                    .encode_level(target_lod)
                    .ok_or_else(|| PolledError::UnsupportedSetting {
                        device: self.display_name.clone(),
                        detail: format!("Unsupported lift-off distance {target_lod}"),
                    })?;
                self.write_cmd(V2_CMD_SET_LOD, 4, 2, &[0x00, level.saturating_sub(1)])?;
            }
        }

        if let Some(target_db) = settings.debounce_ms {
            if current.debounce_ms != Some(target_db) {
                self.write_cmd(V2_CMD_SET_DEBOUNCE, 3, 1, &[target_db])?;
            }
        }

        if let Some(target_ms) = settings.motion_sync {
            if current.motion_sync != Some(target_ms) {
                self.write_cmd(V2_CMD_SET_MOTION_SYNC, 3, 1, &[u8::from(target_ms)])?;
            }
        }

        if let Some(target_ang) = settings.angle_snapping {
            if current.angle_snapping != Some(target_ang) {
                self.write_cmd(V2_CMD_SET_ANGLE_SNAP, 3, 1, &[u8::from(target_ang)])?;
            }
        }

        if let Some(target_rip) = settings.ripple_control {
            if current.ripple_control != Some(target_rip) {
                self.write_cmd(V2_CMD_SET_RIPPLE, 3, 1, &[u8::from(target_rip)])?;
            }
        }

        if let Some(target_sleep) = settings.sleep_timeout_secs {
            if self.is_receiver && current.sleep_timeout_secs != Some(target_sleep) {
                self.write_cmd(V2_CMD_SET_SLEEP, 5, 2, &target_sleep.to_le_bytes())?;
            }
        }

        Ok(())
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// PART 2: ATK V1 / CompX-WE Protocol (0xFF02:0x0002, 17-byte Report ID 0x08)
// ═══════════════════════════════════════════════════════════════════════════

const PAW3395SE_INVALID_CODES: &[u8] = &[
    7, 13, 20, 26, 33, 40, 46, 53, 60, 66, 73, 80, 86, 93, 100, 106, 113, 120, 126, 133, 140, 146,
    153, 160, 166, 173, 180, 186, 193, 200, 206, 213, 220, 226, 233,
];

fn paw3395se_code_for_index(idx: usize) -> Option<u8> {
    let mut seen = 0usize;
    for code in 1u8..=235 {
        if PAW3395SE_INVALID_CODES.contains(&code) {
            continue;
        }
        if seen == idx {
            return Some(code);
        }
        seen += 1;
    }
    None
}

fn paw3395se_index_for_code(target: u8) -> Option<usize> {
    let mut seen = 0usize;
    for code in 1u8..=235 {
        if PAW3395SE_INVALID_CODES.contains(&code) {
            continue;
        }
        if code == target {
            return Some(seen);
        }
        seen += 1;
    }
    None
}

pub fn v1_checksum(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    ATK_V1_CHECKSUM_TOTAL.wrapping_sub(sum)
}

pub fn pack_v1_pair(val: u8) -> [u8; 2] {
    [val, ATK_V1_CHECKSUM_TOTAL.wrapping_sub(val)]
}

pub fn decode_v1_pair(val: u8, chk: u8) -> Option<u8> {
    (val.wrapping_add(chk) == ATK_V1_CHECKSUM_TOTAL).then_some(val)
}

pub fn build_v1_frame(cmd: u8, addr: u16, len: u8, data: &[u8]) -> [u8; ATK_V1_REPORT_LEN] {
    let mut pkt = [0u8; ATK_V1_REPORT_LEN];
    pkt[0] = ATK_REPORT_ID;
    pkt[1] = cmd;
    pkt[2] = 0x00;
    pkt[3] = (addr >> 8) as u8;
    pkt[4] = (addr & 0xFF) as u8;
    pkt[5] = len;
    let copy_len = data.len().min(10);
    pkt[6..6 + copy_len].copy_from_slice(&data[..copy_len]);
    pkt[16] = v1_checksum(&pkt[..16]);
    pkt
}

pub fn verify_v1_frame(pkt: &[u8]) -> bool {
    pkt.len() >= ATK_V1_REPORT_LEN && pkt[0] == ATK_REPORT_ID && v1_checksum(&pkt[..16]) == pkt[16]
}

pub fn decode_v1_polling_rate(code: u8) -> Option<u16> {
    match code {
        0x08 => Some(125),
        0x04 => Some(250),
        0x02 => Some(500),
        0x01 => Some(1000),
        0x10 => Some(2000),
        0x20 => Some(4000),
        0x40 => Some(8000),
        _ => None,
    }
}

pub fn encode_v1_polling_rate(hz: u16) -> Option<u8> {
    match hz {
        125 => Some(0x08),
        250 => Some(0x04),
        500 => Some(0x02),
        1000 => Some(0x01),
        2000 => Some(0x10),
        4000 => Some(0x20),
        8000 => Some(0x40),
        _ => None,
    }
}

fn encode_v1_axis_ultra(dpi: u16) -> Option<(u8, u8)> {
    let (mut val, doubled) = if dpi > 30_000 {
        if !dpi.is_multiple_of(100) {
            return None;
        }
        (dpi / 2, 1u8)
    } else {
        (dpi, 0u8)
    };
    if val <= 10_000 {
        if val < 10 || !val.is_multiple_of(10) {
            return None;
        }
        let code = (val / 10) - 1;
        Some((
            (code & 0xFF) as u8,
            (((code >> 8) << 2) as u8 | doubled) & 0x0F,
        ))
    } else {
        if !(val - 10_050).is_multiple_of(50) {
            return None;
        }
        val -= 10_050;
        let code = val / 50;
        Some((
            (code & 0xFF) as u8,
            ((((code >> 8) << 2) as u8) | 0x02 | doubled) & 0x0F,
        ))
    }
}

fn decode_v1_axis_ultra(byte: u8, nibble: u8) -> u16 {
    let code = (u16::from((nibble >> 2) & 0x03) << 8) | u16::from(byte);
    let base = if (nibble & 2) != 0 {
        10_050 + code * 50
    } else {
        (code + 1) * 10
    };
    if (nibble & 1) != 0 {
        base * 2
    } else {
        base
    }
}

fn encode_v1_axis_step50(dpi: u16) -> Option<(u8, u8)> {
    let doubled = dpi > 30_000;
    let step = if doubled { 100 } else { 50 };
    if dpi < 50 || !dpi.is_multiple_of(step) {
        return None;
    }
    let count = (dpi / step) - 1;
    let nibble = ((((count >> 8) & 0x03) << 2) as u8) | u8::from(doubled);
    Some(((count & 0xFF) as u8, nibble & 0x0F))
}

fn decode_v1_axis_step50(byte: u8, nibble: u8) -> u16 {
    let count = u16::from(byte) | (u16::from((nibble >> 2) & 0x03) << 8);
    let dpi = (count + 1) * 50;
    if (nibble & 1) != 0 {
        dpi * 2
    } else {
        dpi
    }
}

fn encode_v1_axis_paw3395se(dpi: u16) -> Option<(u8, u8)> {
    let doubled = dpi > 10_000;
    let base = if doubled {
        if !dpi.is_multiple_of(100) {
            return None;
        }
        dpi / 2
    } else {
        dpi
    };
    if !(50..=10_000).contains(&base) || !base.is_multiple_of(50) {
        return None;
    }
    let code = paw3395se_code_for_index(usize::from(base / 50 - 1))?;
    Some((code, if doubled { 2 } else { 0 }))
}

fn decode_v1_axis_paw3395se(byte: u8, nibble: u8) -> Option<u16> {
    if (nibble & !2) != 0 {
        return None;
    }
    let idx = paw3395se_index_for_code(byte)?;
    let base = ((idx + 1) * 50) as u16;
    if (nibble & 2) != 0 {
        (base > 5000).then_some(base * 2)
    } else {
        Some(base)
    }
}

fn encode_v1_axis_stepped(dpi: u16, min: u16, step: u16) -> Option<(u8, u8)> {
    if dpi < min || !(dpi - min).is_multiple_of(step) {
        return None;
    }
    let count = (dpi - min) / step;
    Some(((count & 0xFF) as u8, (((count >> 8) & 0x03) << 2) as u8))
}

fn decode_v1_axis_stepped(byte: u8, nibble: u8, min: u16, step: u16) -> u16 {
    let count = u16::from(byte) | (u16::from((nibble >> 2) & 0x03) << 8);
    min.saturating_add(count.saturating_mul(step))
}

/// Encodes one ATK V1 DPI stage (6 bytes at `0x1B00` for `PAW3955Master`, 4 bytes at `0x000C` otherwise).
pub fn encode_v1_dpi_stage(sensor: AtkSensor, x: u16, y: u16) -> Option<Vec<u8>> {
    let (min, max, _) = sensor.v1_dpi_bounds();
    if x < min || x > max || y < min || y > max {
        return None;
    }
    if sensor == AtkSensor::Paw3955Master {
        let bx = (x - 1).to_le_bytes();
        let by = (y - 1).to_le_bytes();
        let mut row = vec![bx[0], bx[1], by[0], by[1], 0x00];
        let chk = v1_checksum(&row);
        row.push(chk);
        return Some(row);
    }
    let (xb, xn, yb, yn) = match sensor {
        AtkSensor::Paw3950Ultra => {
            let (xb, xn) = encode_v1_axis_ultra(x)?;
            let (yb, yn) = encode_v1_axis_ultra(y)?;
            (xb, xn, yb, yn)
        }
        AtkSensor::Paw3395Se => {
            let (xb, xn) = encode_v1_axis_paw3395se(x)?;
            let (yb, yn) = encode_v1_axis_paw3395se(y)?;
            (xb, xn, yb, yn)
        }
        AtkSensor::Paw3315 | AtkSensor::Paw3311 => {
            let (xb, xn) = encode_v1_axis_stepped(x, min, 100)?;
            let (yb, yn) = encode_v1_axis_stepped(y, min, 100)?;
            (xb, xn, yb, yn)
        }
        _ => {
            let (xb, xn) = encode_v1_axis_step50(x)?;
            let (yb, yn) = encode_v1_axis_step50(y)?;
            (xb, xn, yb, yn)
        }
    };
    let mode = ((yn & 0x0F) << 4) | (xn & 0x0F);
    let chk = v1_checksum(&[xb, yb, mode]);
    Some(vec![xb, yb, mode, chk])
}

/// Decodes one ATK V1 DPI stage row (verifying the trailing `0x55` complement checksum).
pub fn decode_v1_dpi_stage(sensor: AtkSensor, bytes: &[u8]) -> Option<(u16, u16)> {
    if sensor == AtkSensor::Paw3955Master {
        if bytes.len() < 6
            || bytes[..6].iter().fold(0u8, |a, &b| a.wrapping_add(b)) != ATK_V1_CHECKSUM_TOTAL
            || (bytes[4] & !0x11) != 0
        {
            return None;
        }
        let mut x = u16::from_le_bytes([bytes[0], bytes[1]]).saturating_add(1);
        let mut y = u16::from_le_bytes([bytes[2], bytes[3]]).saturating_add(1);
        if (bytes[4] & 0x01) != 0 {
            x = x.saturating_mul(2);
        }
        if (bytes[4] & 0x10) != 0 {
            y = y.saturating_mul(2);
        }
        return Some((x, y));
    }
    if bytes.len() < 4
        || bytes[..4].iter().fold(0u8, |a, &b| a.wrapping_add(b)) != ATK_V1_CHECKSUM_TOTAL
    {
        return None;
    }
    let xn = bytes[2] & 0x0F;
    let yn = (bytes[2] >> 4) & 0x0F;
    match sensor {
        AtkSensor::Paw3950Ultra => Some((
            decode_v1_axis_ultra(bytes[0], xn),
            decode_v1_axis_ultra(bytes[1], yn),
        )),
        AtkSensor::Paw3395Se => Some((
            decode_v1_axis_paw3395se(bytes[0], xn)?,
            decode_v1_axis_paw3395se(bytes[1], yn)?,
        )),
        AtkSensor::Paw3315 | AtkSensor::Paw3311 => {
            let (min, _, _) = sensor.v1_dpi_bounds();
            Some((
                decode_v1_axis_stepped(bytes[0], xn, min, 100),
                decode_v1_axis_stepped(bytes[1], yn, min, 100),
            ))
        }
        _ => Some((
            decode_v1_axis_step50(bytes[0], xn),
            decode_v1_axis_step50(bytes[1], yn),
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtkV1ModelSpec {
    pub brand: &'static str,
    pub name: &'static str,
    pub sensor: AtkSensor,
    pub max_polling_hz: u16,
    pub debounce_min_ms: u8,
    pub debounce_max_ms: u8,
    pub lod_scale: AtkLodScale,
}

const fn v1_model(
    brand: &'static str,
    name: &'static str,
    sensor: AtkSensor,
    max_polling_hz: u16,
    debounce_min_ms: u8,
    debounce_max_ms: u8,
) -> AtkV1ModelSpec {
    AtkV1ModelSpec {
        brand,
        name,
        sensor,
        max_polling_hz,
        debounce_min_ms,
        debounce_max_ms,
        lod_scale: sensor.default_v1_lod_scale(),
    }
}

/// Resolves an ATK V1 (`0x373B` / `0xFF02`) mouse from its `CMD_CID_MID (0x10)` reply.
pub fn lookup_v1_by_cid_mid(cid: u8, mid: u8) -> Option<AtkV1ModelSpec> {
    Some(match (cid, mid) {
        (1, 3) => v1_model(
            "ATK",
            "ATK A9 Ultimate",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            20,
        ),
        (1, 8) => v1_model(
            "ATK",
            "ATK F1 Ultimate 2.0",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            20,
        ),
        (1, 37) => v1_model(
            "ATK",
            "ATK A9 Ultra Max 2.0 Tri-Mode",
            AtkSensor::Paw3950Ultra,
            8000,
            1,
            20,
        ),
        (1, 31) | (1, 52) => v1_model("ATK", "ATK A9 Mini+", AtkSensor::Paw3955Master, 8000, 0, 20),
        (1, 62) => v1_model(
            "ATK",
            "ATK F1 V3 Ultimate+",
            AtkSensor::Paw3955Step50,
            8000,
            0,
            20,
        ),
        (2, 11) | (2, 12) => v1_model("VXE", "VXE R1", AtkSensor::Paw3395, 8000, 0, 20),
        (2, 27) | (2, 28) => v1_model("VXE", "VXE R1 Pro Max", AtkSensor::Paw3395, 8000, 0, 20),
        (2, 29) => v1_model("VXE", "VXE R1 SE", AtkSensor::Paw3395Se, 1000, 0, 20),
        (2, 31) | (2, 32) => v1_model("VXE", "VXE R1 SE+", AtkSensor::Paw3395Se, 1000, 0, 20),
        (2, 36) => v1_model("ATK", "ATK F1 Pro", AtkSensor::Paw3950, 8000, 0, 20),
        (2, 37) => v1_model("ATK", "ATK F1 Pro Max", AtkSensor::Paw3950, 8000, 0, 20),
        (2, 38) => v1_model("ATK", "ATK X1 Pro", AtkSensor::Paw3950, 8000, 0, 20),
        (2, 39) => v1_model("ATK", "ATK X1 Pro Max", AtkSensor::Paw3950, 8000, 0, 20),
        (2, 40) => v1_model("ATK", "ATK Z1 Pro", AtkSensor::Paw3950, 8000, 0, 20),
        (2, 41) => v1_model("ATK", "ATK Z1 Pro Max", AtkSensor::Paw3950, 8000, 0, 20),
        (2, 42) => v1_model(
            "ATK",
            "ATK F1 Ultimate",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            20,
        ),
        (2, 43) => v1_model("ATK", "ATK X1 Ultra", AtkSensor::Paw3950Ultra, 8000, 0, 20),
        (2, 45) => v1_model("ATK", "ATK F1 Ultra", AtkSensor::Paw3950Ultra, 8000, 0, 20),
        (2, 46) => v1_model(
            "ATK",
            "ATK X1 Ultimate",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            20,
        ),
        (2, 47) => v1_model("ATK", "ATK MAD R Major", AtkSensor::Paw3950, 8000, 0, 20),
        (2, 49) => v1_model("ATK", "ATK MAD R", AtkSensor::Paw3395, 8000, 0, 20),
        (2, 50) => v1_model(
            "ATK",
            "ATK F1 Extreme",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            20,
        ),
        (2, 53) => v1_model("ATK", "ATK Z1 Ultra", AtkSensor::Paw3950Ultra, 8000, 0, 20),
        (2, 54) => v1_model("ATK", "ATK MAD R+", AtkSensor::Paw3395, 8000, 0, 20),
        (2, 55) => v1_model("ATK", "ATK MAD R Major+", AtkSensor::Paw3950, 8000, 0, 20),
        (2, 63) => v1_model("VXE", "VXE R1S+", AtkSensor::Paw3311, 1000, 0, 20),
        (2, 64) => v1_model("ATK", "ATK U2 Mini", AtkSensor::Paw3950, 8000, 0, 20),
        (2, 65) => v1_model(
            "ATK",
            "ATK U2 Ultimate",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            20,
        ),
        (2, 66) => v1_model("ATK", "ATK U2 Ultra", AtkSensor::Paw3950, 8000, 0, 20),
        (2, 67) => v1_model("VXE", "VXE R1 NK", AtkSensor::Paw3395Se, 1000, 0, 20),
        (2, 72) => v1_model("VXE", "VXE V3", AtkSensor::Paw3311, 1000, 0, 20),
        (2, 73) => v1_model("VXE", "VXE V3 Pro", AtkSensor::Paw3395Se, 1000, 0, 20),
        (2, 77) => v1_model("ATK", "ATK X1 SE NK", AtkSensor::Paw3395Se, 1000, 0, 20),
        (2, 83) => v1_model(
            "ATK",
            "ATK A9 Plus NearLink",
            AtkSensor::Paw3395,
            1000,
            0,
            20,
        ),
        (2, 85) => v1_model(
            "ATK",
            "ATK A9 Pro Max",
            AtkSensor::Paw3395Ultra,
            1000,
            0,
            20,
        ),
        (2, 87) => v1_model("ATK", "ATK A9 Ultra", AtkSensor::Paw3950Ultra, 8000, 0, 20),
        (2, 99) => v1_model("ATK", "ATK A9", AtkSensor::Paw3395Se, 1000, 0, 20),
        (2, 100) => v1_model(
            "ATK",
            "ATK U2 Pro Max",
            AtkSensor::Paw3395Ultra,
            8000,
            0,
            20,
        ),
        (2, 114) => v1_model("VXE", "VXE R1 Ultra", AtkSensor::Paw3395, 8000, 0, 20),
        (2, 115) => v1_model(
            "ATK",
            "ATK A9 NB Ultra",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            20,
        ),
        (2, 121) => v1_model("VXE", "VXE X3", AtkSensor::Paw3315, 1000, 0, 20),
        (2, 122) => v1_model("VXE", "VXE X3 Pro", AtkSensor::Paw3395Se, 1000, 0, 20),
        (2, 123) => v1_model("VXE", "VXE X3 Turbo", AtkSensor::Paw3395Se, 1000, 0, 20),
        (2, 125) => v1_model("VXE", "VXE R1 Pro", AtkSensor::Paw3950Ultra, 8000, 0, 20),
        (2, 126) => v1_model(
            "VXE",
            "VXE R1 Pro Max",
            AtkSensor::Paw3950Ultra,
            8000,
            0,
            20,
        ),
        (2, 127) => v1_model("VXE", "VXE R1", AtkSensor::Paw3950Ultra, 8000, 0, 20),
        (2, 133) => v1_model("ATK", "ATK MAD R+", AtkSensor::Paw3950Ultra, 8000, 0, 20),
        _ => return None,
    })
}

fn v1_receiver_ceiling(pid: u16, product_name: &str) -> Option<u16> {
    match pid {
        0x101B | 0x1031 | 0x1040 | 0x111A | 0x111B | 0x1159 | 0x115E | 0x11A7 | 0x11C8 | 0x11CD
        | 0x11CE | 0x11D8 | 0x11D9 | 0x11F4 | 0x11FD | 0x11FE | 0x1278 | 0x1279 | 0x127A
        | 0x127B | 0x12CC | 0x12E9 | 0x1303 => Some(8000),
        0x11A9 => Some(4000),
        0x101A | 0x104D | 0x1085 | 0x10C9 => Some(1000),
        _ => {
            let lower = product_name.to_ascii_lowercase();
            if lower.contains("dongle") || lower.contains("receiver") {
                if lower.contains("8k") {
                    Some(8000)
                } else if lower.contains("4k") {
                    Some(4000)
                } else {
                    Some(1000)
                }
            } else {
                None
            }
        }
    }
}

/// Hardware device speaking the ATK V1 (`0x373B`, `0xFF02:0x0002`, 17-byte Report `0x08`) protocol.
pub struct AtkV1Device {
    hid: HidDevice,
    pid: u16,
    vid_pid: String,
    is_receiver: bool,
    link_max_polling_hz: u16,
    model: AtkV1ModelSpec,
    display_name: String,
}

impl AtkV1Device {
    fn dev_err(&self, message: impl Into<String>) -> PolledError {
        PolledError::Device {
            device: self.display_name.clone(),
            message: message.into(),
        }
    }

    fn exchange_raw(
        hid: &HidDevice,
        cmd: u8,
        addr: u16,
        len: u8,
        data: &[u8],
    ) -> std::result::Result<[u8; ATK_V1_REPORT_LEN], String> {
        let pkt = build_v1_frame(cmd, addr, len, data);
        // Drain stale reports before sending.
        let mut scratch = [0u8; 64];
        for _ in 0..4 {
            match hid.read_timeout(&mut scratch, 2) {
                Ok(n) if n > 0 => continue,
                _ => break,
            }
        }
        hid.write(&pkt)
            .map_err(|e| format!("ATK V1 HID write failed for cmd 0x{cmd:02x}: {e}"))?;

        let mut buf = [0u8; 64];
        for _ in 0..V1_MAX_SKIPPED {
            let n = hid
                .read_timeout(&mut buf, V1_TIMEOUT_MS)
                .map_err(|e| format!("ATK V1 HID read failed for cmd 0x{cmd:02x}: {e}"))?;
            if n == 0 {
                return Err(format!(
                    "Timed out waiting for ATK V1 cmd 0x{cmd:02x} (move mouse to wake it)"
                ));
            }
            if !verify_v1_frame(&buf[..n]) {
                continue;
            }
            if buf[1] != cmd {
                continue;
            }
            if cmd == V1_CMD_READ_EEPROM && buf[3..6] != pkt[3..6] {
                continue;
            }
            let mut reply = [0u8; ATK_V1_REPORT_LEN];
            reply.copy_from_slice(&buf[..ATK_V1_REPORT_LEN]);
            return Ok(reply);
        }
        Err(format!("No matching ATK V1 reply for cmd 0x{cmd:02x}"))
    }

    fn mem_read(&self, addr: u16, len: u8) -> Result<Vec<u8>> {
        let n = len.min(10);
        let reply = Self::exchange_raw(&self.hid, V1_CMD_READ_EEPROM, addr, n, &[])
            .map_err(|msg| self.dev_err(msg))?;
        if reply[2] != 0 {
            return Err(self.dev_err(format!(
                "ATK V1 read at 0x{addr:04x} failed (status 0x{:02x})",
                reply[2]
            )));
        }
        Ok(reply[6..6 + usize::from(n)].to_vec())
    }

    fn mem_write(&self, addr: u16, data: &[u8]) -> Result<()> {
        if data.is_empty() || data.len() > 10 {
            return Err(self.dev_err(format!("Invalid ATK V1 write length {}", data.len())));
        }
        let pkt = build_v1_frame(V1_CMD_WRITE_EEPROM, addr, data.len() as u8, data);
        self.hid
            .write(&pkt)
            .map_err(|e| self.dev_err(format!("ATK V1 write failed at 0x{addr:04x}: {e}")))?;
        // Consume optional write echo and let EEPROM settle.
        let mut scratch = [0u8; 64];
        let _ = self
            .hid
            .read_timeout(&mut scratch, V1_WRITE_SETTLE_MS as i32);
        thread::sleep(Duration::from_millis(V1_WRITE_SETTLE_MS));
        Ok(())
    }

    fn stage_addr(&self, index: usize) -> (u16, u8) {
        if self.model.sensor == AtkSensor::Paw3955Master {
            (V1_ADDR_MASTER_DPI_BASE + (index as u16) * 6, 6)
        } else {
            (V1_ADDR_DPI_BASE + (index as u16) * 4, 4)
        }
    }

    fn effective_max_polling_hz(&self) -> u16 {
        self.model.max_polling_hz.min(self.link_max_polling_hz)
    }
}

impl MouseDevice for AtkV1Device {
    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            id: format!("atk_v1_{:04x}", self.pid),
            name: self.display_name.clone(),
            vendor: self.model.brand.to_string(),
            vid_pid: Some(self.vid_pid.clone()),
            connection: if self.is_receiver {
                format!(
                    "Wireless 2.4 GHz ({}K ATK V1)",
                    (self.effective_max_polling_hz() / 1000).max(1)
                )
            } else {
                "Wired USB (ATK V1)".to_string()
            },
            support_tier: SupportTier::ImplementedFromDocs,
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let (dpi_min, dpi_max, dpi_step) = self.model.sensor.v1_dpi_bounds();
        DeviceCapabilities {
            dpi_min,
            dpi_max,
            dpi_step,
            supports_xy_dpi: true,
            polling_rates_hz: polling_rates_up_to(self.effective_max_polling_hz()),
            lod_options: self.model.lod_scale.options(),
            supports_debounce: true,
            debounce_min_ms: self.model.debounce_min_ms,
            debounce_max_ms: self.model.debounce_max_ms,
            supports_motion_sync: true,
            supports_angle_snapping: true,
            supports_ripple_control: true,
            supports_sleep_timeout: self.is_receiver,
            sleep_timeout_min_secs: if self.is_receiver { 10 } else { 0 },
            sleep_timeout_max_secs: if self.is_receiver { 1800 } else { 0 },
            dpi_stage_count: 8,
            supports_dpi_lock: true,
            supports_glass_mode: false,
            supports_volatile_writes: false,
            flash_write_warning: Some(format!(
                "{} writes settings to onboard EEPROM over ATK V1. Polled diffs unchanged registers and rate-limits writes.",
                self.display_name
            )),
        }
    }

    fn read_battery(&mut self) -> Option<BatteryStatus> {
        let reply = Self::exchange_raw(&self.hid, V1_CMD_BATTERY, 0, 0, &[]).ok()?;
        if reply[2] != 0 {
            return None;
        }
        let percent = reply[6];
        if percent > 100 {
            return None;
        }
        let charging = reply[7] == 1;
        let mv = u16::from_be_bytes([reply[8], reply[9]]);
        Some(BatteryStatus {
            percent,
            charging,
            voltage_mv: (mv > 0).then_some(mv),
        })
    }

    fn read_settings(&mut self) -> Result<MouseSettings> {
        let sys = self.mem_read(V1_ADDR_SYSTEM, 6)?;
        let polling_rate_hz = decode_v1_pair(sys[0], sys[1]).and_then(decode_v1_polling_rate);
        let stage_count = decode_v1_pair(sys[2], sys[3])
            .map(|c| usize::from(c.clamp(1, 8)))
            .unwrap_or(4);
        let active_idx = decode_v1_pair(sys[4], sys[5])
            .map(|i| usize::from(i).min(stage_count - 1))
            .unwrap_or(0);

        let mut stages = Vec::with_capacity(stage_count);
        for idx in 0..stage_count {
            let (addr, len) = self.stage_addr(idx);
            let raw = self.mem_read(addr, len)?;
            let pair = decode_v1_dpi_stage(self.model.sensor, &raw).ok_or_else(|| {
                self.dev_err(format!("Failed to decode ATK V1 DPI stage {}", idx + 1))
            })?;
            stages.push(pair);
        }
        let (dpi_x, dpi_y) = stages[active_idx];
        let lock_dpi_stages =
            (stages.len() > 1).then(|| stages.iter().all(|&(sx, sy)| sx == dpi_x && sy == dpi_y));

        let lod = self
            .mem_read(V1_ADDR_LOD, 2)
            .ok()
            .and_then(|b| decode_v1_pair(b[0], b[1]))
            .and_then(|lvl| self.model.lod_scale.decode_level(lvl));

        let adv = self.mem_read(V1_ADDR_ADVANCED, 10).ok();
        let debounce_ms = adv.as_deref().and_then(|a| decode_v1_pair(a[0], a[1]));
        let motion_sync = adv
            .as_deref()
            .and_then(|a| decode_v1_pair(a[2], a[3]))
            .map(|v| v != 0);
        let sleep_timeout_secs = if self.is_receiver {
            adv.as_deref()
                .and_then(|a| decode_v1_pair(a[4], a[5]))
                .filter(|&u| u > 0)
                .map(|u| u16::from(u) * 10)
        } else {
            None
        };
        let angle_snapping = adv
            .as_deref()
            .and_then(|a| decode_v1_pair(a[6], a[7]))
            .map(|v| v != 0);
        let ripple_control = adv
            .as_deref()
            .and_then(|a| decode_v1_pair(a[8], a[9]))
            .map(|v| v != 0);

        Ok(MouseSettings {
            dpi: Some(dpi_x),
            dpi_y: (dpi_y != dpi_x).then_some(dpi_y),
            polling_rate_hz,
            lod,
            debounce_ms,
            motion_sync,
            angle_snapping,
            ripple_control,
            sleep_timeout_secs,
            dpi_stage: Some((active_idx + 1) as u8),
            lock_dpi_stages,
            glass_mode: None,
        })
    }

    fn apply_settings(&mut self, settings: &MouseSettings, _mode: WriteMode) -> Result<()> {
        let current = self.read_settings()?;
        let sys = self.mem_read(V1_ADDR_SYSTEM, 6)?;
        let stage_count = decode_v1_pair(sys[2], sys[3])
            .map(|c| usize::from(c.clamp(1, 8)))
            .unwrap_or(4);
        let current_stage_idx = decode_v1_pair(sys[4], sys[5])
            .map(|i| usize::from(i).min(stage_count - 1))
            .unwrap_or(0);
        let target_stage_idx = settings
            .dpi_stage
            .map(|s| usize::from(s.saturating_sub(1)))
            .unwrap_or(current_stage_idx);
        if target_stage_idx >= stage_count {
            return Err(PolledError::UnsupportedSetting {
                device: self.display_name.clone(),
                detail: format!(
                    "DPI stage {} exceeds configured stage count ({stage_count})",
                    target_stage_idx + 1
                ),
            });
        }

        if let Some(target_hz) = settings.polling_rate_hz {
            if current.polling_rate_hz != Some(target_hz) {
                let code = encode_v1_polling_rate(target_hz).ok_or_else(|| {
                    PolledError::UnsupportedSetting {
                        device: self.display_name.clone(),
                        detail: format!("Unsupported polling rate {target_hz} Hz"),
                    }
                })?;
                self.mem_write(V1_ADDR_SYSTEM, &pack_v1_pair(code))?;
            }
        }

        if target_stage_idx != current_stage_idx {
            self.mem_write(V1_ADDR_SYSTEM + 4, &pack_v1_pair(target_stage_idx as u8))?;
        }

        let lock_all = settings.lock_dpi_stages == Some(true);
        if settings.dpi.is_some() || settings.dpi_y.is_some() || lock_all {
            let cur_x = current.dpi.unwrap_or(800);
            let cur_y = current.dpi_y.unwrap_or(cur_x);
            let target_x = settings.dpi.unwrap_or(cur_x);
            let target_y = settings.dpi_y.or(settings.dpi).unwrap_or(cur_y);
            let encoded =
                encode_v1_dpi_stage(self.model.sensor, target_x, target_y).ok_or_else(|| {
                    PolledError::UnsupportedSetting {
                        device: self.display_name.clone(),
                        detail: format!(
                        "DPI ({target_x}, {target_y}) is not on this sensor's supported step grid"
                    ),
                    }
                })?;
            if lock_all {
                for idx in 0..stage_count {
                    let (addr, _) = self.stage_addr(idx);
                    self.mem_write(addr, &encoded)?;
                }
            } else if target_x != cur_x
                || target_y != cur_y
                || target_stage_idx != current_stage_idx
            {
                let (addr, _) = self.stage_addr(target_stage_idx);
                self.mem_write(addr, &encoded)?;
            }
        }

        if let Some(target_lod) = settings.lod {
            if current.lod != Some(target_lod) {
                let lvl = self
                    .model
                    .lod_scale
                    .encode_level(target_lod)
                    .ok_or_else(|| PolledError::UnsupportedSetting {
                        device: self.display_name.clone(),
                        detail: format!("Unsupported lift-off distance {target_lod}"),
                    })?;
                self.mem_write(V1_ADDR_LOD, &pack_v1_pair(lvl))?;
            }
        }

        // Read-modify-write the 10-byte advanced row (0x00A9) as one block, matching ATK HUB.
        let mut adv_dirty = false;
        let mut adv = self.mem_read(V1_ADDR_ADVANCED, 10)?;
        if let Some(target_db) = settings.debounce_ms {
            if current.debounce_ms != Some(target_db) {
                adv[0..2].copy_from_slice(&pack_v1_pair(target_db));
                adv_dirty = true;
            }
        }
        if let Some(target_ms) = settings.motion_sync {
            if current.motion_sync != Some(target_ms) {
                adv[2..4].copy_from_slice(&pack_v1_pair(u8::from(target_ms)));
                adv_dirty = true;
            }
        }
        if let Some(target_sleep) = settings.sleep_timeout_secs {
            if self.is_receiver && current.sleep_timeout_secs != Some(target_sleep) {
                let units = (target_sleep / 10).clamp(1, 180) as u8;
                adv[4..6].copy_from_slice(&pack_v1_pair(units));
                adv_dirty = true;
            }
        }
        if let Some(target_ang) = settings.angle_snapping {
            if current.angle_snapping != Some(target_ang) {
                adv[6..8].copy_from_slice(&pack_v1_pair(u8::from(target_ang)));
                adv_dirty = true;
            }
        }
        if let Some(target_rip) = settings.ripple_control {
            if current.ripple_control != Some(target_rip) {
                adv[8..10].copy_from_slice(&pack_v1_pair(u8::from(target_rip)));
                adv_dirty = true;
            }
        }
        if adv_dirty {
            self.mem_write(V1_ADDR_ADVANCED, &adv)?;
        }

        Ok(())
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// PART 3: Unified ATK / VXE Protocol Auto-Detector (VID 0x373B)
// ═══════════════════════════════════════════════════════════════════════════

/// Protocol-family auto-detector for ATK / VXE (`0x373B`) Bitmouse V2 (`0xFF05`) and V1 (`0xFF02`) mice.
pub struct AtkProtocolDriver;

impl DeviceDriver for AtkProtocolDriver {
    fn driver_name(&self) -> &'static str {
        "ATK / VXE (Bitmouse V2 0xFF05 & V1 0xFF02)"
    }

    fn detect(&self, api: &HidApi) -> Result<Vec<Box<dyn MouseDevice>>> {
        let mut found: Vec<Box<dyn MouseDevice>> = Vec::new();
        let mut claimed: HashSet<(u16, String)> = HashSet::new();

        for dev in api.device_list() {
            if dev.vendor_id() != ATK_VID {
                continue;
            }
            let pid = dev.product_id();
            let serial = dev.serial_number().unwrap_or_default().to_string();
            let dedup_key = (pid, serial);
            if claimed.contains(&dedup_key) {
                continue;
            }

            let up = dev.usage_page();
            let usage = dev.usage();
            let product_str = dev.product_string().unwrap_or_default().trim().to_string();

            // 1. ATK Bitmouse V2: usage_page 0xFF05, usage 0x0001, Report ID 0x08 (64B)
            if up == BITMOUSE_USAGE_PAGE && usage == BITMOUSE_USAGE {
                let Ok(hid) = dev.open_device(api) else {
                    continue;
                };
                let mut desc_buf = [0u8; 4096];
                let summary = hid
                    .get_report_descriptor(&mut desc_buf)
                    .ok()
                    .map(|len| parse_hid_report_descriptor(&desc_buf[..len]));
                let out_len = summary
                    .as_ref()
                    .and_then(|s| s.output_reports.get(&ATK_REPORT_ID).copied())
                    .unwrap_or(0);
                let in_len = summary
                    .as_ref()
                    .and_then(|s| s.input_reports.get(&ATK_REPORT_ID).copied())
                    .unwrap_or(0);
                if !(64..=65).contains(&out_len) || !(64..=65).contains(&in_len) {
                    continue;
                }

                let pid_spec = lookup_bitmouse_by_pid(pid);
                let lower_name = product_str.to_ascii_lowercase();
                let is_receiver = pid_spec.map(|s| s.receiver).unwrap_or_else(|| {
                    lower_name.contains("dongle") || lower_name.contains("receiver")
                });
                let is_nearlink = pid_spec.map(|s| s.nearlink).unwrap_or_else(|| {
                    lower_name.contains("nearlink") || lower_name.contains(" nk")
                });
                let link_max_polling_hz = pid_spec.map(|s| s.max_polling_hz).unwrap_or_else(|| {
                    if lower_name.contains("8k") {
                        8000
                    } else if lower_name.contains("4k") {
                        4000
                    } else {
                        1000
                    }
                });

                // Read-only Bitmouse V2 verification probe.
                let cid_mid = AtkBitmouseDevice::probe_cid_mid(&hid, out_len, is_receiver);
                let mut config_cmd_lengths = (20u8, 18u8);
                let mouse_target = if is_receiver {
                    BITMOUSE_TARGET_MOUSE
                } else {
                    BITMOUSE_TARGET_DEVICE
                };

                let mut protocol_alive = cid_mid.is_some();
                if !protocol_alive && is_receiver {
                    // Dongle answers on target 0 even while the paired mouse is asleep.
                    protocol_alive = AtkBitmouseDevice::exchange_raw(
                        &hid,
                        out_len,
                        BITMOUSE_TARGET_DEVICE,
                        V2_CMD_GET_ONLINE,
                        3,
                        1,
                        &[],
                        V2_PROBE_TIMEOUT_MS,
                        1,
                    )
                    .is_ok()
                        || AtkBitmouseDevice::exchange_raw(
                            &hid,
                            out_len,
                            BITMOUSE_TARGET_DEVICE,
                            V2_CMD_GET_DONGLE_VERSION,
                            5,
                            3,
                            &[],
                            V2_PROBE_TIMEOUT_MS,
                            1,
                        )
                        .is_ok();
                }
                if !protocol_alive {
                    if AtkBitmouseDevice::exchange_raw(
                        &hid,
                        out_len,
                        mouse_target,
                        V2_CMD_READ_CONFIG,
                        20,
                        18,
                        &[],
                        V2_PROBE_TIMEOUT_MS,
                        1,
                    )
                    .is_ok()
                    {
                        protocol_alive = true;
                        config_cmd_lengths = (20, 18);
                    } else if AtkBitmouseDevice::exchange_raw(
                        &hid,
                        out_len,
                        mouse_target,
                        V2_CMD_READ_CONFIG,
                        19,
                        17,
                        &[],
                        V2_PROBE_TIMEOUT_MS,
                        1,
                    )
                    .is_ok()
                    {
                        protocol_alive = true;
                        config_cmd_lengths = (19, 17);
                    } else if AtkBitmouseDevice::exchange_raw(
                        &hid,
                        out_len,
                        mouse_target,
                        V2_CMD_GET_FIRMWARE,
                        5,
                        3,
                        &[],
                        V2_PROBE_TIMEOUT_MS,
                        1,
                    )
                    .is_ok()
                    {
                        protocol_alive = true;
                    }
                }
                if !protocol_alive {
                    continue;
                }

                let (model, display_name, resolved_from_cid_mid) = if let Some((cid, mid)) = cid_mid
                {
                    if let Some(m) = lookup_bitmouse_by_cid_mid(cid, mid) {
                        (m, m.name.to_string(), true)
                    } else if let Some(ps) = pid_spec {
                        (
                            BitmouseModelSpec {
                                brand: ps.brand,
                                name: ps.name,
                                sensor: ps.sensor,
                                max_polling_hz: ps.max_polling_hz,
                                debounce_min_ms: ps.debounce_min_ms,
                                debounce_max_ms: ps.debounce_max_ms,
                                lod_scale: ps.lod_scale,
                                supports_xy_dpi: ps.supports_xy_dpi,
                            },
                            ps.name.to_string(),
                            false,
                        )
                    } else {
                        let fallback = if product_str.is_empty() {
                            "ATK Bitmouse Mouse".to_string()
                        } else {
                            product_str.clone()
                        };
                        (
                            bm_model(
                                if lower_name.contains("vxe") {
                                    "VXE"
                                } else {
                                    "ATK"
                                },
                                "ATK Bitmouse Mouse",
                                AtkSensor::Paw3950Ultra,
                                link_max_polling_hz,
                                1,
                                15,
                                true,
                            ),
                            fallback,
                            false,
                        )
                    }
                } else if let Some(ps) = pid_spec {
                    (
                        BitmouseModelSpec {
                            brand: ps.brand,
                            name: ps.name,
                            sensor: ps.sensor,
                            max_polling_hz: ps.max_polling_hz,
                            debounce_min_ms: ps.debounce_min_ms,
                            debounce_max_ms: ps.debounce_max_ms,
                            lod_scale: ps.lod_scale,
                            supports_xy_dpi: ps.supports_xy_dpi,
                        },
                        ps.name.to_string(),
                        false,
                    )
                } else {
                    let fallback = if product_str.is_empty() {
                        "ATK Bitmouse Mouse".to_string()
                    } else {
                        product_str.clone()
                    };
                    (
                        bm_model(
                            if lower_name.contains("vxe") {
                                "VXE"
                            } else {
                                "ATK"
                            },
                            "ATK Bitmouse Mouse",
                            AtkSensor::Paw3395,
                            link_max_polling_hz,
                            1,
                            15,
                            true,
                        ),
                        fallback,
                        false,
                    )
                };

                claimed.insert(dedup_key);
                found.push(Box::new(AtkBitmouseDevice {
                    hid,
                    pid,
                    vid_pid: format!("{ATK_VID:04x}:{pid:04x}"),
                    out_report_len: out_len,
                    is_receiver,
                    is_nearlink,
                    link_max_polling_hz,
                    model,
                    display_name,
                    resolved_from_cid_mid,
                    config_cmd_lengths,
                }));
                continue;
            }

            // 2. ATK V1 / CompX-WE: usage_page 0xFF02, usage 0x0002, Report ID 0x08 (17B)
            if up == ATK_V1_USAGE_PAGE && usage == ATK_V1_USAGE {
                let Ok(hid) = dev.open_device(api) else {
                    continue;
                };
                let mut desc_buf = [0u8; 4096];
                let summary = hid
                    .get_report_descriptor(&mut desc_buf)
                    .ok()
                    .map(|len| parse_hid_report_descriptor(&desc_buf[..len]));
                let is_17b = summary.as_ref().is_some_and(|s| {
                    s.input_reports.get(&ATK_REPORT_ID).copied() == Some(ATK_V1_REPORT_LEN)
                        && s.output_reports.get(&ATK_REPORT_ID).copied() == Some(ATK_V1_REPORT_LEN)
                });
                if !is_17b {
                    continue;
                }

                // Read-only CID/MID identification probe.
                let cid_mid = AtkV1Device::exchange_raw(&hid, V1_CMD_CID_MID, 0, 0, &[])
                    .ok()
                    .filter(|r| r[2] == 0 && r[5] >= 2)
                    .map(|r| (r[6], r[7]));
                if cid_mid.is_none()
                    && AtkV1Device::exchange_raw(&hid, V1_CMD_READ_EEPROM, V1_ADDR_SYSTEM, 6, &[])
                        .is_err()
                {
                    continue;
                }

                let rx_ceiling = v1_receiver_ceiling(pid, &product_str);
                let is_receiver = rx_ceiling.is_some();
                let link_max_polling_hz = rx_ceiling.unwrap_or(1000);
                let (model, display_name) = if let Some((cid, mid)) = cid_mid {
                    if let Some(m) = lookup_v1_by_cid_mid(cid, mid) {
                        (m, m.name.to_string())
                    } else {
                        let fallback = if product_str.is_empty() {
                            format!("ATK Mouse (cid={cid}, mid={mid})")
                        } else {
                            product_str.clone()
                        };
                        (
                            v1_model(
                                if product_str.to_ascii_lowercase().contains("vxe") {
                                    "VXE"
                                } else {
                                    "ATK"
                                },
                                "ATK Mouse",
                                AtkSensor::Paw3395,
                                link_max_polling_hz,
                                0,
                                20,
                            ),
                            fallback,
                        )
                    }
                } else {
                    let fallback = if product_str.is_empty() {
                        "ATK Mouse".to_string()
                    } else {
                        product_str.clone()
                    };
                    (
                        v1_model(
                            if product_str.to_ascii_lowercase().contains("vxe") {
                                "VXE"
                            } else {
                                "ATK"
                            },
                            "ATK Mouse",
                            AtkSensor::Paw3395,
                            link_max_polling_hz,
                            0,
                            20,
                        ),
                        fallback,
                    )
                };

                claimed.insert(dedup_key);
                found.push(Box::new(AtkV1Device {
                    hid,
                    pid,
                    vid_pid: format!("{ATK_VID:04x}:{pid:04x}"),
                    is_receiver,
                    link_max_polling_hz,
                    model,
                    display_name,
                }));
            }
        }

        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmouse_v2_request_checksum_and_reply_decoding() {
        // Request: read config (target=1 mouse behind dongle, cmd=0x09, paramLen=20, cmdLen=18).
        let req = build_bitmouse_request(BITMOUSE_TARGET_MOUSE, V2_CMD_READ_CONFIG, 20, 18, &[]);
        assert_eq!(req.len(), BITMOUSE_REPORT_LEN);
        assert_eq!(req[0], ATK_REPORT_ID);
        assert_eq!(req[2], BITMOUSE_MARKER);
        assert_eq!(req[3], 20);
        assert_eq!(req[5], BITMOUSE_TARGET_MOUSE);
        assert_eq!(req[6], V2_CMD_READ_CONFIG);
        assert_eq!(req[7], 18);
        let expected_sum = 0x72u8
            .wrapping_add(20)
            .wrapping_add(BITMOUSE_TARGET_MOUSE)
            .wrapping_add(V2_CMD_READ_CONFIG)
            .wrapping_add(18);
        assert_eq!(req[1], expected_sum);

        // Unsolicited 0x73 event is ignored.
        let mut evt = [0u8; 64];
        evt[0] = ATK_REPORT_ID;
        evt[1] = BITMOUSE_MARKER;
        evt[2] = BITMOUSE_EVENT_STATUS;
        evt[5] = V2_CMD_READ_CONFIG;
        assert!(decode_bitmouse_reply(&evt, V2_CMD_READ_CONFIG).is_none());

        // Error status 0xFF returns Some(Err(0xFF)).
        let mut err_pkt = [0u8; 64];
        err_pkt[0] = ATK_REPORT_ID;
        err_pkt[1] = BITMOUSE_MARKER;
        err_pkt[2] = BITMOUSE_ERROR_STATUS;
        err_pkt[5] = V2_CMD_READ_CONFIG;
        assert_eq!(
            decode_bitmouse_reply(&err_pkt, V2_CMD_READ_CONFIG),
            Some(Err(BITMOUSE_ERROR_STATUS))
        );

        // Valid config reply trims leftover tail bytes past declared length.
        let mut reply = [0xAAu8; 64];
        reply[0] = ATK_REPORT_ID;
        reply[1] = BITMOUSE_MARKER;
        reply[2] = 0x00;
        reply[3] = 0x3A;
        reply[4] = BITMOUSE_TARGET_MOUSE;
        reply[5] = V2_CMD_READ_CONFIG;
        reply[6] = 18;
        let cfg_bytes: [u8; 18] = [
            0,    // profile 0
            1,    // config version
            4,    // 8000 Hz
            0,    // reserved
            0,    // silentHeight
            0,    // offsetCalibration=0 -> level 1 (0.7 mm)
            1,    // motionSync=on
            0,    // angleSnapping=off
            1,    // rippleControl=on
            0x2C, // sleep 300s LE lo
            0x01, // sleep 300s LE hi
            2,    // debounce 2 ms
            0, 0, 0, 0, 0, 0,
        ];
        reply[7..25].copy_from_slice(&cfg_bytes);
        let payload = decode_bitmouse_reply(&reply, V2_CMD_READ_CONFIG)
            .unwrap()
            .unwrap();
        assert_eq!(payload.len(), 18);
        let cfg = decode_bitmouse_config(&payload).unwrap();
        assert_eq!(cfg.polling_rate_hz, Some(8000));
        assert_eq!(cfg.offset_calibration, 0);
        assert_eq!(
            AtkLodScale::SliderFine.decode_level(cfg.offset_calibration + 1),
            Some(LiftOffDistance::Mm07)
        );
        assert!(cfg.motion_sync);
        assert!(!cfg.angle_snapping);
        assert!(cfg.ripple_control);
        assert_eq!(cfg.sleep_seconds, 300);
        assert_eq!(cfg.debounce_ms, 2);
    }

    #[test]
    fn bitmouse_v2_dpi_block_and_write_payload() {
        let mut raw = vec![0u8; 70];
        raw[0] = 1; // active stage index 1 (stage 2)
        raw[1] = 8; // table capacity 8, only 3 populated
                    // Stage 0: 400x400, BGR=(0xFF, 0x00, 0x00)
        raw[2..10].copy_from_slice(&[0x90, 0x01, 0x90, 0x01, 0xFF, 0x00, 0x00, 0x00]);
        // Stage 1: 800x1600, BGR=(0x00, 0xFF, 0x00)
        raw[10..18].copy_from_slice(&[0x20, 0x03, 0x40, 0x06, 0x00, 0xFF, 0x00, 0x00]);
        // Stage 2: 3200x3200, BGR=(0x00, 0x00, 0xFF)
        raw[18..26].copy_from_slice(&[0x80, 0x0C, 0x80, 0x0C, 0x00, 0x00, 0xFF, 0x00]);
        // Stage 3: 0 DPI (unused tail with stale color)
        raw[26..34].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x11, 0x22, 0x33, 0x00]);

        let block = decode_bitmouse_dpi_block(&raw).unwrap();
        let enabled = block.enabled_stages();
        assert_eq!(enabled.len(), 3);
        assert_eq!(block.current_index, 1);
        assert_eq!((enabled[1].x, enabled[1].y), (800, 1600));
        assert_eq!(
            (enabled[1].blue, enabled[1].green, enabled[1].red),
            (0, 255, 0)
        );

        let payload = encode_bitmouse_dpi_payload(1, 1600, 1600, 0x10, 0x20, 0x30, true);
        assert_eq!(
            payload,
            [1, 0x40, 0x06, 0x40, 0x06, 0x10, 0x20, 0x30, 0x00, 1]
        );
    }

    #[test]
    fn resolves_phantom_ultimate_373b_12f5_and_paw3955_grid() {
        let rx = lookup_bitmouse_by_pid(0x12F5).expect("373b:12f5 must be cataloged");
        assert_eq!(rx.brand, "ATK");
        assert_eq!(rx.name, "ATK Phantom Ultimate");
        assert!(rx.receiver);
        assert_eq!(rx.max_polling_hz, 8000);
        assert_eq!(rx.sensor, AtkSensor::Paw3955Master);
        assert_eq!(rx.lod_scale, AtkLodScale::SliderFine);

        let wired = lookup_bitmouse_by_pid(0x137E).expect("373b:137e wired Phantom Ultimate");
        assert!(!wired.receiver);
        assert_eq!(wired.name, "ATK Phantom Ultimate");

        let cid_mid = decode_bitmouse_cid_mid(&[0, 1, 36, 0, 0, 0]).unwrap();
        assert_eq!(cid_mid, (1, 36));
        let model = lookup_bitmouse_by_cid_mid(cid_mid.0, cid_mid.1).unwrap();
        assert_eq!(model.name, "ATK Phantom Ultimate");
        assert_eq!(model.sensor, AtkSensor::Paw3955Master);

        // PAW3955Master multi-segment grid: 10..10000 step 10, 10000..40000 step 50, 40000..50000 step 100.
        assert!(AtkSensor::Paw3955Master.is_bitmouse_dpi_on_grid(800));
        assert!(AtkSensor::Paw3955Master.is_bitmouse_dpi_on_grid(810));
        assert!(!AtkSensor::Paw3955Master.is_bitmouse_dpi_on_grid(815));
        assert!(AtkSensor::Paw3955Master.is_bitmouse_dpi_on_grid(10_000));
        assert!(AtkSensor::Paw3955Master.is_bitmouse_dpi_on_grid(10_050));
        assert!(!AtkSensor::Paw3955Master.is_bitmouse_dpi_on_grid(10_010));
        assert!(AtkSensor::Paw3955Master.is_bitmouse_dpi_on_grid(40_100));
        assert!(!AtkSensor::Paw3955Master.is_bitmouse_dpi_on_grid(40_050));
        assert!(AtkSensor::Paw3955Master.is_bitmouse_dpi_on_grid(50_000));
    }

    #[test]
    fn bitmouse_battery_and_polling_round_trip() {
        for hz in [125u16, 250, 500, 1000, 2000, 4000, 8000] {
            let code = encode_bitmouse_polling_rate(hz).unwrap();
            assert_eq!(decode_bitmouse_polling_rate(code), Some(hz));
        }
        // R1 NK real capture from atk-control: 52 c6 0f = 82%, 4038 mV, charging=0x3B
        let bat = decode_bitmouse_battery(&[0x52, 0xC6, 0x0F], &[0x3B]).unwrap();
        assert_eq!(bat.percent, 82);
        assert!(bat.charging);
        assert_eq!(bat.voltage_mv, Some(4038));
    }

    #[test]
    fn atk_v1_codecs_round_trip_all_sensor_families() {
        // PAW3950Ultra (A9 Ultimate)
        for dpi in [400u16, 800, 810, 1600, 3200, 10_050, 32_000, 42_000] {
            let raw = encode_v1_dpi_stage(AtkSensor::Paw3950Ultra, dpi, dpi).unwrap();
            assert_eq!(raw.len(), 4);
            assert_eq!(
                decode_v1_dpi_stage(AtkSensor::Paw3950Ultra, &raw),
                Some((dpi, dpi))
            );
        }
        // Verified A9 Ultimate factory ladder bytes: 400 -> 0x27, 800 -> 0x4F, 1600 -> 0x9F
        let stage_800 = encode_v1_dpi_stage(AtkSensor::Paw3950Ultra, 800, 800).unwrap();
        assert_eq!(stage_800[0], 0x4F);
        assert_eq!(stage_800[1], 0x4F);

        // PAW3950 / PAW3395 step50
        for dpi in [400u16, 800, 1600, 3200, 26_000, 36_000] {
            let raw = encode_v1_dpi_stage(AtkSensor::Paw3950, dpi, dpi).unwrap();
            assert_eq!(
                decode_v1_dpi_stage(AtkSensor::Paw3950, &raw),
                Some((dpi, dpi))
            );
        }

        // PAW3395SE lookup table
        for dpi in [400u16, 800, 1600, 3200, 10_000, 18_000] {
            let raw = encode_v1_dpi_stage(AtkSensor::Paw3395Se, dpi, dpi).unwrap();
            assert_eq!(
                decode_v1_dpi_stage(AtkSensor::Paw3395Se, &raw),
                Some((dpi, dpi))
            );
        }

        // PAW3955Master 6-byte stage (A9 Mini+ at 0x1B00)
        let master = encode_v1_dpi_stage(AtkSensor::Paw3955Master, 1600, 2400).unwrap();
        assert_eq!(master.len(), 6);
        assert_eq!(
            decode_v1_dpi_stage(AtkSensor::Paw3955Master, &master),
            Some((1600, 2400))
        );

        // Stepped PAW3311 / PAW3315
        let stepped = encode_v1_dpi_stage(AtkSensor::Paw3311, 1200, 1200).unwrap();
        assert_eq!(
            decode_v1_dpi_stage(AtkSensor::Paw3311, &stepped),
            Some((1200, 1200))
        );

        // V1 frame checksum verification
        let frame = build_v1_frame(V1_CMD_READ_EEPROM, V1_ADDR_SYSTEM, 6, &[]);
        assert!(verify_v1_frame(&frame));
    }
}
