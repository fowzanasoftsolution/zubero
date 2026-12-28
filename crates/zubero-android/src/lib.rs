//! Android boot image parsing, `bootconfig` encoding, sparse image (`simg`) unsparsing,
//! and ADB-over-vsock packet framing.

use std::fmt;

mod cpio;
mod ramdisk;
pub use cpio::{
    build_cpio_newc_archives, parse_cpio_newc_archives, CpioNewcArchive, CpioNewcEntry,
};
pub use ramdisk::{
    compress_lz4_legacy_ramdisk, decompress_lz4_legacy_ramdisk, is_lz4_legacy_ramdisk,
    prepare_lz4_legacy_ramdisk, prepare_ramdisk_cpio, repack_lz4_legacy_ramdisk, LZ4_LEGACY_MAGIC,
    ZUBERO_INIT_RC,
};

pub const BOOT_MAGIC: &[u8; 8] = b"ANDROID!";
pub const VENDOR_BOOT_MAGIC: &[u8; 8] = b"VNDRBOOT";
pub const SPARSE_HEADER_MAGIC: u32 = 0xED26_FF3A;
pub const CHUNK_TYPE_RAW: u16 = 0xCAC1;
pub const CHUNK_TYPE_FILL: u16 = 0xCAC2;
pub const CHUNK_TYPE_DONT_CARE: u16 = 0xCAC3;
pub const CHUNK_TYPE_CRC32: u16 = 0xCAC4;

/// Errors returned by Android image parsing utilities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AndroidError {
    BadMagic(&'static str),
    Truncated(&'static str),
    UnsupportedVersion(u32),
    InvalidChunk(u16),
    InvalidLz4(&'static str),
    InvalidCpio(&'static str),
    Io(String),
}

impl fmt::Display for AndroidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic(what) => write!(f, "invalid {what} magic bytes"),
            Self::Truncated(what) => write!(f, "truncated {what}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported boot header version: {v}"),
            Self::InvalidChunk(c) => write!(f, "invalid sparse chunk type: {c:#x}"),
            Self::InvalidLz4(what) => write!(f, "invalid legacy LZ4 ramdisk: {what}"),
            Self::InvalidCpio(what) => write!(f, "invalid cpio ramdisk: {what}"),
            Self::Io(msg) => write!(f, "I/O error: {msg}"),
        }
    }
}

impl std::error::Error for AndroidError {}

/// Parsed summary of an Android `boot.img` header (v0–v4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootImageHeader {
    pub header_version: u32,
    pub kernel_size: u32,
    pub ramdisk_size: u32,
    pub os_version: u32,
    pub header_size: u32,
    pub page_size: u32,
}

impl BootImageHeader {
    /// Parse a `boot.img` header from raw bytes.
    pub fn parse(data: &[u8]) -> Result<Self, AndroidError> {
        if data.len() < 44 {
            return Err(AndroidError::Truncated("boot.img header"));
        }
        if &data[0..8] != BOOT_MAGIC {
            return Err(AndroidError::BadMagic("boot.img"));
        }
        let kernel_size = u32::from_le_bytes(data[8..12].try_into().unwrap());
        let ramdisk_size = u32::from_le_bytes(data[12..16].try_into().unwrap());
        let os_version = u32::from_le_bytes(data[16..20].try_into().unwrap());
        let header_size = u32::from_le_bytes(data[20..24].try_into().unwrap());
        let header_version = u32::from_le_bytes(data[40..44].try_into().unwrap());
        if header_version > 4 {
            return Err(AndroidError::UnsupportedVersion(header_version));
        }
        // v3/v4 mandate a fixed 4096-byte page size.
        let page_size = if header_version >= 3 {
            4096
        } else {
            u32::from_le_bytes(data[36..40].try_into().unwrap()).max(2048)
        };
        Ok(Self {
            header_version,
            kernel_size,
            ramdisk_size,
            os_version,
            header_size,
            page_size,
        })
    }

