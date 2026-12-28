//! Host-side handling for Android's legacy `lz4 -l` ramdisk format.
//!
//! Android `ramdisk.img` files are often concatenations of independent legacy
//! LZ4 frames (for example, the main root cpio archive followed by the
//! `first_stage_ramdisk`/modules archive). Linux's initramfs unpacker does not
//! reliably reset its legacy LZ4 decoder between frames, which shifts later
//! payloads such as `/init` and corrupts the initramfs. Decompress every frame
//! on the host and pass the concatenated cpio archives to the guest instead.

use crate::cpio::{build_cpio_newc_archives, parse_cpio_newc_archives, CpioNewcEntry};
use crate::AndroidError;

/// Compatibility early-init fragment written to `/init.ranchu.rc` in the
/// prepared ramdisk. Second-stage Android init loads
/// `/vendor/etc/init/hw/init.ranchu.rc` instead, so image-specific early-init
/// policy must live in the vendor image.
pub const ZUBERO_INIT_RC: &[u8] = b"on early-init\n    setprop service.sf.prime_shader_cache 0\n";

/// Little-endian magic of a legacy LZ4 frame (`lz4 -l`).
pub const LZ4_LEGACY_MAGIC: u32 = 0x184C_2102;
/// Legacy LZ4 blocks decompress to at most 8 MiB.
const LZ4_LEGACY_BLOCK_MAX: usize = 8 * 1024 * 1024;

/// Return true if `data` begins with a legacy LZ4 frame header.
pub fn is_lz4_legacy_ramdisk(data: &[u8]) -> bool {
    data.len() >= 4 && u32::from_le_bytes(data[0..4].try_into().unwrap()) == LZ4_LEGACY_MAGIC
}

/// Decompress all concatenated legacy LZ4 frames into a single byte stream.
/// Non-LZ4 inputs, malformed blocks, and truncated frames are rejected.
pub fn decompress_lz4_legacy_ramdisk(data: &[u8]) -> Result<Vec<u8>, AndroidError> {
    if !is_lz4_legacy_ramdisk(data) {
        return Err(AndroidError::BadMagic("legacy LZ4 ramdisk"));
    }
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if data.len() - pos < 4 {
            if data[pos..].iter().all(|&b| b == 0) {
                break;
            }
            return Err(AndroidError::Truncated("legacy LZ4 frame header"));
        }
        let magic = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
        if magic != LZ4_LEGACY_MAGIC {
            if data[pos..].iter().all(|&b| b == 0) {
                break;
            }
            return Err(AndroidError::BadMagic("legacy LZ4 frame"));
        }
        pos += 4;
        let mut blocks = 0usize;
        loop {
            if pos == data.len() {
                break;
            }
            if data.len() - pos < 4 {
                if data[pos..].iter().all(|&b| b == 0) {
                    pos = data.len();
                    break;
                }
                return Err(AndroidError::Truncated("legacy LZ4 block header"));
            }
            let next = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
            if next == LZ4_LEGACY_MAGIC {
                // Start of the next concatenated frame.
                break;
            }
            if next == 0 {
                // Tolerate zero padding / an optional empty terminator between frames.
                pos += 4;
                continue;
            }
            let csize = next as usize;
            let max_compressed = LZ4_LEGACY_BLOCK_MAX + LZ4_LEGACY_BLOCK_MAX / 255 + 64;
            if csize > max_compressed || csize > data.len() - pos - 4 {
                return Err(AndroidError::Truncated("legacy LZ4 block payload"));
            }
            let start = pos + 4;
            decompress_lz4_legacy_block(&data[start..start + csize], &mut out)?;
            pos = start + csize;
            blocks += 1;
        }
        if blocks == 0 {
            return Err(AndroidError::InvalidLz4("empty legacy LZ4 frame"));
        }
    }
    Ok(out)
}

/// Compress raw bytes into a canonical single legacy LZ4 frame (`lz4 -l`).
///
/// Input larger than 8 MiB is split into independent legacy blocks; the output
/// is readable by [`decompress_lz4_legacy_ramdisk`] as well as Linux/Android's
/// legacy LZ4 decoder.
pub fn compress_lz4_legacy_ramdisk(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 2 + 64);
    out.extend_from_slice(&LZ4_LEGACY_MAGIC.to_le_bytes());
    if data.is_empty() {
        // A single 0-literal block keeps the frame non-empty.
        out.extend_from_slice(&1u32.to_le_bytes());
        out.push(0);
        return out;
    }
    for chunk in data.chunks(LZ4_LEGACY_BLOCK_MAX) {
        let mut block = Vec::with_capacity(chunk.len() / 2 + 16);
        compress_lz4_legacy_block(chunk, &mut block);
        out.extend_from_slice(&(block.len() as u32).to_le_bytes());
        out.extend_from_slice(&block);
    }
    out
}

