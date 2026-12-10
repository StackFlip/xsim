//! Bounds-checked little-endian binary readers (`#![forbid(unsafe_code)]`).

use std::fmt;

/// Convert a `u64` wire length or count to `u32`, failing cleanly on overflow.
///
/// # Errors
/// Returns an explanatory error if `val` exceeds `u32::MAX`.
pub fn u64_to_u32(val: u64, field: &str) -> Result<u32, String> {
    u32::try_from(val).map_err(|_| format!("{field} value {val} exceeds u32::MAX"))
}

/// Convert a `usize` or integer value to `u32` safely for binary headers.
///
/// # Errors
/// Returns an error if `val` does not fit in `u32`.
pub fn usize_to_u32(val: usize, field: &str) -> Result<u32, String> {
    u32::try_from(val).map_err(|_| format!("{field} length {val} exceeds u32::MAX"))
}

/// Read an explicit byte slice `[start..end]` with structured error context.
///
/// # Errors
/// Returns an error if `start..end` overflows or exceeds `bytes.len()`.
pub fn slice_checked<'a>(
    bytes: &'a [u8],
    start: usize,
    end: usize,
    ctx: &str,
) -> Result<&'a [u8], String> {
    if end < start {
        return Err(format!("{ctx}: inverted slice bounds {start}..{end}"));
    }
    bytes.get(start..end).ok_or_else(|| {
        format!(
            "{ctx}: need bytes {start}..{end}, buffer len {}",
            bytes.len()
        )
    })
}

/// Read an explicit byte slice `[start..end]` with lazy error context.
///
/// # Errors
/// Returns an error if `start..end` overflows or exceeds `bytes.len()`.
#[inline]
pub fn slice_checked_lazy<F>(
    bytes: &[u8],
    start: usize,
    end: usize,
    ctx: F,
) -> Result<&[u8], String>
where
    F: FnOnce() -> String,
{
    if end < start {
        return Err(format!("{}: inverted slice bounds {start}..{end}", ctx()));
    }
    bytes.get(start..end).ok_or_else(|| {
        format!(
            "{}: need bytes {start}..{end}, buffer len {}",
            ctx(),
            bytes.len()
        )
    })
}

#[inline]
fn read_array<const N: usize>(bytes: &[u8], off: usize) -> Result<[u8; N], String> {
    let end = off
        .checked_add(N)
        .ok_or_else(|| format!("wire offset {off} + {N} overflows usize"))?;
    let sub = bytes
        .get(off..end)
        .ok_or_else(|| format!("wire read {N}B at {off} exceeds buffer len {}", bytes.len()))?;
    sub.try_into()
        .map_err(|err| format!("wire conversion failed at {off}: {err}"))
}

/// Read a little-endian `u16` at byte offset `off`.
///
/// # Errors
/// Returns an error if `off..off + 2` is out of bounds.
#[inline]
pub fn u16_le(bytes: &[u8], off: usize) -> Result<u16, String> {
    read_array::<2>(bytes, off).map(u16::from_le_bytes)
}

/// Read a little-endian `i16` at byte offset `off`.
///
/// # Errors
/// Returns an error if `off..off + 2` is out of bounds.
#[inline]
pub fn i16_le(bytes: &[u8], off: usize) -> Result<i16, String> {
    read_array::<2>(bytes, off).map(i16::from_le_bytes)
}

/// Read a little-endian `u32` at byte offset `off`.
///
/// # Errors
/// Returns an error if `off..off + 4` is out of bounds.
#[inline]
pub fn u32_le(bytes: &[u8], off: usize) -> Result<u32, String> {
    read_array::<4>(bytes, off).map(u32::from_le_bytes)
}

/// Read a little-endian `u64` at byte offset `off`.
///
/// # Errors
/// Returns an error if `off..off + 8` is out of bounds.
#[inline]
pub fn u64_le(bytes: &[u8], off: usize) -> Result<u64, String> {
    read_array::<8>(bytes, off).map(u64::from_le_bytes)
}

/// Read a little-endian `i64` at byte offset `off`.
///
/// # Errors
/// Returns an error if `off..off + 8` is out of bounds.
#[inline]
pub fn i64_le(bytes: &[u8], off: usize) -> Result<i64, String> {
    read_array::<8>(bytes, off).map(i64::from_le_bytes)
}

/// Read a little-endian `f32` at byte offset `off`.
///
/// # Errors
/// Returns an error if `off..off + 4` is out of bounds.
#[inline]
pub fn f32_le(bytes: &[u8], off: usize) -> Result<f32, String> {
    read_array::<4>(bytes, off).map(f32::from_le_bytes)
}

/// Read a little-endian `f64` at byte offset `off`.
///
/// # Errors
/// Returns an error if `off..off + 8` is out of bounds.
#[inline]
pub fn f64_le(bytes: &[u8], off: usize) -> Result<f64, String> {
    read_array::<8>(bytes, off).map(f64::from_le_bytes)
}

/// Helper converting enum try-from errors cleanly into `String`.
///
/// # Errors
/// Returns an error formatted with `name` and `raw` when `TryFrom<u32>` rejects `raw`.
pub fn map_enum<T>(raw: u32, name: &str) -> Result<T, String>
where
    T: TryFrom<u32>,
    T::Error: fmt::Display,
{
    T::try_from(raw).map_err(|err| format!("invalid {name} {raw}: {err}"))
}