    /// Decode `(major, minor, patch)` from Android packed `os_version`.
    pub fn android_release(&self) -> (u32, u32, u32) {
        let ver = self.os_version >> 11;
        ((ver >> 14) & 0x7F, (ver >> 7) & 0x7F, ver & 0x7F)
    }

    /// Extract `(kernel_slice, ramdisk_slice)` from a full `boot.img` buffer (v0–v4).
    pub fn extract_payloads<'a>(
        &self,
        data: &'a [u8],
    ) -> Result<(&'a [u8], &'a [u8]), AndroidError> {
        let align = |n: usize, p: usize| n.div_ceil(p) * p;
        let p = self.page_size as usize;
        let kernel_off = p;
        let kernel_end = kernel_off + self.kernel_size as usize;
        if kernel_end > data.len() {
            return Err(AndroidError::Truncated("boot.img kernel payload"));
        }
        let ramdisk_off = kernel_off + align(self.kernel_size as usize, p);
        let ramdisk_end = ramdisk_off + self.ramdisk_size as usize;
        if ramdisk_end > data.len() {
            return Err(AndroidError::Truncated("boot.img ramdisk payload"));
        }
        Ok((
            &data[kernel_off..kernel_end],
            &data[ramdisk_off..ramdisk_end],
        ))
    }
}

/// Linux x86_64 `bzImage` setup header magic (`"HdrS"`).
pub const BZIMAGE_HDRS_MAGIC: u32 = 0x5372_6448;

/// Parsed Linux x86_64 `bzImage` metadata and protected-mode payload offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BzImageInfo {
    pub setup_sects: u8,
    pub version: u16,
    pub payload_offset: usize,
    pub payload_size: usize,
    pub pref_address: u64,
    pub init_size: u32,
}

impl BzImageInfo {
    /// Parse a Linux x86_64 `bzImage` buffer and locate its protected-mode kernel payload.
    pub fn parse(data: &[u8]) -> Result<Self, AndroidError> {
        if data.len() < 0x264 {
            return Err(AndroidError::Truncated("bzImage setup header"));
        }
        let magic = u32::from_le_bytes(data[0x202..0x206].try_into().unwrap());
        if magic != BZIMAGE_HDRS_MAGIC {
            return Err(AndroidError::BadMagic("bzImage (HdrS)"));
        }
        let setup_sects = if data[0x1F1] == 0 { 4 } else { data[0x1F1] };
        let version = u16::from_le_bytes(data[0x206..0x208].try_into().unwrap());
        let pref_address = u64::from_le_bytes(data[0x258..0x260].try_into().unwrap());
        let init_size = u32::from_le_bytes(data[0x260..0x264].try_into().unwrap());
        let payload_offset = (setup_sects as usize + 1) * 512;
        if payload_offset > data.len() {
            return Err(AndroidError::Truncated("bzImage kernel payload"));
        }
        Ok(Self {
            setup_sects,
            version,
            payload_offset,
            payload_size: data.len() - payload_offset,
            pref_address,
            init_size,
        })
    }

    /// Return the slice containing the protected-mode / 64-bit kernel payload.
    pub fn payload<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        &data[self.payload_offset..self.payload_offset + self.payload_size]
    }
}

/// Parsed summary of an Android `vendor_boot.img` header (v3–v4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorBootHeader {
    pub header_version: u32,
    pub page_size: u32,
    pub vendor_ramdisk_size: u32,
    pub dtb_size: u32,
    pub cmdline: String,
}

