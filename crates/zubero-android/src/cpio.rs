//! Minimal reader/writer for concatenated Android `newc` (`070701`) cpio
//! archives such as the ones inside an Android `ramdisk.img`.

use crate::AndroidError;

const NEWC_MAGIC: &[u8; 6] = b"070701";
const NEWC_CRC_MAGIC: &[u8; 6] = b"070702";
const NEWC_HEADER_LEN: usize = 110;
const TRAILER_NAME: &str = "TRAILER!!!";

/// One filesystem entry inside a `newc` cpio archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpioNewcEntry {
    pub ino: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub mtime: u32,
    pub devmajor: u32,
    pub devminor: u32,
    pub rdevmajor: u32,
    pub rdevminor: u32,
    pub name: String,
    pub data: Vec<u8>,
}

/// A single cpio archive. One ramdisk can contain several concatenated
/// archives (Android's stock ramdisk has a root archive followed by the
/// `first_stage_ramdisk` modules archive).
pub type CpioNewcArchive = Vec<CpioNewcEntry>;

fn parse_hex_u32(field: &[u8]) -> Result<u32, AndroidError> {
    let text = std::str::from_utf8(field).map_err(|_| AndroidError::InvalidCpio("hex field"))?;
    u32::from_str_radix(text.trim(), 16).map_err(|_| AndroidError::InvalidCpio("hex field"))
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// Parse all concatenated `newc` cpio archives from `data`.
///
/// Zero padding between archives and at the end of the image is ignored.
/// Trailer entries are validated and omitted from the returned entry lists.
pub fn parse_cpio_newc_archives(data: &[u8]) -> Result<Vec<CpioNewcArchive>, AndroidError> {
    let mut archives = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        // Skip leading/inter-archive/trailing NUL padding.
        while pos < data.len() && data[pos] == 0 {
            pos += 1;
        }
        if pos >= data.len() {
            break;
        }
        let mut entries = Vec::new();
        let mut saw_trailer = false;
        while pos < data.len() {
            if data.len() - pos < NEWC_HEADER_LEN {
                return Err(AndroidError::Truncated("cpio newc header"));
            }
            let magic = &data[pos..pos + 6];
            if magic != NEWC_MAGIC && magic != NEWC_CRC_MAGIC {
                return Err(AndroidError::InvalidCpio("newc magic"));
            }
            let field = |idx: usize| -> Result<u32, AndroidError> {
                let start = pos + 6 + idx * 8;
                parse_hex_u32(&data[start..start + 8])
            };
            let ino = field(0)?;
            let mode = field(1)?;
            let uid = field(2)?;
            let gid = field(3)?;
            let nlink = field(4)?;
            let mtime = field(5)?;
            let filesize = field(6)? as usize;
            let devmajor = field(7)?;
            let devminor = field(8)?;
            let rdevmajor = field(9)?;
            let rdevminor = field(10)?;
            let namesize = field(11)? as usize;
            let _check = field(12)?;
            if namesize == 0 {
                return Err(AndroidError::InvalidCpio("zero cpio name size"));
            }
            let name_start = pos + NEWC_HEADER_LEN;
            let name_end = name_start
                .checked_add(namesize)
                .ok_or(AndroidError::InvalidCpio("cpio name overflow"))?;
            if name_end > data.len() {
                return Err(AndroidError::Truncated("cpio newc name"));
            }
            let raw_name = &data[name_start..name_start + namesize];
            let name_bytes = raw_name
                .strip_suffix(&[0])
                .ok_or(AndroidError::InvalidCpio("unterminated cpio name"))?;
            let name = std::str::from_utf8(name_bytes)
                .map_err(|_| AndroidError::InvalidCpio("cpio name utf8"))?
                .to_string();
            let data_start = align4(name_end);
            let data_end = data_start
                .checked_add(filesize)
                .ok_or(AndroidError::InvalidCpio("cpio data overflow"))?;
            if data_end > data.len() {
                return Err(AndroidError::Truncated("cpio newc payload"));
            }
            let payload = data[data_start..data_end].to_vec();
            pos = align4(data_end);
            if name == TRAILER_NAME {
                saw_trailer = true;
                break;
            }
            entries.push(CpioNewcEntry {
                ino,
                mode,
                uid,
                gid,
                nlink,
                mtime,
                devmajor,
                devminor,
                rdevmajor,
                rdevminor,
                name,
                data: payload,
            });
        }
        if !saw_trailer {
            return Err(AndroidError::Truncated("cpio newc trailer"));
        }
        archives.push(entries);
    }
    if archives.is_empty() {
        return Err(AndroidError::InvalidCpio("empty cpio image"));
    }
    Ok(archives)
}

