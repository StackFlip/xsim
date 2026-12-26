//! The app groups of an installed app: their names from the app's own entitlements, their folders
//! from the simulator's data.
//!
//! Xcode puts the entitlements of an app for the simulator into the section `__entitlements` of its
//! program. Apps that were signed another way have them in the code signature.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const MACHO_64_LE: u32 = 0xfeed_facf;
const FAT_BE: u32 = 0xcafe_babe;
const LC_SEGMENT_64: u32 = 0x19;
const LC_CODE_SIGNATURE: u32 = 0x1d;
const SIGNATURE_BE: u32 = 0xfade_0cc0;
const ENTITLEMENTS_BE: u32 = 0xfade_7171;
const SEGMENT_HEADER_BYTES: usize = 72;
const SECTION_BYTES: usize = 80;
/// Limits for what one program may make us read.
const MAX_SLICES: u32 = 16;
const MAX_COMMAND_BYTES: u32 = 4 << 20;
const MAX_BLOB_BYTES: u32 = 32 << 20;

/// Return the folder of each app group that the program of `app_dir` may use and that exists.
pub(crate) fn containers(data_dir: &Path, app_dir: &Path) -> BTreeMap<String, PathBuf> {
    let mut found = BTreeMap::new();
    let Ok(folders) = fs::read_dir(data_dir.join("Containers/Shared/AppGroup")) else {
        return found;
    };
    let names = entitled_groups(app_dir);
    if names.is_empty() {
        return found;
    }
    for folder in folders.flatten().map(|entry| entry.path()) {
        let metadata = folder.join(".com.apple.mobile_container_manager.metadata.plist");
        if let Ok(plist::Value::Dictionary(dict)) = plist::Value::from_file(metadata)
            && let Some(name) = dict
                .get("MCMMetadataIdentifier")
                .and_then(plist::Value::as_string)
            && names.contains(name)
        {
            found.insert(name.to_owned(), folder);
        }
    }
    found
}

fn entitled_groups(app_dir: &Path) -> BTreeSet<String> {
    let info = plist::Value::from_file(app_dir.join("Info.plist")).ok();
    let Some(executable) = info
        .as_ref()
        .and_then(plist::Value::as_dictionary)
        .and_then(|dict| dict.get("CFBundleExecutable"))
        .and_then(plist::Value::as_string)
    else {
        return BTreeSet::new();
    };
    let program = app_dir.join(executable);
    // The app chose this name. Stay in its folder and follow no link.
    let plain = Path::new(executable).file_name() == Some(executable.as_ref())
        && fs::symlink_metadata(&program).is_ok_and(|meta| meta.is_file());
    if !plain {
        return BTreeSet::new();
    }
    File::open(program)
        .ok()
        .and_then(|mut file| read_groups(&mut file))
        .unwrap_or_default()
}

fn read_groups(file: &mut (impl Read + Seek)) -> Option<BTreeSet<String>> {
    let head = read_at(file, 0, 8)?;
    if be32(&head, 0)? != FAT_BE {
        return slice_groups(file, 0);
    }
    let count = be32(&head, 4)?.min(MAX_SLICES);
    let table = read_at(file, 8, count.checked_mul(20)?)?;
    let mut groups = BTreeSet::new();
    for entry in table.as_chunks::<20>().0 {
        let offset = u64::from(be32(entry, 8)?);
        groups.extend(slice_groups(file, offset).unwrap_or_default());
    }
    Some(groups)
}

fn slice_groups(file: &mut (impl Read + Seek), start: u64) -> Option<BTreeSet<String>> {
    let header = read_at(file, start, 32)?;
    if le32(&header, 0)? != MACHO_64_LE {
        return None;
    }
    let commands = read_at(
        file,
        start.checked_add(32)?,
        le32(&header, 20).filter(|size| *size <= MAX_COMMAND_BYTES)?,
    )?;
    let mut groups = BTreeSet::new();
    let mut rest = commands.as_slice();
    while let (Some(kind), Some(size)) = (le32(rest, 0), le32(rest, 4)) {
        let size = usize::try_from(size).ok().filter(|size| *size >= 8)?;
        let command = rest.get(..size)?;
        if kind == LC_SEGMENT_64 {
            let sections = command.get(SEGMENT_HEADER_BYTES..).unwrap_or_default();
            for section in sections.as_chunks::<SECTION_BYTES>().0 {
                if section.starts_with(b"__entitlements\0")
                    && let Some(xml) = read_part(file, start, le32(section, 48), le32(section, 40))
                {
                    groups.extend(groups_of(&xml));
                }
            }
        } else if kind == LC_CODE_SIGNATURE
            && let Some(signature) = read_part(file, start, le32(command, 8), le32(command, 12))
            && let Some(xml) = signed_entitlements(&signature)
        {
            groups.extend(groups_of(xml));
        }
        rest = rest.get(size..)?;
    }
    Some(groups)
}

