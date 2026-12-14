# NEXRAD Level II Binary Format Reference

This document describes the binary layout of every data structure in the NEXRAD
Level II chunk stream, as empirically confirmed against KDOX sample data using the
inspection utilities in `utility/nexrad-inspect/`. Values marked **confirmed** were
directly read from the binary and cross-validated with the Python decoder. All byte
offsets are zero-indexed. Multi-byte integers are big-endian unless noted.

Reference ICD documents (available from the ROC at
`https://www.roc.noaa.gov/wsr88d/BuildInfo/Files.aspx`):
- **ICD 2620002** — RDA/RPG Interface Control (message types, Message 31 layout)
- **ICD 2620010** — Archive II Level II File Format (volume header, chunk structure)

---

## 1. Chunk File Detection

Three chunk types are encountered in the real-time stream from the
`unidata-nexrad-level2-chunks` S3 bucket. They are identified by the first 8 bytes
of the raw file before any decompression.

| Chunk type      | Suffix | Detection rule                                    |
|-----------------|--------|---------------------------------------------------|
| Start chunk     | `-S`   | `bytes[0..4] == b"AR2V"` OR `bytes[28..32] == b"BZh9"` |
| Intermediate    | `-I`   | `bytes[4..8] == b"BZh9"` (unsigned length prefix) |
| End chunk       | `-E`   | `bytes[4..8] == b"BZh9"` AND `i32::from_be_bytes(bytes[0..4]) < 0` |

The `-E` detection must be tested before `-I` since both have `BZh9` at offset 4.
Read the first 4 bytes as a signed `i32`; a negative value indicates end-of-volume.

---

## 2. Chunk File Outer Envelopes

### 2.1 Start Chunk (`-S`)

Contains volume-level metadata: VCP definition (Message 5), RDA status (Message 2),
performance data (Message 3), clutter filter map (Message 15), and adaptation data
(Message 18). Contains **no radial data** (no Message 31).

```
[24 bytes]          Volume Header (see Section 3)
[4 bytes]           u32 BE — compressed block length
[N bytes]           BZ2-compressed message stream
[4 bytes]           u32 BE — next block length (if any)
[N bytes]           BZ2-compressed message stream
  ...
[4 bytes]           0xFFFFFFFF — sentinel, end of compressed records
```

After decompression, each block yields a flat NEXRAD message stream (no header to
skip; the volume header precedes the first block and is not repeated).

### 2.2 Intermediate Chunk (`-I`)

Contains 120 Message 31 radials covering approximately 60° of azimuthal sweep.

```
[4 bytes]           u32 BE — compressed block length
[N bytes]           BZ2-compressed message stream
[4 bytes]           u32 BE — next block length (if any; may reach EOF without sentinel)
  ...
```

There is **no volume header**. The decompressed output begins immediately with the
first CTM header. The stream should be treated as starting at byte 0.

### 2.3 End Chunk (`-E`)

Contains the final 120 Message 31 radials of the volume. Always a single BZ2 block.

```
[4 bytes]           i32 BE (negative) — abs(value) = compressed block length
[N bytes]           BZ2-compressed message stream
```

The negative sign signals end-of-volume to consumers. `abs(length)` is the byte
count of the BZ2 data. As with `-I`, the decompressed output begins at byte 0
with the first CTM header.

---

## 3. Volume Header (24 bytes)

Present at byte 0 of the raw `-S` file and within the decompressed `-S` stream. Not
present in `-I` or `-E` decompressed output. **Confirmed from KDOX sample.**

| Offset | Size | Type          | Field              | Example (KDOX)    |
|--------|------|---------------|--------------------|-------------------|
| 0      | 9    | ASCII         | `file_type`        | `"AR2V0006."`     |
| 9      | 3    | ASCII         | `extension`        | `"145"`           |
| 12     | 4    | `u32`         | `julian_date`      | `20634`           |
| 16     | 4    | `u32`         | `time_ms`          | `64860005`        |
| 20     | 4    | ASCII         | `icao`             | `"KDOX"`          |

`julian_date`: days since 1970-01-01, where day 1 = 1970-01-01. Converts to a
`chrono::NaiveDate` as `NaiveDate::from_ymd(1970,1,1) + Duration::days(julian_date - 1)`.

`time_ms`: milliseconds since midnight UTC.

---

## 4. Decompressed Message Stream