/// Repack a legacy-LZ4 ramdisk into one canonical single-frame legacy LZ4
/// image, decompressing every concatenated input frame first. Non-LZ4 input
/// is rejected.
pub fn repack_lz4_legacy_ramdisk(data: &[u8]) -> Result<Vec<u8>, AndroidError> {
    let raw = decompress_lz4_legacy_ramdisk(data)?;
    Ok(compress_lz4_legacy_ramdisk(&raw))
}

/// Apply Zubero's stock-Android-15 ramdisk fixups to a raw cpio payload.
///
/// The transform inserts a compatibility `/init.ranchu.rc`, removes the AVB
/// metadata dependency from `first_stage_ramdisk/fstab.ranchu` (pointing
/// `/metadata` at the plain `/dev/block/vdd` disk), and orders
/// `virtio_pci_modern_dev.ko` before
/// `virtio_pci_legacy_dev.ko`/`virtio_pci.ko` in `lib/modules/modules.load`.
/// It is idempotent and preserves the archive split.
pub fn prepare_ramdisk_cpio(raw: &[u8]) -> Result<Vec<u8>, AndroidError> {
    let mut archives = parse_cpio_newc_archives(raw)?;
    for archive in &mut archives {
        for entry in archive.iter_mut() {
            match entry.name.as_str() {
                "first_stage_ramdisk/fstab.ranchu" | "fstab.ranchu" => {
                    entry.data = rewrite_fstab_ranchu(&entry.data);
                }
                "lib/modules/modules.load" => {
                    entry.data = reorder_modules_load(&entry.data);
                }
                _ => {}
            }
        }
    }
    let root = &mut archives[0];
    if let Some(existing) = root.iter_mut().find(|e| e.name == "init.ranchu.rc") {
        existing.data = ZUBERO_INIT_RC.to_vec();
    } else {
        root.push(CpioNewcEntry {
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
            name: "init.ranchu.rc".to_string(),
            data: ZUBERO_INIT_RC.to_vec(),
        });
    }
    build_cpio_newc_archives(&archives)
}

/// Decompress a legacy-LZ4 Android ramdisk, apply [`prepare_ramdisk_cpio`],
/// and recompress it as a canonical single legacy-LZ4 frame.
pub fn prepare_lz4_legacy_ramdisk(data: &[u8]) -> Result<Vec<u8>, AndroidError> {
    let raw = decompress_lz4_legacy_ramdisk(data)?;
    let prepared = prepare_ramdisk_cpio(&raw)?;
    Ok(compress_lz4_legacy_ramdisk(&prepared))
}

fn rewrite_fstab_ranchu(data: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(data);
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        let mut rewritten = body.replace(",avb=vbmeta", "");
        let trimmed_start = rewritten.len() - rewritten.trim_start().len();
        if !rewritten[trimmed_start..].starts_with('#') {
            let token_start = trimmed_start;
            let token_len = rewritten[token_start..]
                .find(char::is_whitespace)
                .unwrap_or(rewritten.len() - token_start);
            let token_end = token_start + token_len;
            let rest = rewritten[token_end..].trim_start();
            let mount_point = rest.split_whitespace().next().unwrap_or("");
            if mount_point == "/metadata" {
                rewritten.replace_range(token_start..token_end, "/dev/block/vdd");
            }
        }
        out.push_str(&rewritten);
        out.push_str(newline);
    }
    out.into_bytes()
}

fn reorder_modules_load(data: &[u8]) -> Vec<u8> {
    const ORDER: [&str; 3] = [
        "virtio_pci_modern_dev.ko",
        "virtio_pci_legacy_dev.ko",
        "virtio_pci.ko",
    ];
    let text = String::from_utf8_lossy(data);
    let ends_with_newline = text.ends_with('\n');
    let mut lines: Vec<String> = text
        .lines()
        .map(|line| line.trim_end_matches('\r').to_string())
        .collect();
    let present: Vec<&str> = ORDER
        .iter()
        .copied()
        .filter(|want| lines.iter().any(|line| line == want))
        .collect();
    if present.len() == ORDER.len() {
        let insert_at = lines
            .iter()
            .position(|line| ORDER.contains(&line.as_str()))
            .unwrap_or(lines.len());
        lines.retain(|line| !ORDER.contains(&line.as_str()));
        for (offset, module) in ORDER.iter().enumerate() {
            lines.insert(insert_at + offset, (*module).to_string());
        }
    }
    let mut out = lines.join("\n");
    if ends_with_newline {
        out.push('\n');
    }
    out.into_bytes()
}