impl VendorBootHeader {
    pub fn parse(data: &[u8]) -> Result<Self, AndroidError> {
        if data.len() < 2112 {
            return Err(AndroidError::Truncated("vendor_boot.img header"));
        }
        if &data[0..8] != VENDOR_BOOT_MAGIC {
            return Err(AndroidError::BadMagic("vendor_boot.img"));
        }
        let header_version = u32::from_le_bytes(data[8..12].try_into().unwrap());
        let page_size = u32::from_le_bytes(data[12..16].try_into().unwrap());
        let vendor_ramdisk_size = u32::from_le_bytes(data[24..28].try_into().unwrap());
        let cmdline_end = data[28..2076].iter().position(|&b| b == 0).unwrap_or(2048);
        let cmdline = String::from_utf8_lossy(&data[28..28 + cmdline_end]).into_owned();
        let dtb_size = u32::from_le_bytes(data[2100..2104].try_into().unwrap());
        Ok(Self {
            header_version,
            page_size,
            vendor_ramdisk_size,
            dtb_size,
            cmdline,
        })
    }
}

/// Build an Android/Linux `bootconfig` payload with the required `#BOOTCONFIG\n` trailer.
pub fn build_bootconfig(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut body = String::new();
    for (k, v) in entries {
        body.push_str(k);
        body.push_str(" = ");
        body.push_str(v);
        body.push('\n');
    }
    let mut out = body.into_bytes();
    let size = out.len() as u32;
    let checksum = out.iter().fold(0u32, |acc, &b| acc.wrapping_add(b as u32));
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(b"#BOOTCONFIG\n");
    out
}