After decompression and volume-header handling, the message stream is a flat
sequence of NEXRAD message records. **Consumers should strip the 24-byte volume
header before passing the stream to the decoder.**

Each record:
```
[12 bytes]          CTM Header (opaque legacy framing, not parsed)
[16 bytes]          Message Header (see Section 5)
[variable]          Message body (see Section 6 for type 31)
```

Advancing through the stream:
- **Message 31 (variable length):** advance by `12 + (size_hw × 2)`, rounded up to
  the next 4-byte boundary.
- **All other message types (fixed legacy size):** advance by **2432 bytes**.

When `size_hw == 0`, the record is padding; advance by 2432 bytes and continue.

### 4.1 Uncompressed archive volume files

Assembled volume files from the archive bucket (for example
`KABR20260626_000248_V06`) start with `AR2V` at offset 0 and the same 24-byte volume
header (Section 3), followed by a flat stream of NEXRAD messages: fixed 2432-byte records
except Message 31, which is variable length, as above. Besides Message 31 radials they
carry type 32 messages that wrap BZ2-compressed sub-blocks internally. The archive path is
not wired into the application in v1.0 (archive playback, Stage 6a D2–D4, is not built);
the chunk stream is the only live source (ADR-0011).

---

## 5. Message Header (16 bytes, at record offset 12)

| Offset | Size | Type  | Field           | Notes                                    |
|--------|------|-------|-----------------|------------------------------------------|
| 0      | 2    | `u16` | `size_hw`       | Message size in halfwords (2-byte units) |
| 2      | 1    | `u8`  | `rda_channel`   | RDA channel identifier                   |
| 3      | 1    | `u8`  | `msg_type`      | Message type (31 = radial data)          |
| 4      | 2    | `u16` | `seq_num`       | Sequence number                          |
| 6      | 2    | `u16` | `julian_date`   | NEXRAD Julian date (same epoch as §3)    |
| 8      | 4    | `u32` | `time_ms`       | Milliseconds since midnight UTC          |
| 12     | 2    | `u16` | `num_segments`  | Number of segments (usually 1)           |
| 14     | 2    | `u16` | `segment_num`   | Segment number (usually 1)               |

`size_hw × 2` = byte count of the message header (16 bytes) + message body combined.
The body alone is `(size_hw × 2) - 16` bytes.

### Known Message Types

| Type | Description                          | Found in     |
|------|--------------------------------------|--------------|
| 2    | RDA Status Data                      | `-S` chunk   |
| 3    | Performance/Maintenance Data         | `-S` chunk   |
| 5    | Volume Coverage Pattern (VCP)        | `-S` chunk   |
| 15   | Clutter Filter Map                   | `-S` chunk   |
| 18   | RDA Adaptation Data                  | `-S` chunk   |
| 31   | Digital Radar Data (radial)          | `-I`, `-E`   |

---

## 6. Message 31 Body Layout

The Message 31 body begins at **record offset 28** (12-byte CTM + 16-byte message
header). All block pointers within Message 31 are offsets from **byte 0 of the
body** (i.e., relative to record offset 28).

### 6.1 Fixed Header (32 bytes, body offset 0)

**Confirmed from KDOX VCP 35 sample.**

| Body offset | Size | Type       | Field                  | Notes                                            |
|-------------|------|------------|------------------------|--------------------------------------------------|
| 0           | 4    | `[u8; 4]`  | `radar_id`             | ICAO site ID (ASCII, e.g. `"KDOX"`)             |
| 4           | 4    | `u32`      | `ms_since_midnight`    | Radial timestamp: ms since midnight UTC          |
| 8           | 2    | `u16`      | `julian_date`          | Radial date (NEXRAD Julian, same epoch as §3)    |
| 10          | 2    | `u16`      | `az_num`               | Azimuth number within elevation (1-indexed)      |
| 12          | 4    | `f32`      | `az_angle`             | Azimuth angle in degrees (0–360)                 |
| 16          | 1    | `u8`       | `compression`          | 0 = uncompressed (always 0 in practice)          |
| 17          | 1    | `u8`       | `spare`                | Reserved                                         |
| 18          | 2    | `u16`      | `radial_len`           | Radial length in halfwords                       |
| 20          | 1    | `u8`       | `az_spacing`           | 1 = 0.5° (super-resolution), 2 = 1.0° spacing   |
| 21          | 1    | `u8`       | `radial_status`        | See Radial Status table below                    |
| 22          | 1    | `u8`       | `el_num`               | Elevation number within volume (1-indexed)       |
| 23          | 1    | `u8`       | `sector_cut_num`       | Sector cut number                                |
| 24          | 4    | `f32`      | `el_angle`             | Elevation angle in degrees                       |
| 28          | 1    | `u8`       | `radial_spot_blanking` | Spot blanking status bitmask                     |
| 29          | 1    | `u8`       | `az_index_mode`        | Azimuth indexing mode                            |
| 30          | 2    | `u16`      | `num_data_blks`        | Total data block count (vol + el + rad + moments)|

