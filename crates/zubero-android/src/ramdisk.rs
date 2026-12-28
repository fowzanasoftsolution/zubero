//! Host-side handling for Android's legacy `lz4 -l` ramdisk format.
//!
//! Android `ramdisk.img` files are often concatenations of independent legacy
//! LZ4 frames (for example, the main root cpio archive followed by the
//! `first_stage_ramdisk`/modules archive). Linux's initramfs unpacker does not
//! reliably reset its legacy LZ4 decoder between frames, which shifts later
//! payloads such as `/init` and corrupts the initramfs. Decompress every frame
//! on the host and pass the concatenated cpio archives to the guest instead.

use crate::AndroidError;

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
}
