//! Bounded container metadata only; actual engines decide content readability.
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

// MS-CFB header, DIFAT, and root directory sibling tree:
// https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-cfb/05060311-bfce-4b12-874d-71fd4ce63aea
// https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-cfb/60fe8611-66c3-496b-b70d-a504c94c9ace
pub(super) fn has_xls_workbook(path: &Path) -> bool {
    workbook_directory(path).unwrap_or(false)
}

fn number(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn sector(file: &mut File, id: u32, size: usize, count: u64) -> Option<Vec<u8>> {
    if id as u64 >= count || id >= 0xffff_fffa {
        return None;
    }
    file.seek(SeekFrom::Start((id as u64 + 1) * size as u64)).ok()?;
    let mut bytes = vec![0u8; size];
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn workbook_directory(path: &Path) -> Option<bool> {
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let mut header = [0u8; 512];
    file.read_exact(&mut header).ok()?;
    if header[..8] != [0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1] || header[28..30] != [0xfe, 0xff] {
        return None;
    }
    let size = match (
        u16::from_le_bytes([header[26], header[27]]),
        u16::from_le_bytes([header[30], header[31]]),
    ) {
        (3, 9) => 512,
        (4, 12) => 4096,
        _ => return None,
    };
    let count = length.checked_div(size as u64)?.checked_sub(1)?;
    let fat_count = number(&header, 44)? as usize;
    if fat_count == 0 || fat_count as u64 > count {
        return None;
    }
    let mut fat_ids: Vec<u32> = header[76..]
        .chunks_exact(4)
        .filter_map(|entry| number(entry, 0))
        .filter(|id| *id < 0xffff_fffa)
        .take(fat_count)
        .collect();
    let mut difat = number(&header, 68)?;
    let mut seen = HashSet::new();
    while fat_ids.len() < fat_count {
        if !seen.insert(difat) {
            return None;
        }
        let page = sector(&mut file, difat, size, count)?;
        for entry in page[..size - 4].chunks_exact(4) {
            let id = number(entry, 0)?;
            if id < 0xffff_fffa && fat_ids.len() < fat_count {
                fat_ids.push(id);
            }
        }
        difat = number(&page, size - 4)?;
    }
    let mut directory = number(&header, 48)?;
    let mut bytes = Vec::new();
    seen.clear();
    while directory != 0xffff_fffe {
        if !seen.insert(directory) || bytes.len() + size > 8 * 1024 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&sector(&mut file, directory, size, count)?);
        let entries_per_fat = size / 4;
        let fat = *fat_ids.get(directory as usize / entries_per_fat)?;
        let page = sector(&mut file, fat, size, count)?;
        directory = number(&page, (directory as usize % entries_per_fat) * 4)?;
    }
    let entry = |id: u32| -> Option<&[u8]> {
        let start = (id as usize).checked_mul(128)?;
        bytes.get(start..start.checked_add(128)?)
    };
    let root = entry(0)?;
    if root[66] != 5 {
        return None;
    }
    let mut pending = vec![number(root, 76)?];
    seen.clear();
    while let Some(id) = pending.pop() {
        if id == 0xffff_ffff {
            continue;
        }
        if !seen.insert(id) {
            return None;
        }
        let item = entry(id)?;
        let length = u16::from_le_bytes([item[64], item[65]]) as usize;
        if item[66] == 2 && (2..=64).contains(&length) && length.is_multiple_of(2) {
            let name: Vec<u16> = item[..length - 2]
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            let name = String::from_utf16(&name).ok()?;
            if name.eq_ignore_ascii_case("Workbook") || name.eq_ignore_ascii_case("Book") {
                return Some(true);
            }
        }
        // Root siblings only: embedded workbooks do not define an outer Word/PPT file.
        pending.extend([number(item, 68)?, number(item, 72)?]);
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actual_xls_has_a_root_workbook_stream_and_a_directory_cycle_is_bounded() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sample.xls");
        let mut bytes = include_bytes!("../../aionui-app/tests/fixtures/file-processing/normal.xls").to_vec();
        std::fs::write(&path, &bytes).unwrap();
        assert!(has_xls_workbook(&path));
        let dir = number(&bytes, 48).unwrap() as usize;
        let fat = number(&bytes, 76).unwrap() as usize;
        let offset = (fat + 1) * 512 + dir * 4;
        bytes[offset..offset + 4].copy_from_slice(&(dir as u32).to_le_bytes());
        std::fs::write(&path, bytes).unwrap();
        assert!(!has_xls_workbook(&path));
    }

    #[test]
    fn nested_workbook_stream_does_not_turn_outer_word_storage_into_xls() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("embedded.xls");
        let mut bytes = vec![0u8; 1536];
        bytes[..8].copy_from_slice(&[0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1]);
        bytes[26..28].copy_from_slice(&3u16.to_le_bytes());
        bytes[28..30].copy_from_slice(&[0xfe, 0xff]);
        bytes[30..32].copy_from_slice(&9u16.to_le_bytes());
        bytes[44..48].copy_from_slice(&1u32.to_le_bytes());
        bytes[48..52].copy_from_slice(&1u32.to_le_bytes());
        bytes[76..80].copy_from_slice(&0u32.to_le_bytes());
        bytes[516..520].copy_from_slice(&0xffff_fffeu32.to_le_bytes());
        for (index, name, kind, child) in [
            (0, "Root Entry", 5, 1u32),
            (1, "ObjectPool", 1, 2),
            (2, "Workbook", 2, 0xffff_ffff),
        ] {
            let base = 1024 + index * 128;
            for (offset, word) in name.encode_utf16().chain([0]).enumerate() {
                bytes[base + offset * 2..base + offset * 2 + 2].copy_from_slice(&word.to_le_bytes());
            }
            bytes[base + 64..base + 66].copy_from_slice(&(((name.len() + 1) * 2) as u16).to_le_bytes());
            bytes[base + 66] = kind;
            bytes[base + 68..base + 72].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
            bytes[base + 72..base + 76].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
            bytes[base + 76..base + 80].copy_from_slice(&child.to_le_bytes());
        }
        std::fs::write(&path, bytes).unwrap();
        assert!(!has_xls_workbook(&path));
    }
}