**Corrected 2026-07-31 (S1-W4d):** the `az_spacing` code meaning was previously stated
backwards. Measured directly against consecutive `az_angle` values across full volumes
from two independent sites/VCPs (KDOX VCP 35 in `downloads/KDOX_20260629_1811/`, and
KTLH VCP 212 — see `docs/archive/plans/stage-0-1-close-the-acquisition-path.md` S1-W4d): every
elevation carrying code **1** measured a mean spacing of **0.500°** between consecutive
radials (super-resolution), and every elevation carrying code **2** measured **1.000°**
(standard resolution) — the reverse of what this table previously said. This also
retires half of Q17 (`docs/open-questions.md`): standard-resolution gate geometry
(gate width, first gate) is identical to super-resolution on the same site/VCP: only
the azimuthal radial count differs (720 vs 360 radials per 360° sweep in the volumes
measured). See `docs/architecture/rendering.md`'s Polar Grid Representation section.

**Measured 2026-08-05 (Stage 3, S3-W1 §4.1): `az_angle` is the radial's bin *centre*,
not its leading edge.** Measured directly against a full real KDOX volume
(`downloads/KDOX_20260629_1811/`, not committed): for every radial on a 0.5°-spacing
elevation, `(az_angle / 0.5) mod 1 ≈ 0.5` — e.g. consecutive angles `229.24896°,
229.75159°, 230.24323°, 230.7486°, ...`, each sitting almost exactly half a bin above a
multiple of the spacing, never *on* one. A leading-edge convention would put every
measured angle at a whole multiple of the spacing instead (`229.0°, 229.5°, 230.0°,
...`); the data does not show that. This settles the gridding convention
`compute::grid::azimuth_slot` (`crates/radar-workstation/src/compute/grid.rs`) uses:
`slot = floor(az_angle / spacing)`, not `round(az_angle / spacing)` — the latter would
have silently rotated every image this application ever draws by a quarter of a bin
(§4.1's stated risk; see also `docs/archive/plans/stage-3-compute-layer.md` §11's Risks table).
Cross-checked visually, not just by this measurement alone: `utility/radar-viz --path
grid` (grid → LUT → PNG) and `--path radial` (the pre-existing nearest-radial → PPI
path, unaffected by this convention) render the same real KDOX sweep pixel-for-pixel
indistinguishably using this formula.

#### Radial Status Codes (`radial_status`)

| Code | Meaning                             | Notes                                          |
|------|-------------------------------------|------------------------------------------------|
| 0    | Start of Elevation                  | First radial of a new sweep                     |
| 1    | Intermediate                        | Mid-elevation radial                           |
| 2    | End of Elevation                    | Last radial of the sweep; `complete = true`     |
| 3    | Start of Volume                     | First radial of the volume (implies sweep 1)    |
| 4    | End of Volume                       | Last radial; signals volume completion         |
| 5    | Start of Elevation, Last Elevation  | Start of the volume's final (highest) elevation |

**Corrected 2026-07-31 (S1-W4d):** code 5 does **not** mean "SAILS supplemental
low-level cut" as an earlier revision of this table stated. Confirmed against real
KTLH VCP 212 data: in a 16-elevation volume, code 5 appeared exactly once, on the
single highest-elevation cut (angle ≈9.84°, `el_num`=16) — matching MetPy's
`remap_status` (`START_ELEVATION | LAST_ELEVATION`), not a low-level repeat. The
same volume's two SAILS/MRLE-inserted low-level cuts (repeated elevation angle
≈0.65° and ≈0.53°, matching elevations 1 and 2) carried ordinary code 0
(`StartOfElevation`) with new, incrementing `elevation_number` values (9 and 10) —
**`elevation_number` never repeated**, only the elevation angle did. This confirms
ADR-0012's late-data discard rule (keyed on elevation number) is safe as designed;
see `crates/nexrad-decoder/tests/fixtures/ktlh_vcp212_sails_repeated_low_elevation.bin`
and `docs/archive/plans/stage-0-1-close-the-acquisition-path.md` §3 Risks.