/// Find the entitlements in a code signature, which holds a table of (kind, offset) pairs.
fn signed_entitlements(signature: &[u8]) -> Option<&[u8]> {
    if be32(signature, 0)? != SIGNATURE_BE {
        return None;
    }
    let count = usize::try_from(be32(signature, 8)?).ok()?;
    signature
        .get(12..)?
        .as_chunks::<8>()
        .0
        .iter()
        .take(count)
        .find_map(|entry| {
            let blob = signature.get(usize::try_from(be32(entry, 4)?).ok()?..)?;
            let size = usize::try_from(be32(blob, 4)?).ok()?;
            (be32(blob, 0)? == ENTITLEMENTS_BE)
                .then(|| blob.get(8..size))
                .flatten()
        })
}

fn groups_of(xml: &[u8]) -> Vec<String> {
    let end = xml.iter().rposition(|byte| *byte != 0).map_or(0, |i| i + 1);
    let text = xml.get(..end).unwrap_or_default();
    let Ok(plist::Value::Dictionary(dict)) = plist::Value::from_reader_xml(text) else {
        return Vec::new();
    };
    dict.get("com.apple.security.application-groups")
        .and_then(plist::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|group| group.as_string().map(str::to_owned))
        .collect()
}

fn read_part(
    file: &mut (impl Read + Seek),
    start: u64,
    offset: Option<u32>,
    size: Option<u32>,
) -> Option<Vec<u8>> {
    let size = size.filter(|size| *size <= MAX_BLOB_BYTES)?;
    read_at(file, start.checked_add(u64::from(offset?))?, size)
}

fn read_at(file: &mut (impl Read + Seek), offset: u64, size: u32) -> Option<Vec<u8>> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.take(u64::from(size)).read_to_end(&mut bytes).ok()?;
    (bytes.len() == usize::try_from(size).ok()?).then_some(bytes)
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    let raw = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(raw.try_into().ok()?))
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    le32(bytes, at).map(u32::swap_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn xml(groups: &[&str]) -> Vec<u8> {
        let list = groups.join("</string><string>");
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict><key>com.apple.security.application-groups</key><array><string>{list}</string></array></dict></plist>"
        )
        .into_bytes()
    }

    fn words(values: &[usize]) -> Vec<u8> {
        let word = |v: &usize| u32::try_from(*v).unwrap_or(u32::MAX).to_le_bytes();
        values.iter().flat_map(word).collect()
    }

    fn big_words(values: &[usize]) -> Vec<u8> {
        let word = |v: &usize| u32::try_from(*v).unwrap_or(u32::MAX).to_be_bytes();
        values.iter().flat_map(word).collect()
    }

    fn header(command_bytes: usize) -> Vec<u8> {
        words(&[0xfeed_facf, 0x0100_0007, 3, 2, 1, command_bytes, 0, 0])
    }

    /// A program with the entitlements in a section, as Xcode builds it for the simulator.
    fn with_section(groups: &[&str]) -> Vec<u8> {
        let mut data = xml(groups);
        data.resize(data.len() + 5, 0);
        let mut out = header(152);
        out.extend(words(&[0x19, 152]));
        out.resize(32 + 72, 0);
        out.extend(b"__entitlements\0\0__TEXT\0\0\0\0\0\0\0\0\0\0");
        out.extend(words(&[0, 0, data.len(), 0, 184]));
        out.resize(184, 0);
        out.extend(data);
        out
    }

    fn with_signature(groups: &[&str]) -> Vec<u8> {
        let data = xml(groups);
        let mut blob = big_words(&[0xfade_0cc0, 28 + data.len(), 1, 5, 20]);
        blob.extend(big_words(&[0xfade_7171, 8 + data.len()]));
        blob.extend(data);
        let mut out = header(16);
        out.extend(words(&[0x1d, 16, 48, blob.len()]));
        out.extend(blob);
        out
    }

    fn read(program: Vec<u8>) -> Vec<String> {
        let groups = read_groups(&mut Cursor::new(program)).unwrap_or_default();
        groups.into_iter().collect()
    }

    #[test]
    fn reads_the_groups_from_a_section_a_signature_and_a_universal_program() {
        assert_eq!(
            read(with_section(&["group.b", "group.a"])),
            ["group.a", "group.b"]
        );
        assert_eq!(read(with_signature(&["group.c"])), ["group.c"]);
        let (first, second) = (with_section(&["group.a"]), with_signature(&["group.c"]));
        let mut fat = big_words(&[0xcafe_babe, 2]);
        fat.extend(big_words(&[7, 3, 48, first.len(), 0]));
        fat.extend(big_words(&[12, 0, 48 + first.len(), second.len(), 0]));
        fat.extend(first);
        fat.extend(second);
        assert_eq!(read(fat), ["group.a", "group.c"]);
    }

    #[test]
    fn damaged_programs_have_no_groups_and_do_not_crash() {
        for whole in [with_section(&["group.a"]), with_signature(&["group.a"])] {
            for len in 0..whole.len() {
                let cut = whole.get(..len).unwrap_or_default().to_vec();
                assert!(read(cut).len() <= 1);
            }
            for at in 0..whole.len().min(200) {
                let mut bad = whole.clone();
                if let Some(byte) = bad.get_mut(at) {
                    *byte = 0xff;
                }
                assert!(read(bad).len() <= 1);
            }
        }
        assert_eq!(read(b"#!/bin/sh\necho hello\n".to_vec()), [""; 0]);
    }
}