fn write_lz4_len(out: &mut Vec<u8>, mut len: usize) {
    while len >= 255 {
        out.push(255);
        len -= 255;
    }
    out.push(len as u8);
}

fn emit_lz4_sequence(
    src: &[u8],
    literals_start: usize,
    literals_end: usize,
    offset: usize,
    match_len: usize,
    out: &mut Vec<u8>,
) {
    let lit_len = literals_end - literals_start;
    let match_code = match_len - 4;
    let lit_nibble = lit_len.min(15) as u8;
    let match_nibble = match_code.min(15) as u8;
    out.push((lit_nibble << 4) | match_nibble);
    if lit_len >= 15 {
        write_lz4_len(out, lit_len - 15);
    }
    out.extend_from_slice(&src[literals_start..literals_end]);
    out.extend_from_slice(&(offset as u16).to_le_bytes());
    if match_code >= 15 {
        write_lz4_len(out, match_code - 15);
    }
}

fn emit_lz4_literals(src: &[u8], out: &mut Vec<u8>) {
    let lit_len = src.len();
    if lit_len < 15 {
        out.push((lit_len as u8) << 4);
    } else {
        out.push(0xF0);
        write_lz4_len(out, lit_len - 15);
    }
    out.extend_from_slice(src);
}

const LZ4_HASH_LOG: u32 = 12;
const LZ4_HASH_SIZE: usize = 1 << LZ4_HASH_LOG;
const LZ4_MIN_MATCH: usize = 4;
/// Leave the last 5 bytes as literals per the LZ4 block format spec.
const LZ4_LAST_LITERALS: usize = 5;

fn lz4_hash(v: u32) -> usize {
    (v.wrapping_mul(2_654_435_761) >> (32 - LZ4_HASH_LOG)) as usize
}

fn compress_lz4_legacy_block(src: &[u8], out: &mut Vec<u8>) {
    if src.is_empty() {
        return;
    }
    let mut table = vec![usize::MAX; LZ4_HASH_SIZE];
    let mut anchor = 0usize;
    let mut pos = 0usize;
    let match_limit = src.len().saturating_sub(LZ4_LAST_LITERALS + LZ4_MIN_MATCH);
    while pos + LZ4_MIN_MATCH <= src.len() && pos <= match_limit {
        let seq = u32::from_le_bytes(src[pos..pos + 4].try_into().unwrap());
        let h = lz4_hash(seq);
        let candidate = table[h];
        table[h] = pos;
        if candidate >= pos
            || pos - candidate > u16::MAX as usize
            || src[candidate..candidate + LZ4_MIN_MATCH] != src[pos..pos + LZ4_MIN_MATCH]
        {
            pos += 1;
            continue;
        }
        let mut match_len = LZ4_MIN_MATCH;
        let max_match = src.len() - LZ4_LAST_LITERALS - pos;
        while match_len < max_match && src[candidate + match_len] == src[pos + match_len] {
            match_len += 1;
        }
        emit_lz4_sequence(src, anchor, pos, pos - candidate, match_len, out);
        pos += match_len;
        anchor = pos;
    }
    emit_lz4_literals(&src[anchor..], out);
}