Code 3 (Start of Volume) is the only radial that carries a populated RVOL block
with site metadata (lat/lon, VCP number). All other radials carry a null or absent
RVOL pointer.

### 6.2 Block Pointer Table (body offset 32)

Immediately follows the fixed header. Each pointer is a `u32` body-relative offset
to the start of that data block's preamble.

| Slot         | Size | Type  | Field        | Notes                                        |
|--------------|------|-------|--------------|----------------------------------------------|
| 32           | 4    | `u32` | `vol_ptr`    | Offset to RVOL block (0 if absent)           |
| 36           | 4    | `u32` | `el_ptr`     | Offset to RELV block (0 if absent)           |
| 40           | 4    | `u32` | `rad_ptr`    | Offset to RRAD block (0 if absent)           |
| 44           | 4    | `u32` | `moment_ptr[0]` | Offset to first moment block              |
| 48           | 4    | `u32` | `moment_ptr[1]` | ...                                       |
| ...          | ...  | ...   | ...          | Up to 9 moment pointers (9 defined by ICD)  |

Number of moment pointers = `num_data_blks - 3` (subtracting RVOL, RELV, RRAD).
The pointer table occupies `num_data_blks × 4` bytes starting at body offset 32.

**Example (KDOX VCP 35 Start of Volume, `num_data_blks = 8`, 5 moment ptrs):**

| Body offset | Value | Points to        |
|-------------|-------|------------------|
| 32          | 72    | RVOL block       |
| 36          | 124   | RELV block       |
| 40          | 136   | RRAD block       |
| 44          | 164   | DREF block       |
| 48          | 2024  | DZDR block       |
| 52          | 4436  | DPHI block       |
| 56          | 6848  | DRHO block       |
| 60          | 8068  | DCFP block       |

---

## 7. Data Block Preambles

Two preamble sizes are used, depending on block type:

**Constant blocks** (RVOL, RELV, RRAD): 6-byte preamble.

| Preamble offset | Size | Type      | Field        |
|-----------------|------|-----------|--------------|
| 0               | 4    | `[u8; 4]` | `block_id`   |
| 4               | 2    | `u16`     | `block_size` |

**Moment data blocks** (DREF, DVEL, DSW, DZDR, DPHI, DRHO, DCFP): 8-byte preamble.

| Preamble offset | Size | Type      | Field        | Notes                            |
|-----------------|------|-----------|--------------|----------------------------------|
| 0               | 4    | `[u8; 4]` | `block_id`   |                                  |
| 4               | 2    | `u16`     | `block_size` | Observed as 0 in all sample data |
| 6               | 2    | `u16`     | `version`    | Observed as 0 in all sample data |

For moment blocks, `block_size` is 0 in all observed data. Block navigation must
use the explicit moment pointers from §6.2, not this field.

---

## 8. RVOL — Volume Constants Block

Located at `body[vol_ptr]`. Present only on radials with status 3 (Start of Volume);
pointer is 0 on all other radials. **Confirmed from KDOX VCP 35.**

| Block offset | Size | Type      | Field              | Example (KDOX)    |
|--------------|------|-----------|--------------------|-------------------|
| 0            | 4    | `[u8; 4]` | `block_id`         | `"RVOL"`          |
| 4            | 2    | `u16`     | `block_size`       | 52                |
| 6            | 1    | `u8`      | `major`            | 3                 |
| 7            | 1    | `u8`      | `minor`            | 0                 |
| 8            | 4    | `f32`     | `lat`              | 38.8258°          |
| 12           | 4    | `f32`     | `lon`              | −75.4401°         |
| 16           | 2    | `i16`     | `site_amsl`        | 15 m              |
| 18           | 2    | `u16`     | `feedhorn_agl`     | 34 m              |
| 20           | 4    | `f32`     | `calib_dbz`        | −43.3942          |
| 24           | 4    | `f32`     | `txpower_h`        | 191.9358 kW       |
| 28           | 4    | `f32`     | `txpower_v`        | 178.4238 kW       |
| 32           | 4    | `f32`     | `sys_zdr`          | 0.4906 dB         |
| 36           | 4    | `f32`     | `phidp0`           | 60.0°             |
| 40           | 2    | `u16`     | `vcp`              | 35                |
| 42           | 2    | `u16`     | `processing_status`| 0x0003            |
| 44           | 8    | `[u8; 8]` | spare              | all zeros         |