/// Unsparse an Android sparse image (`simg`) into a flat raw byte vector.
pub fn unsparse_image(sparse: &[u8]) -> Result<Vec<u8>, AndroidError> {
    if sparse.len() < 28 {
        return Err(AndroidError::Truncated("sparse image header"));
    }
    let magic = u32::from_le_bytes(sparse[0..4].try_into().unwrap());
    if magic != SPARSE_HEADER_MAGIC {
        return Err(AndroidError::BadMagic("sparse image"));
    }
    let file_hdr_sz = u16::from_le_bytes(sparse[8..10].try_into().unwrap()) as usize;
    let chunk_hdr_sz = u16::from_le_bytes(sparse[10..12].try_into().unwrap()) as usize;
    let blk_sz = u32::from_le_bytes(sparse[12..16].try_into().unwrap()) as usize;
    let total_blks = u32::from_le_bytes(sparse[16..20].try_into().unwrap()) as usize;
    let total_chunks = u32::from_le_bytes(sparse[20..24].try_into().unwrap()) as usize;

    let mut out = Vec::with_capacity(blk_sz * total_blks);
    let mut pos = file_hdr_sz;
    for _ in 0..total_chunks {
        if pos + chunk_hdr_sz > sparse.len() {
            return Err(AndroidError::Truncated("sparse chunk header"));
        }
        let chunk_type = u16::from_le_bytes(sparse[pos..pos + 2].try_into().unwrap());
        let chunk_sz = u32::from_le_bytes(sparse[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let total_sz = u32::from_le_bytes(sparse[pos + 8..pos + 12].try_into().unwrap()) as usize;
        let payload_start = pos + chunk_hdr_sz;
        let payload_end = pos + total_sz;
        if payload_end > sparse.len() {
            return Err(AndroidError::Truncated("sparse chunk payload"));
        }
        match chunk_type {
            CHUNK_TYPE_RAW => {
                out.extend_from_slice(&sparse[payload_start..payload_end]);
            }
            CHUNK_TYPE_FILL => {
                if payload_end - payload_start < 4 {
                    return Err(AndroidError::Truncated("FILL chunk word"));
                }
                let word = &sparse[payload_start..payload_start + 4];
                let bytes_len = chunk_sz * blk_sz;
                for _ in 0..(bytes_len / 4) {
                    out.extend_from_slice(word);
                }
            }
            CHUNK_TYPE_DONT_CARE => {
                out.resize(out.len() + chunk_sz * blk_sz, 0);
            }
            CHUNK_TYPE_CRC32 => {
                // Skip CRC32 payload block.
            }
            other => return Err(AndroidError::InvalidChunk(other)),
        }
        pos = payload_end;
    }
    Ok(out)
}

/// Stream-unsparse a multi-GB Android sparse image (`simg`) directly from `src` to `dst`
/// using a fixed 64 KiB buffer without loading the image into RAM. Returns total raw bytes written.
pub fn unsparse_to_file(src: &std::path::Path, dst: &std::path::Path) -> Result<u64, AndroidError> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut reader = std::fs::File::open(src).map_err(|e| AndroidError::Io(e.to_string()))?;
    let mut writer = std::fs::File::create(dst).map_err(|e| AndroidError::Io(e.to_string()))?;
    let mut hdr = [0u8; 28];
    reader
        .read_exact(&mut hdr)
        .map_err(|_| AndroidError::Truncated("sparse image header"))?;
    let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
    if magic != SPARSE_HEADER_MAGIC {
        return Err(AndroidError::BadMagic("sparse image"));
    }
    let file_hdr_sz = u16::from_le_bytes(hdr[8..10].try_into().unwrap()) as u64;
    let chunk_hdr_sz = u16::from_le_bytes(hdr[10..12].try_into().unwrap()) as u64;
    let blk_sz = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as u64;
    let total_blks = u32::from_le_bytes(hdr[16..20].try_into().unwrap()) as u64;
    let total_chunks = u32::from_le_bytes(hdr[20..24].try_into().unwrap());
    let expected_len = blk_sz * total_blks;

    if file_hdr_sz > 28 {
        reader
            .seek(SeekFrom::Start(file_hdr_sz))
            .map_err(|e| AndroidError::Io(e.to_string()))?;
    }
    let mut buf = vec![0u8; 64 * 1024];
    for _ in 0..total_chunks {
        let mut ch = [0u8; 12];
        reader
            .read_exact(&mut ch)
            .map_err(|_| AndroidError::Truncated("sparse chunk header"))?;
        if chunk_hdr_sz > 12 {
            reader
                .seek(SeekFrom::Current((chunk_hdr_sz - 12) as i64))
                .map_err(|e| AndroidError::Io(e.to_string()))?;
        }
        let chunk_type = u16::from_le_bytes(ch[0..2].try_into().unwrap());
        let chunk_sz = u32::from_le_bytes(ch[4..8].try_into().unwrap()) as u64;
        let total_sz = u32::from_le_bytes(ch[8..12].try_into().unwrap()) as u64;
        let payload_len = total_sz.saturating_sub(chunk_hdr_sz);
        match chunk_type {
            CHUNK_TYPE_RAW => {
                let mut rem = payload_len;
                while rem > 0 {
                    let take = (rem as usize).min(buf.len());
                    reader
                        .read_exact(&mut buf[..take])
                        .map_err(|_| AndroidError::Truncated("sparse RAW payload"))?;
                    writer
                        .write_all(&buf[..take])
                        .map_err(|e| AndroidError::Io(e.to_string()))?;
                    rem -= take as u64;
                }
            }
            CHUNK_TYPE_FILL => {
                let mut word = [0u8; 4];
                reader
                    .read_exact(&mut word)
                    .map_err(|_| AndroidError::Truncated("FILL chunk word"))?;
                for chunk in buf.as_chunks_mut::<4>().0 {
                    chunk.copy_from_slice(&word);
                }
                let mut rem = chunk_sz * blk_sz;
                while rem > 0 {
                    let take = (rem as usize).min(buf.len());
                    writer
                        .write_all(&buf[..take])
                        .map_err(|e| AndroidError::Io(e.to_string()))?;
                    rem -= take as u64;
                }
            }
            CHUNK_TYPE_DONT_CARE => {
                writer
                    .seek(SeekFrom::Current((chunk_sz * blk_sz) as i64))
                    .map_err(|e| AndroidError::Io(e.to_string()))?;
            }
            CHUNK_TYPE_CRC32 => {
                reader
                    .seek(SeekFrom::Current(payload_len as i64))
                    .map_err(|e| AndroidError::Io(e.to_string()))?;
            }
            other => return Err(AndroidError::InvalidChunk(other)),
        }
    }
    writer
        .set_len(expected_len)
        .map_err(|e| AndroidError::Io(e.to_string()))?;
    writer
        .flush()
        .map_err(|e| AndroidError::Io(e.to_string()))?;
    Ok(expected_len)
}

/// ADB protocol packet header for ADB-over-`vsock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdbPacketHeader {
    pub command: u32,
    pub arg0: u32,
    pub arg1: u32,
    pub data_length: u32,
    pub data_check: u32,
    pub magic: u32,
}

