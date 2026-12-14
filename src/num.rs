// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Checked arithmetic and big-endian field access for hostile bytes.

use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location, Result};

/// The error for a damaged structure, without a place.
pub(crate) fn bad(what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        "qcow2",
        Location::Unspecified,
        CorruptKind::Other(what),
    ))
}

/// The error for a damaged structure at a byte offset of the file.
pub(crate) fn bad_at(offset: u64, what: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        "qcow2",
        Location::Byte(offset),
        CorruptKind::Other(what),
    ))
}

/// A field with a value the format does not allow.
pub(crate) fn invalid(field: &'static str, value: u64) -> Error {
    Error::Corrupt(Corruption::new(
        "qcow2 header",
        Location::Unspecified,
        CorruptKind::InvalidValue { field, value },
    ))
}

pub(crate) fn overflow(field: &'static str) -> Error {
    Error::Corrupt(Corruption::new(
        "qcow2",
        Location::Unspecified,
        CorruptKind::Overflow { field },
    ))
}

pub(crate) fn add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b).ok_or_else(|| overflow("sum"))
}

pub(crate) fn sub(a: u64, b: u64) -> Result<u64> {
    a.checked_sub(b).ok_or_else(|| overflow("difference"))
}

pub(crate) fn mul(a: u64, b: u64) -> Result<u64> {
    a.checked_mul(b).ok_or_else(|| overflow("product"))
}

/// `value` rounded up to a multiple of `unit`, which is not zero.
pub(crate) fn round_up(value: u64, unit: u64) -> Result<u64> {
    if unit == 0 {
        return Err(overflow("unit"));
    }
    let blocks = value.div_ceil(unit);
    mul(blocks, unit)
}

pub(crate) fn to_usize(value: u64) -> Result<usize> {
    usize::try_from(value).map_err(|_| overflow("size"))
}

pub(crate) fn to_u32(value: u64) -> Result<u32> {
    u32::try_from(value).map_err(|_| overflow("count"))
}

/// The big-endian `u64` at `at`, or a truncation error.
pub(crate) fn be64(bytes: &[u8], at: usize) -> Result<u64> {
    let end = at.checked_add(8).ok_or_else(|| overflow("offset"))?;
    let slice = bytes
        .get(at..end)
        .ok_or_else(|| bad("a field past the end of its structure"))?;
    let mut raw = [0u8; 8];
    raw.copy_from_slice(slice);
    Ok(u64::from_be_bytes(raw))
}

pub(crate) fn be32(bytes: &[u8], at: usize) -> Result<u32> {
    let end = at.checked_add(4).ok_or_else(|| overflow("offset"))?;
    let slice = bytes
        .get(at..end)
        .ok_or_else(|| bad("a field past the end of its structure"))?;
    let mut raw = [0u8; 4];
    raw.copy_from_slice(slice);
    Ok(u32::from_be_bytes(raw))
}

pub(crate) fn be16(bytes: &[u8], at: usize) -> Result<u16> {
    let end = at.checked_add(2).ok_or_else(|| overflow("offset"))?;
    let slice = bytes
        .get(at..end)
        .ok_or_else(|| bad("a field past the end of its structure"))?;
    let mut raw = [0u8; 2];
    raw.copy_from_slice(slice);
    Ok(u16::from_be_bytes(raw))
}

/// Stores `value` big-endian at `at`.
pub(crate) fn put64(bytes: &mut [u8], at: usize, value: u64) -> Result<()> {
    let end = at.checked_add(8).ok_or_else(|| overflow("offset"))?;
    let slice = bytes
        .get_mut(at..end)
        .ok_or_else(|| bad("a field past the end of its structure"))?;
    slice.copy_from_slice(&value.to_be_bytes());
    Ok(())
}

pub(crate) fn put32(bytes: &mut [u8], at: usize, value: u32) -> Result<()> {
    let end = at.checked_add(4).ok_or_else(|| overflow("offset"))?;
    let slice = bytes
        .get_mut(at..end)
        .ok_or_else(|| bad("a field past the end of its structure"))?;
    slice.copy_from_slice(&value.to_be_bytes());
    Ok(())
}