`block_size` = 52 = 44 bytes of defined fields + 8 bytes spare. Parsers must
advance to the next block using `el_ptr`, not by assuming block size.

---

## 9. RELV — Elevation Constants Block

Located at `body[el_ptr]`. **Confirmed from KDOX VCP 35.**

| Block offset | Size | Type      | Field          | Notes              |
|--------------|------|-----------|----------------|--------------------|
| 0            | 4    | `[u8; 4]` | `block_id`     | `"RELV"`           |
| 4            | 2    | `u16`     | `block_size`   | 12                 |
| 6            | 4    | `f32`     | `atmos_atten`  | dB/km              |
| 10           | 2    | `u16`     | `calib_const`  |                    |

Total block = 12 bytes.

---

## 10. RRAD — Radial Constants Block

Located at `body[rad_ptr]`. Two versions exist, distinguished by `block_size`.
**Confirmed from KDOX VCP 35 (v1 format).**

### 10.1 RRAD v1 (`block_size == 28`)

| Block offset | Size | Type      | Field           | Notes                                       |
|--------------|------|-----------|-----------------|---------------------------------------------|
| 0            | 4    | `[u8; 4]` | `block_id`      | `"RRAD"`                                    |
| 4            | 2    | `u16`     | `block_size`    | 28                                          |
| 6            | 2    | `u16`     | `unamb_range`   | In 1/8 km units; divide by 8.0 to get km   |
| 8            | 4    | `f32`     | `horiz_noise`   | dBm                                         |
| 12           | 4    | `f32`     | `vert_noise`    | dBm                                         |
| 16           | 2    | `u16`     | `nyquist_vel`   | In 0.01 m/s units; divide by 100.0 to get m/s |
| 18           | 2    | `u16`     | spare           |                                             |
| 20           | 4    | `f32`     | `calib_const_h` |                                             |
| 24           | 4    | `f32`     | `calib_const_v` |                                             |

Total block = 28 bytes (6-byte preamble + 22 bytes data).

**Example (KDOX VCP 35):** `unamb_range` = 4670 raw → 583.75 km.
`nyquist_vel` = 837 raw → 8.37 m/s.

### 10.2 RRAD v2 (`block_size == 32`)

Identical to v1, with two extra fields inserted after `spare`:

| Block offset | Size | Type      | Field           |
|--------------|------|-----------|-----------------|
| 20           | 2    | `u16`     | `radial_flags`  |
| 22           | 2    | `u16`     | spare2          |
| 24           | 4    | `f32`     | `calib_const_h` |
| 28           | 4    | `f32`     | `calib_const_v` |

Total block = 32 bytes (6-byte preamble + 26 bytes data).

**Detection rule:** `if block_size >= 32 { v2 } else { v1 }`.

---

## 11. Moment Data Blocks

Each moment block is pointed to by a slot in the pointer table. Blocks may appear
in any order; use the pointer, not positional assumptions.

### 11.1 Moment Block Header (fields at preamble offset 8–28)

The 8-byte preamble is described in §7. The moment data header follows immediately.

| Block offset | Size | Type      | Field            | Notes                                          |
|--------------|------|-----------|------------------|------------------------------------------------|
| 0            | 4    | `[u8; 4]` | `block_id`       | See block type table below                     |
| 4            | 2    | `u16`     | `block_size`     | 0 in observed data; do not use for navigation  |
| 6            | 2    | `u16`     | `version`        | 0 in observed data                             |
| 8            | 2    | `u16`     | `gate_count`     | Number of gates in this radial                 |
| 10           | 2    | `u16`     | `first_gate`     | Range to center of first gate, **in meters**   |
| 12           | 2    | `u16`     | `gate_width`     | Gate spacing, **in meters**                    |
| 14           | 2    | `u16`     | `tover`          | Threshold over (SNR application parameter)     |
| 16           | 2    | `u16`     | `snr_threshold`  | SNR threshold (×8 = dB)                        |
| 18           | 1    | `u8`      | spare            |                                                |
| 19           | 1    | `u8`      | `word_size`      | Bits per gate: 8 or 16                         |
| 20           | 4    | `f32`     | `scale`          | Physical value scaling factor                  |
| 24           | 4    | `f32`     | `offset`         | Physical value offset                          |
| 28           | var  | —         | gate data        | `gate_count × (word_size / 8)` bytes           |