impl AdbPacketHeader {
    pub fn new(command: u32, arg0: u32, arg1: u32, payload: &[u8]) -> Self {
        let data_check = payload
            .iter()
            .fold(0u32, |acc, &b| acc.wrapping_add(b as u32));
        Self {
            command,
            arg0,
            arg1,
            data_length: payload.len() as u32,
            data_check,
            magic: command ^ 0xFFFF_FFFF,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.magic == (self.command ^ 0xFFFF_FFFF)
    }

    /// Encode as the 24-byte ADB wire header.
    pub fn to_bytes(self) -> [u8; 24] {
        let mut b = [0u8; 24];
        b[0..4].copy_from_slice(&self.command.to_le_bytes());
        b[4..8].copy_from_slice(&self.arg0.to_le_bytes());
        b[8..12].copy_from_slice(&self.arg1.to_le_bytes());
        b[12..16].copy_from_slice(&self.data_length.to_le_bytes());
        b[16..20].copy_from_slice(&self.data_check.to_le_bytes());
        b[20..24].copy_from_slice(&self.magic.to_le_bytes());
        b
    }

    /// Decode a 24-byte ADB wire header.
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < 24 {
            return None;
        }
        Some(Self {
            command: u32::from_le_bytes(b[0..4].try_into().unwrap()),
            arg0: u32::from_le_bytes(b[4..8].try_into().unwrap()),
            arg1: u32::from_le_bytes(b[8..12].try_into().unwrap()),
            data_length: u32::from_le_bytes(b[12..16].try_into().unwrap()),
            data_check: u32::from_le_bytes(b[16..20].try_into().unwrap()),
            magic: u32::from_le_bytes(b[20..24].try_into().unwrap()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_boot_v4_header() {
        let mut img = vec![0u8; 64];
        img[0..8].copy_from_slice(BOOT_MAGIC);
        img[8..12].copy_from_slice(&1024u32.to_le_bytes()); // kernel_size
        img[12..16].copy_from_slice(&512u32.to_le_bytes()); // ramdisk_size
        let os_ver = (15u32 << 25) | (1u32 << 18); // Android 15.1.0
        img[16..20].copy_from_slice(&os_ver.to_le_bytes());
        img[20..24].copy_from_slice(&1584u32.to_le_bytes());
        img[40..44].copy_from_slice(&4u32.to_le_bytes());
        let hdr = BootImageHeader::parse(&img).unwrap();
        assert_eq!(hdr.header_version, 4);
        assert_eq!(hdr.kernel_size, 1024);
        assert_eq!(hdr.page_size, 4096);
        assert_eq!(hdr.android_release(), (15, 1, 0));
    }

    #[test]
    fn bootconfig_has_trailer() {
        let cfg = build_bootconfig(&[
            ("androidboot.hardware", "zubero"),
            ("androidboot.console", "hvc0"),
        ]);
        assert!(cfg.ends_with(b"#BOOTCONFIG\n"));
        assert!(cfg.windows(b"zubero".len()).any(|w| w == b"zubero"));
    }

    #[test]
    fn unsparse_raw_fill_and_dont_care() {
        let mut simg = Vec::new();
        // 28-byte sparse header: blk_sz=4, total_blks=4, total_chunks=3
        simg.extend_from_slice(&SPARSE_HEADER_MAGIC.to_le_bytes());
        simg.extend_from_slice(&1u16.to_le_bytes()); // major
        simg.extend_from_slice(&0u16.to_le_bytes()); // minor
        simg.extend_from_slice(&28u16.to_le_bytes()); // file_hdr_sz
        simg.extend_from_slice(&12u16.to_le_bytes()); // chunk_hdr_sz
        simg.extend_from_slice(&4u32.to_le_bytes()); // blk_sz
        simg.extend_from_slice(&4u32.to_le_bytes()); // total_blks
        simg.extend_from_slice(&3u32.to_le_bytes()); // total_chunks
        simg.extend_from_slice(&0u32.to_le_bytes()); // checksum
                                                     // RAW chunk (1 block = 4 bytes)
        simg.extend_from_slice(&CHUNK_TYPE_RAW.to_le_bytes());
        simg.extend_from_slice(&0u16.to_le_bytes());
        simg.extend_from_slice(&1u32.to_le_bytes());
        simg.extend_from_slice(&16u32.to_le_bytes());
        simg.extend_from_slice(&[1, 2, 3, 4]);
        // FILL chunk (2 blocks filled with 0xAA)
        simg.extend_from_slice(&CHUNK_TYPE_FILL.to_le_bytes());
        simg.extend_from_slice(&0u16.to_le_bytes());
        simg.extend_from_slice(&2u32.to_le_bytes());
        simg.extend_from_slice(&16u32.to_le_bytes());
        simg.extend_from_slice(&[0xAA, 0xAA, 0xAA, 0xAA]);
        // DONT_CARE chunk (1 block = zeros)
        simg.extend_from_slice(&CHUNK_TYPE_DONT_CARE.to_le_bytes());
        simg.extend_from_slice(&0u16.to_le_bytes());
        simg.extend_from_slice(&1u32.to_le_bytes());
        simg.extend_from_slice(&12u32.to_le_bytes());

        let raw = unsparse_image(&simg).unwrap();
        assert_eq!(raw.len(), 16);
        assert_eq!(&raw[0..4], &[1, 2, 3, 4]);
        assert_eq!(&raw[4..12], &[0xAA; 8]);
        assert_eq!(&raw[12..16], &[0; 4]);
    }

    #[test]
    fn parse_bzimage_and_extract_boot_payloads() {
        let mut bz = vec![0u8; 4096];
        bz[0x1F1] = 2; // 2 setup sectors -> payload at (2+1)*512 = 1536
        bz[0x202..0x206].copy_from_slice(&BZIMAGE_HDRS_MAGIC.to_le_bytes());
        bz[0x206..0x208].copy_from_slice(&0x020Fu16.to_le_bytes());
        bz[0x258..0x260].copy_from_slice(&0x10_0000u64.to_le_bytes());
        bz[1536..1540].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let info = BzImageInfo::parse(&bz).unwrap();
        assert_eq!(info.payload_offset, 1536);
        assert_eq!(&info.payload(&bz)[0..4], &[0xDE, 0xAD, 0xBE, 0xEF]);

        let mut boot = vec![0u8; 4096 * 3];
        boot[0..8].copy_from_slice(BOOT_MAGIC);
        boot[8..12].copy_from_slice(&4u32.to_le_bytes()); // kernel_size
        boot[12..16].copy_from_slice(&3u32.to_le_bytes()); // ramdisk_size
        boot[40..44].copy_from_slice(&4u32.to_le_bytes()); // v4 => page_size = 4096
        boot[4096..4100].copy_from_slice(b"KRNL");
        boot[8192..8195].copy_from_slice(b"RMD");
        let hdr = BootImageHeader::parse(&boot).unwrap();
        let (k, r) = hdr.extract_payloads(&boot).unwrap();
        assert_eq!(k, b"KRNL");
        assert_eq!(r, b"RMD");
    }

    #[test]
    fn adb_packet_header_roundtrip() {
        let hdr = AdbPacketHeader::new(0x4E58_4E43, 0x0100_0000, 4096, b"host::zubero");
        assert!(hdr.is_valid());
        assert_eq!(AdbPacketHeader::from_bytes(&hdr.to_bytes()), Some(hdr));
    }
}