fn push_hex8(out: &mut Vec<u8>, value: u32) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for shift in (0..8).rev() {
        out.push(HEX[((value >> (shift * 4)) & 0xF) as usize]);
    }
}

fn write_entry(out: &mut Vec<u8>, entry: &CpioNewcEntry, ino: u32) -> Result<(), AndroidError> {
    let name = entry.name.as_bytes();
    if name.is_empty() || name.contains(&0) {
        return Err(AndroidError::InvalidCpio("invalid cpio entry name"));
    }
    let namesize = name
        .len()
        .checked_add(1)
        .ok_or(AndroidError::InvalidCpio("cpio name overflow"))?;
    if namesize > u32::MAX as usize || entry.data.len() > u32::MAX as usize {
        return Err(AndroidError::InvalidCpio("cpio field overflow"));
    }
    out.extend_from_slice(NEWC_MAGIC);
    for field in [
        ino,
        entry.mode,
        entry.uid,
        entry.gid,
        entry.nlink,
        entry.mtime,
        entry.data.len() as u32,
        entry.devmajor,
        entry.devminor,
        entry.rdevmajor,
        entry.rdevminor,
        namesize as u32,
        0,
    ] {
        push_hex8(out, field);
    }
    out.extend_from_slice(name);
    out.push(0);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    out.extend_from_slice(&entry.data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    Ok(())
}

/// Serialize one or more cpio `newc` archives back-to-back.
///
/// Inode numbers are normalized to a sequential `0x300000` sequence per archive
/// (matching the layout produced by Android's ramdisk tooling) and each archive
/// is terminated with a `TRAILER!!!` entry.
pub fn build_cpio_newc_archives(archives: &[CpioNewcArchive]) -> Result<Vec<u8>, AndroidError> {
    if archives.is_empty() {
        return Err(AndroidError::InvalidCpio("empty cpio image"));
    }
    let mut out = Vec::new();
    for archive in archives {
        let mut next_ino = 0x0030_0000u32;
        for entry in archive {
            write_entry(&mut out, entry, next_ino)?;
            next_ino = next_ino
                .checked_add(1)
                .ok_or(AndroidError::InvalidCpio("cpio inode overflow"))?;
        }
        let trailer = CpioNewcEntry {
            ino: 0,
            mode: 0o755,
            uid: 0,
            gid: 0,
            nlink: 1,
            mtime: 0,
            devmajor: 0,
            devminor: 0,
            rdevmajor: 0,
            rdevminor: 0,
            name: TRAILER_NAME.to_string(),
            data: Vec::new(),
        };
        write_entry(&mut out, &trailer, next_ino)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, data: &[u8]) -> CpioNewcEntry {
        CpioNewcEntry {
            ino: 0,
            mode: 0o100644,
            uid: 0,
            gid: 0,
            nlink: 1,
            mtime: 0,
            devmajor: 0,
            devminor: 0,
            rdevmajor: 0,
            rdevminor: 0,
            name: name.to_string(),
            data: data.to_vec(),
        }
    }

    #[test]
    fn concatenated_archives_roundtrip() {
        let archives = vec![
            vec![
                entry("init.ranchu.rc", b"on early-init\n"),
                entry("dev", b""),
            ],
            vec![entry(
                "first_stage_ramdisk/fstab.ranchu",
                b"system /system\n",
            )],
        ];
        let raw = build_cpio_newc_archives(&archives).unwrap();
        let parsed = parse_cpio_newc_archives(&raw).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0][0].name, "init.ranchu.rc");
        assert_eq!(parsed[0][0].ino, 0x300000);
        assert_eq!(parsed[1][0].name, "first_stage_ramdisk/fstab.ranchu");
        assert_eq!(parsed[1][0].ino, 0x300000);
        let rebuilt = build_cpio_newc_archives(&parsed).unwrap();
        assert_eq!(raw, rebuilt);
    }

    #[test]
    fn rejects_invalid_magic_and_truncation() {
        assert!(parse_cpio_newc_archives(b"not cpio").is_err());
        let raw = build_cpio_newc_archives(&[vec![entry("a", b"hello")]]).unwrap();
        assert!(parse_cpio_newc_archives(&raw[..raw.len() - 20]).is_err());
    }
}