`first_gate` and `gate_width` are in meters. Divide by 1000.0 to get km.

### 11.2 Moment Block Types

| `block_id` | Moment                        | Typical word_size |
|------------|-------------------------------|-------------------|
| `"DREF"`   | Reflectivity (Z)              | 8 bits            |
| `"DVEL"`   | Radial Velocity (V)           | 8 bits            |
| `"DSW "`   | Spectrum Width (W)            | 8 bits            |
| `"DZDR"`   | Differential Reflectivity (ZDR) | 16 bits         |
| `"DPHI"`   | Differential Phase (KDP/PhiDP) | 16 bits          |
| `"DRHO"`   | Correlation Coefficient (CC)  | 8 bits            |
| `"DCFP"`   | Clutter Filter Power (CFP)    | 8 bits            |

Note: `"DSW "` has a trailing space in the binary (the block_id is 4 bytes, always).

### 11.3 Gate Data Layout

Gate data begins at block offset 28. Each gate is `word_size / 8` bytes, big-endian
for 16-bit values.

**Reserved raw values (do not convert to physical):**

| Raw value | Meaning                           |
|-----------|-----------------------------------|
| 0         | Below SNR threshold (no data)     |
| 1         | Range folded (ambiguous range)    |

All other raw values convert to physical units via:
```
physical = (raw_u8_or_u16 as f32 - offset) / scale
```

### 11.4 Confirmed Scale/Offset Values (KDOX VCP 35)

| Block  | word_size | scale     | offset   | gate_count | first_gate | gate_width |
|--------|-----------|-----------|----------|------------|------------|------------|
| DREF   | 8 bit     | 2.0       | 66.0     | 1832       | 2125 m     | 250 m      |
| DZDR   | 16 bit    | 32.0      | 418.0    | 1192       | 2125 m     | 250 m      |
| DPHI   | 16 bit    | 2.8361    | 2.0      | 1192       | 2125 m     | 250 m      |
| DRHO   | 8 bit     | 300.0     | −60.5    | 1192       | 2125 m     | 250 m      |
| DCFP   | 8 bit     | 1.0       | 8.0      | 1832       | 2125 m     | 250 m      |
| DVEL   | 8 bit     | 2.0       | 129.0    | 688        | 2125 m     | 250 m      |
| DSW    | 8 bit     | 2.0       | 129.0    | 688        | 2125 m     | 250 m      |

DVEL and DSW appear only on higher sweeps in VCP 35 (Doppler-only sweep strategy).
DZDR, DPHI, DRHO appear only on sweeps where dual-pol data is collected.

---

## 12. Physical Unit Conversions

| Field           | Raw unit          | To physical                  | Example                  |
|-----------------|-------------------|------------------------------|--------------------------|
| `unamb_range`   | 1/8 km            | `raw / 8.0`                  | 4670 → 583.75 km         |
| `nyquist_vel`   | 0.01 m/s          | `raw / 100.0`                | 837 → 8.37 m/s           |
| `first_gate`    | meters            | `raw / 1000.0`               | 2125 → 2.125 km          |
| `gate_width`    | meters            | `raw / 1000.0`               | 250 → 0.250 km           |
| Gate data (Z)   | raw u8            | `(raw - 66.0) / 2.0`         | 133 → 33.5 dBZ           |
| Gate data (V)   | raw u8            | `(raw - 129.0) / 2.0`        | 129 → 0.0 m/s            |
| Gate data (RHO) | raw u8            | `(raw + 60.5) / 300.0`       | 241 → 1.005 (clamp to 1) |
| Gate data (ZDR) | raw u16           | `(raw - 418.0) / 32.0`       | 450 → 1.0 dB             |
| Gate data (PHI) | raw u16           | `(raw - 2.0) / 2.8361`       |                          |

General formula: `physical = (raw as f32 - offset) / scale`.

---

## 13. Memory Layout Map (Start-of-Volume Radial, KDOX VCP 35)

This shows how a complete start-of-volume Message 31 record is laid out in memory.
Offsets are from the start of the raw record (CTM header at byte 0).

