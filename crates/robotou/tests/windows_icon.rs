#![cfg(all(windows, target_env = "msvc"))]

use std::path::Path;

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn rva_offset(bytes: &[u8], pe: usize, rva: u32) -> Option<usize> {
    let sections = u16_at(bytes, pe + 6) as usize;
    let optional_size = u16_at(bytes, pe + 20) as usize;
    let first = pe + 24 + optional_size;
    for index in 0..sections {
        let section = first + index * 40;
        let virtual_size = u32_at(bytes, section + 8);
        let virtual_address = u32_at(bytes, section + 12);
        let raw_size = u32_at(bytes, section + 16);
        let raw_at = u32_at(bytes, section + 20);
        let size = virtual_size.max(raw_size);
        if (virtual_address..virtual_address.saturating_add(size)).contains(&rva) {
            return Some((raw_at + rva - virtual_address) as usize);
        }
    }
    None
}

fn directory_entry(bytes: &[u8], root: usize, directory: usize, id: Option<u16>) -> Option<u32> {
    let named = u16_at(bytes, directory + 12) as usize;
    let ids = u16_at(bytes, directory + 14) as usize;
    (0..named + ids).find_map(|index| {
        let entry = directory + 16 + index * 8;
        let name = u32_at(bytes, entry);
        let matches = match id {
            Some(wanted) => name & 0x8000_0000 == 0 && name as u16 == wanted,
            None => true,
        };
        matches.then(|| u32_at(bytes, entry + 4)).map(|value| {
            if value & 0x8000_0000 != 0 {
                ((root as u32) + (value & 0x7fff_ffff)) | 0x8000_0000
            } else {
                (root as u32) + value
            }
        })
    })
}

fn has_group_icon_one(path: &Path) -> bool {
    let bytes = std::fs::read(path).unwrap();
    if bytes.get(..2) != Some(b"MZ") {
        return false;
    }
    let pe = u32_at(&bytes, 0x3c) as usize;
    if bytes.get(pe..pe + 4) != Some(b"PE\0\0") {
        return false;
    }
    let optional = pe + 24;
    let data_directories = match u16_at(&bytes, optional) {
        0x10b => optional + 96,
        0x20b => optional + 112,
        _ => return false,
    };
    let resource_rva = u32_at(&bytes, data_directories + 2 * 8);
    let Some(root) = rva_offset(&bytes, pe, resource_rva) else {
        return false;
    };
    let Some(types) = directory_entry(&bytes, root, root, Some(14)) else {
        return false;
    };
    let types = (types & 0x7fff_ffff) as usize;
    let Some(names) = directory_entry(&bytes, root, types, Some(1)) else {
        return false;
    };
    let names = (names & 0x7fff_ffff) as usize;
    directory_entry(&bytes, root, names, None).is_some()
}

#[test]
fn built_robotou_exe_contains_group_icon_one() {
    let exe = Path::new(env!("CARGO_BIN_EXE_robotou"));
    assert!(
        has_group_icon_one(exe),
        "missing RT_GROUP_ICON 1 in {}",
        exe.display()
    );
}
