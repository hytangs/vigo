//! The prepared access context in the form its reader keeps.
//!
//! The portable context is compressed JSON. Unpacking and parsing it is most
//! of what the first request of a process waits for, so a City also carries
//! what this runtime keeps of it, ready to decode. The portable file stays the
//! source: without this one, or with one made from another context, the reader
//! goes back to it.
use super::{
    Result,
    access::AccessContext,
    city::{Image, Stop},
    fail,
};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

/// A change to any encoded type needs another last digit.
const MAGIC: [u8; 8] = *b"VIGOAC01";
const HEADER: usize = 48;
const LIMIT: usize = 512 * 1024 * 1024;

fn columns(context: &Path) -> PathBuf {
    context.with_extension("columns.bin")
}

/// Which context the columns were made from: its length, the header with the
/// size of its directory, and the checksum gzip keeps of that directory.
fn binding(context: &Path) -> std::io::Result<[u8; 32]> {
    use std::io::{Seek, SeekFrom};
    let mut file = fs::File::open(context)?;
    let mut binding = [0; 32];
    binding[..8].copy_from_slice(&file.metadata()?.len().to_le_bytes());
    file.read_exact(&mut binding[8..24])?;
    let directory = u32::from_le_bytes(binding[16..20].try_into().unwrap());
    file.seek(SeekFrom::Start(8 + u64::from(directory)))?;
    file.read_exact(&mut binding[24..])?;
    Ok(binding)
}
fn checksum(bytes: &[u8]) -> [u8; 8] {
    let mut sum = flate2::Crc::new();
    sum.update(bytes);
    u64::from(sum.sum()).to_le_bytes()
}

type Prepared = (Image, AccessContext, Vec<Stop>);

fn read(context: &Path) -> Option<Prepared> {
    let file = fs::File::open(columns(context)).ok()?;
    // Prepared City files are immutable for the process lifetime.
    let bytes = unsafe { memmap2::Mmap::map(&file).ok()? };
    let (header, encoded) = bytes.split_at_checked(HEADER)?;
    if header[..8] != MAGIC
        || header[8..40] != binding(context).ok()?
        || header[40..] != checksum(encoded)
    {
        return None;
    }
    let ((directory, access, stops), used): ((Vec<u8>, AccessContext, Vec<Stop>), usize) =
        bincode::serde::borrow_decode_from_slice(
            encoded,
            bincode::config::legacy().with_limit::<LIMIT>(),
        )
        .ok()?;
    let directory = serde_json::from_slice(&directory).ok()?;
    let image = Image::open_with_directory(context, directory).ok()?;
    (used == encoded.len()).then_some((image, access, stops))
}

/// The context and whether it came from its columns.
pub(super) fn open(context: &Path) -> Result<(Prepared, bool)> {
    match read(context) {
        Some(prepared) => Ok((prepared, true)),
        None => Ok((unpack(context)?, false)),
    }
}
fn unpack(context: &Path) -> Result<Prepared> {
    let (image, mut access) = Image::open_projected(context, AccessContext::decode)?;
    let stops = stops(&mut access)?;
    Ok((image, access, stops))
}

/// The stops of the portable context, whose records are then no longer kept.
fn stops(access: &mut AccessContext) -> Result<Vec<Stop>> {
    let records = std::mem::take(&mut access.materialized.stop_records);
    let mut stops = Vec::with_capacity(records.len());
    for (id, s) in records {
        let location = s.location_type.as_u64().unwrap_or(0) as u32;
        let coordinate = |value: &serde_json::Value| -> Result<f64> {
            match value.as_f64() {
                Some(value) => Ok(value),
                None if value.is_null() && [3, 4].contains(&location) => Ok(f64::NAN),
                _ => fail("Invalid stop coordinate"),
            }
        };
        stops.push(Stop {
            id,
            name: s.name.as_str().unwrap_or("").to_owned(),
            lon: coordinate(&s.lon)?,
            lat: coordinate(&s.lat)?,
            parent: s.parent_station.as_str().unwrap_or("").to_owned(),
            location,
        });
    }
    Ok(stops)
}

/// Put the columns of a context just written beside it.
pub(super) fn write(context: &Path) -> Result<()> {
    let (image, access, stops) = unpack(context)?;
    let encoded = bincode::serde::encode_to_vec(
        (serde_json::to_vec(&image.header)?, access, stops),
        bincode::config::legacy(),
    )?;
    let mut bytes = Vec::with_capacity(HEADER + encoded.len());
    bytes.extend_from_slice(&MAGIC);
    bytes.extend_from_slice(&binding(context)?);
    bytes.extend_from_slice(&checksum(&encoded));
    bytes.extend_from_slice(&encoded);
    super::build::write_private(&columns(context), &bytes)
}