```
[  0..  12]  CTM Header (12 bytes, opaque)
[ 12..  28]  Message Header (16 bytes)
                 size_hw=4972 → message (header+body) = 9944 bytes
                 msg_type=31
[ 28..  60]  Msg31 Fixed Header (32 bytes)  ← body[0..32]
                 radar_id="KDOX"  az=226.25°  el=0.39°
                 radial_status=3 (StartOfVolume)
                 el_num=1  num_data_blks=8
[ 60..  92]  Block Pointer Table (8 × 4 = 32 bytes)  ← body[32..64]
                 vol_ptr=72  el_ptr=124  rad_ptr=136
                 moment_ptrs=[164, 2024, 4436, 6848, 8068]
[ 92.. 100]  Gap (8 bytes)  ← body[64..72]
             Note: all pointers below are body-relative offsets
[100.. 152]  RVOL block (52 bytes)  ← body[72..124]
[152.. 164]  RELV block (12 bytes)  ← body[124..136]
[164.. 192]  RRAD block (28 bytes)  ← body[136..164]
[192.. 220]  DREF preamble + header (28 bytes)  ← body[164..192]
[220..2052]  DREF gate data (1832 × 1 byte = 1832 bytes)  ← body[192..2024]
[2052..2080] DZDR preamble + header (28 bytes)  ← body[2024..2052]
[2080..4464] DZDR gate data (1192 × 2 bytes = 2384 bytes)  ← body[2052..4436]
[4464..4492] DPHI preamble + header (28 bytes)  ← body[4436..4464]
[4492..6876] DPHI gate data (1192 × 2 bytes = 2384 bytes)  ← body[4464..6848]
[6876..6904] DRHO preamble + header (28 bytes)  ← body[6848..6876]
[6904..8096] DRHO gate data (1192 × 1 byte = 1192 bytes)  ← body[6876..8068]
[8096..8124] DCFP preamble + header (28 bytes)  ← body[8068..8096]
[8124..9956] DCFP gate data (1832 × 1 byte = 1832 bytes)  ← body[8096..9928]
```

Total record size = 9956 bytes (12 CTM + 9944 message, already 4-byte aligned).

---

## 14. Known Discrepancies from CLAUDE.md

The `CLAUDE.md` notes in the repository root were written from ICD reading before
empirical validation. The following entries were superseded by binary inspection:

| Field                    | CLAUDE.md says | Empirically confirmed |
|--------------------------|----------------|-----------------------|
| RVOL `block_size`        | 44             | **52** (8 spare bytes at end) |
| RRAD v1 `block_size`     | 20             | **28** (total including preamble) |
| RRAD v2 `block_size`     | 28             | **32** (inferred from struct; v2 not yet seen in KDOX data) |
| Moment `block_size`      | (not noted)    | **0** in all observed data |
| VCP in KDOX sample       | 212            | **35** (clear-air surveillance) |

`CLAUDE.md` was updated with the confirmed VCP=35 values. The RRAD block_size
discrepancy may arise from the ICD specifying data-only size (22 bytes for v1)
versus the binary storing total block size (28 bytes); the source of the "20" value
is unclear.

---

## 15. Message 5 — Volume Coverage Pattern (VCP)

Found in `-S` chunks. Layout confirmed by direct binary inspection of
`downloads/KDOX_20260629_1801/20260629-180100-001-S` (S1-W2,
`docs/archive/plans/stage-0-1-close-the-acquisition-path.md`) and cross-checked against
MetPy's `_nexrad.py` (`vcp_fmt` / `vcp_el_fmt` / `_decode_msg5`), which is treated as
authoritative for this message the same way it was for Message 31.

**Segmentation:** the message header (§5) carries `num_segments`/`segment_num`. In the
confirmed sample (VCP 35, 16 elevation cuts), Message 5 has `num_segments = 1` — the
whole message fits in one legacy 2432-byte record (message body is 758 bytes: 22-byte
VCP header + 16 × 46-byte elevation records). The message body only grows with the
elevation count (22 + `num_el_cuts` × 46 bytes), and no defined VCP has anywhere near
enough elevations to exceed one segment's ~2416 usable body bytes (that would take
over 52 elevation cuts). Segment reassembly for Message 5 is therefore not implemented
— unlike Message 15 (Clutter Filter Map), which *was* observed segmented (5 segments)
in the same `-S` chunk, but is out of Stage 1 scope (nothing consumes it in v1.0).