fn decompress_lz4_legacy_block(src: &[u8], out: &mut Vec<u8>) -> Result<(), AndroidError> {
    let block_start = out.len();
    let mut i = 0usize;
    while i < src.len() {
        let token = src[i];
        i += 1;

        let mut literal_len = (token >> 4) as usize;
        if literal_len == 15 {
            loop {
                if i >= src.len() {
                    return Err(AndroidError::Truncated("legacy LZ4 literal length"));
                }
                let b = src[i];
                i += 1;
                literal_len = literal_len
                    .checked_add(b as usize)
                    .ok_or(AndroidError::InvalidLz4("legacy LZ4 literal overflow"))?;
                if b != 255 {
                    break;
                }
            }
        }
        if literal_len > src.len() - i {
            return Err(AndroidError::Truncated("legacy LZ4 literals"));
        }
        if out.len() - block_start + literal_len > LZ4_LEGACY_BLOCK_MAX {
            return Err(AndroidError::InvalidLz4("legacy LZ4 block overflow"));
        }
        out.extend_from_slice(&src[i..i + literal_len]);
        i += literal_len;

        if i == src.len() {
            break;
        }
        if src.len() - i < 2 {
            return Err(AndroidError::Truncated("legacy LZ4 match offset"));
        }
        let offset = u16::from_le_bytes([src[i], src[i + 1]]) as usize;
        i += 2;
        if offset == 0 || offset > out.len() - block_start {
            return Err(AndroidError::InvalidLz4("legacy LZ4 match offset"));
        }

        let mut match_len = (token & 0x0f) as usize;
        if match_len == 15 {
            loop {
                if i >= src.len() {
                    return Err(AndroidError::Truncated("legacy LZ4 match length"));
                }
                let b = src[i];
                i += 1;
                match_len = match_len
                    .checked_add(b as usize)
                    .ok_or(AndroidError::InvalidLz4("legacy LZ4 match overflow"))?;
                if b != 255 {
                    break;
                }
            }
        }
        match_len += 4;
        if out.len() - block_start + match_len > LZ4_LEGACY_BLOCK_MAX {
            return Err(AndroidError::InvalidLz4("legacy LZ4 block overflow"));
        }
        for _ in 0..match_len {
            let b = out[out.len() - offset];
            out.push(b);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn literal_frame(payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 15);
        let mut block = Vec::new();
        block.push((payload.len() as u8) << 4);
        block.extend_from_slice(payload);
        let mut frame = Vec::new();
        frame.extend_from_slice(&LZ4_LEGACY_MAGIC.to_le_bytes());
        frame.extend_from_slice(&(block.len() as u32).to_le_bytes());
        frame.extend_from_slice(&block);
        frame
    }

    #[test]
    fn decompresses_concatenated_legacy_frames() {
        let mut data = literal_frame(b"hello ");
        // Block with literals "abcd" (4) and a match of length 4+4=8 at offset 4.
        let block = [0x44, b'a', b'b', b'c', b'd', 0x04, 0x00];
        data.extend_from_slice(&LZ4_LEGACY_MAGIC.to_le_bytes());
        data.extend_from_slice(&(block.len() as u32).to_le_bytes());
        data.extend_from_slice(&block);
        data.extend_from_slice(&literal_frame(b"!"));
        assert_eq!(
            decompress_lz4_legacy_ramdisk(&data).unwrap(),
            b"hello abcdabcdabcd!"
        );
    }

    #[test]
    fn rejects_bad_magic_and_truncated_blocks() {
        assert!(decompress_lz4_legacy_ramdisk(b"not lz4").is_err());
        let mut frame = literal_frame(b"abc");
        frame.pop();
        assert!(decompress_lz4_legacy_ramdisk(&frame).is_err());
    }

    #[test]
    fn compresses_and_roundtrips_lz4_legacy_blocks() {
        // Mix repetitive data (compresses via matches) with pseudo-random
        // incompressible data and boundaries.
        let mut raw = Vec::new();
        for i in 0..4000u32 {
            raw.extend_from_slice(b"Android ramdisk cpio segment ");
            if i % 7 == 0 {
                raw.extend_from_slice(&i.to_le_bytes());
            }
        }
        let mut state = 0x1234_5678u32;
        for _ in 0..5000 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            raw.push(state as u8);
        }
        let packed = compress_lz4_legacy_ramdisk(&raw);
        assert!(is_lz4_legacy_ramdisk(&packed));
        assert!(packed.len() < raw.len());
        assert_eq!(decompress_lz4_legacy_ramdisk(&packed).unwrap(), raw);
    }

    #[test]
    fn compress_handles_empty_and_repack_normalizes_frames() {
        assert_eq!(
            decompress_lz4_legacy_ramdisk(&compress_lz4_legacy_ramdisk(b"")).unwrap(),
            b""
        );
        let mut multi = literal_frame(b"first ");
        multi.extend_from_slice(&literal_frame(b"second"));
        let repacked = repack_lz4_legacy_ramdisk(&multi).unwrap();
        assert!(is_lz4_legacy_ramdisk(&repacked));
        assert_eq!(
            decompress_lz4_legacy_ramdisk(&repacked).unwrap(),
            b"first second"
        );
    }

    #[test]
    fn compresses_matches_with_extended_lengths_and_overlaps() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[7u8; 300]);
        raw.extend_from_slice(b"abcdefghijklmnopqrstuvwxyz0123456789");
        raw.extend_from_slice(&b"abcdefghijklmnopqrstuvwxyz0123456789"[..20]);
        for i in 0..600u16 {
            raw.extend_from_slice(&(i % 251).to_le_bytes());
        }
        let packed = compress_lz4_legacy_ramdisk(&raw);
        assert_eq!(decompress_lz4_legacy_ramdisk(&packed).unwrap(), raw);
        // Each 4-byte sequence followed by the same sequence should match.
        let repeated = b"ABCD".repeat(100);
        let packed = compress_lz4_legacy_ramdisk(&repeated);
        assert_eq!(decompress_lz4_legacy_ramdisk(&packed).unwrap(), repeated);
    }
}