### 15.1 VCP Header (22 bytes, message body offset 0)

| Body offset | Size | Type  | Field                  | Notes                                          |
|-------------|------|-------|-------------------------|------------------------------------------------|
| 0           | 2    | `u16` | `size_hw`               | VCP message size in halfwords (per ICD; not the same field as the outer message header) |
| 2           | 2    | `u16` | `pattern_type`          | Confirmed `2` for VCP 35                        |
| 4           | 2    | `u16` | `vcp_number`             | Confirmed `35`                                  |
| 6           | 2    | `u16` | `num_el_cuts`           | Confirmed `16` for this VCP 35 sample           |
| 8           | 1    | `u8`  | `vcp_version`           |                                                  |
| 9           | 1    | `u8`  | `clutter_map_group`     |                                                  |
| 10          | 1    | `u8`  | `dop_res`               | Doppler velocity resolution code               |
| 11          | 1    | `u8`  | `pulse_width`           |                                                  |
| 12          | 4    | —     | spare                   |                                                  |
| 16          | 2    | `u16` | `vcp_sequencing`        |                                                  |
| 18          | 2    | `u16` | `vcp_supplemental_info` |                                                  |
| 20          | 2    | —     | spare                   |                                                  |

Total header = 22 bytes, immediately followed by `num_el_cuts` elevation records.

### 15.2 Elevation Cut Record (46 bytes each)

Only the fields this project's compute layer will plausibly need are decoded; the
remaining ICD-defined fields (per-sector PRF/pulse-count breakdowns, thresholds) are
read past but not retained, consistent with "resist decoding fields nobody will read."

| Record offset | Size | Type  | Field            | Notes                                             |
|---------------|------|-------|------------------|----------------------------------------------------|
| 0             | 2    | `u16` | `elevation_angle` | NEXRAD angle format: `physical = raw × 360 / 65536` |
| 2             | 1    | `u8`  | `channel_config`  | 0=Constant Phase, 1=Random Phase, 2=SZ2 Phase       |
| 3             | 1    | `u8`  | `waveform`        | 1=Contiguous Surveillance, 2=Contig. Doppler (w/ ambiguity res.), 3=Contig. Doppler (w/o ambiguity res.), 4=Batch, 5=Staggered Pulse Pair |
| 4             | 1    | `u8`  | `super_res`       | Bitmask: bit0=0.5°az/0.25km range res., bit1=Doppler to 300km, bit2=Dual-pol control, bit3=Dual-pol to 300km |
| 5–44          | 40   | —     | (not decoded)     | PRF numbers, pulse counts, az rate, moment thresholds, sector edges — read past, not retained |

`elevation_angle` here is the VCP's *commanded* elevation, not the same value as a
Message 31 radial's measured `el_angle` — in the confirmed sample the two differ by up
to ~0.08° at the lowest cuts (commanded 0.308° vs. measured ~0.39°) while converging
closely at the highest cuts (commanded 6.416° vs. measured 6.37°). This is expected
antenna-pointing behavior, not a parsing error — do not "fix" a decoder that reports
the commanded angle by making it match the measured one, and do not assume the two are
interchangeable in code that compares them.

**Confirmed VCP 35 elevation table (16 cuts) from this sample**, showing the paired
surveillance/Doppler split cuts (`waveform=1` then `waveform=2` at the same angle) that
account for the lower five distinct angles, plus a repeated low-angle insert (0.308°
appearing at both cut index 0 and index 6) — the same one-repeated-low-cut structure as
the SAILS/MRLE case confirmed empirically for KTLH VCP 212 in §6.1:

| Cut | Angle | Waveform | Cut | Angle | Waveform |
|---|---|---|---|---|---|
| 0 | 0.308° | Surveillance | 8 | 1.274° | Surveillance |
| 1 | 0.308° | Doppler | 9 | 1.274° | Doppler |
| 2 | 0.483° | Surveillance | 10 | 1.802° | Batch |
| 3 | 0.483° | Doppler | 11 | 2.417° | Batch |
| 4 | 0.879° | Surveillance | 12 | 3.076° | Batch |
| 5 | 0.879° | Doppler | 13 | 3.999° | Batch |
| 6 | 0.308° | Surveillance | 14 | 5.098° | Batch |
| 7 | 0.308° | Doppler | 15 | 6.416° | Batch |
