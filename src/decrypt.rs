use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use aes::Aes128;
use cbc::cipher::{generic_array::GenericArray, BlockDecryptMut, KeyIvInit};
use ctr::cipher::StreamCipher;

use crate::{
    error::{CrdlError, Result},
    widevine::{select_key_for_kid, ContentKey},
};

type Aes128Ctr = ctr::Ctr128BE<Aes128>;
type Aes128CbcDec = cbc::Decryptor<Aes128>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Cenc,
    Cens,
    Cbc1,
    Cbcs,
}

impl Scheme {
    fn from_fourcc(bytes: &[u8]) -> Option<Self> {
        match bytes {
            b"cenc" => Some(Scheme::Cenc),
            b"cens" => Some(Scheme::Cens),
            b"cbc1" => Some(Scheme::Cbc1),
            b"cbcs" => Some(Scheme::Cbcs),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct TrackEncryption {
    scheme: Scheme,
    crypt_byte_block: u8,
    skip_byte_block: u8,
    is_protected: bool,
    per_sample_iv_size: u8,
    constant_iv: Vec<u8>,
    kid: [u8; 16],
    tenc_offset: Option<usize>,
}

#[derive(Debug, Clone)]
struct BoxHeader {
    start: usize,
    end: usize,
    payload_start: usize,
    typ: [u8; 4],
}

impl BoxHeader {
    fn payload<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        &data[self.payload_start..self.end]
    }
}

fn parse_box_header(
    data: &[u8],
    offset: usize,
    limit: usize,
) -> std::result::Result<BoxHeader, String> {
    if offset + 8 > limit {
        return Err(format!(
            "incomplete box header at offset {offset} (limit {limit})"
        ));
    }
    let size32 = u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap()) as u64;
    let typ: [u8; 4] = data[offset + 4..offset + 8].try_into().unwrap();
    let (size, header_len) = if size32 == 1 {
        if offset + 16 > limit {
            return Err(format!("incomplete 64-bit box size at offset {offset}"));
        }
        let size64 = u64::from_be_bytes(data[offset + 8..offset + 16].try_into().unwrap());
        (size64, 16usize)
    } else if size32 == 0 {
        ((limit - offset) as u64, 8usize)
    } else {
        (size32, 8usize)
    };
    if size < header_len as u64 {
        return Err(format!(
            "invalid box size {size} for {} at offset {offset}",
            String::from_utf8_lossy(&typ)
        ));
    }
    let end = offset
        .checked_add(size as usize)
        .ok_or_else(|| format!("box size overflows at offset {offset}"))?;
    if end > limit {
        return Err(format!(
            "Box {} at offset {offset} extends past the end of the file (end {end}, limit {limit})",
            String::from_utf8_lossy(&typ)
        ));
    }
    Ok(BoxHeader {
        start: offset,
        end,
        payload_start: offset + header_len,
        typ,
    })
}

fn iter_boxes(data: &[u8], start: usize, end: usize) -> Vec<BoxHeader> {
    let mut out = Vec::new();
    let mut cursor = start;
    while cursor + 8 <= end {
        match parse_box_header(data, cursor, end) {
            Ok(header) => {
                if header.end <= cursor {
                    break;
                }
                cursor = header.end;
                out.push(header);
            }
            Err(_) => break,
        }
    }
    out
}

fn find_box<'a>(boxes: &'a [BoxHeader], typ: &[u8; 4]) -> Option<&'a BoxHeader> {
    boxes.iter().find(|b| &b.typ == typ)
}

fn parse_track_encryption(
    data: &[u8],
    scheme: Scheme,
    tenc: &BoxHeader,
    tenc_offset: Option<usize>,
) -> std::result::Result<TrackEncryption, String> {
    let payload = tenc.payload(data);
    if payload.len() < 24 {
        return Err("tenc box is too short".into());
    }
    let version = payload[0];
    let pattern = payload[5];
    let is_protected = payload[6] != 0;
    let per_sample_iv_size = payload[7];
    if ![0u8, 8, 16].contains(&per_sample_iv_size) {
        return Err(format!(
            "invalid per-sample IV size {per_sample_iv_size} in tenc"
        ));
    }
    let mut kid = [0u8; 16];
    kid.copy_from_slice(&payload[8..24]);
    let (crypt_byte_block, skip_byte_block) = if version > 0 {
        (pattern >> 4, pattern & 0x0f)
    } else {
        (0, 0)
    };
    let mut constant_iv = Vec::new();
    if is_protected && per_sample_iv_size == 0 {
        if payload.len() < 25 {
            return Err("tenc box contains no constant_IV size".into());
        }
        let iv_len = payload[24] as usize;
        if iv_len != 8 && iv_len != 16 {
            return Err(format!("invalid constant_IV size {iv_len} in tenc"));
        }
        if payload.len() < 25 + iv_len {
            return Err("tenc box contains no complete constant_IV".into());
        }
        constant_iv = payload[25..25 + iv_len].to_vec();
    }
    Ok(TrackEncryption {
        scheme,
        crypt_byte_block,
        skip_byte_block,
        is_protected,
        per_sample_iv_size,
        constant_iv,
        kid,
        tenc_offset,
    })
}

fn parse_tkhd_track_id(data: &[u8], tkhd: &BoxHeader) -> Option<u32> {
    let p = tkhd.payload(data);
    if p.len() < 24 {
        return None;
    }
    match p[0] {
        0 => {
            if p.len() < 16 {
                None
            } else {
                Some(u32::from_be_bytes(p[12..16].try_into().ok()?))
            }
        }
        1 => {
            if p.len() < 24 {
                None
            } else {
                Some(u32::from_be_bytes(p[20..24].try_into().ok()?))
            }
        }
        _ => None,
    }
}

fn parse_moov_tracks(
    data: &[u8],
    moov: &BoxHeader,
) -> std::result::Result<HashMap<u32, TrackEncryption>, String> {
    let mut tracks = HashMap::new();
    let moov_children = iter_boxes(data, moov.payload_start, moov.end);
    for trak in moov_children.iter().filter(|b| &b.typ == b"trak") {
        let trak_children = iter_boxes(data, trak.payload_start, trak.end);
        let track_id = find_box(&trak_children, b"tkhd")
            .and_then(|b| parse_tkhd_track_id(data, b))
            .unwrap_or(1);

        let Some(mdia) = find_box(&trak_children, b"mdia") else {
            continue;
        };
        let mdia_children = iter_boxes(data, mdia.payload_start, mdia.end);
        let Some(minf) = find_box(&mdia_children, b"minf") else {
            continue;
        };
        let minf_children = iter_boxes(data, minf.payload_start, minf.end);
        let Some(stbl) = find_box(&minf_children, b"stbl") else {
            continue;
        };
        let stbl_children = iter_boxes(data, stbl.payload_start, stbl.end);
        let Some(stsd) = find_box(&stbl_children, b"stsd") else {
            continue;
        };
        // stsd: FullBox (4 bytes) + entry_count (4 bytes), followed by sample entries.
        let entry_start = stsd.payload_start + 8;
        if entry_start > stsd.end {
            continue;
        }
        let entries = iter_boxes(data, entry_start, stsd.end);
        for entry in entries {
            let is_visual = &entry.typ == b"encv"
                || &entry.typ == b"avc1"
                || &entry.typ == b"hvc1"
                || &entry.typ == b"hev1";
            let is_audio = &entry.typ == b"enca" || &entry.typ == b"mp4a";
            let child_start = if is_visual {
                entry.payload_start + 78
            } else if is_audio {
                entry.payload_start + 28
            } else {
                continue;
            };
            if child_start >= entry.end {
                continue;
            }
            // Clear sample entries have no sinf/tenc -> skip.
            let children = iter_boxes(data, child_start, entry.end);
            let Some(sinf) = find_box(&children, b"sinf") else {
                continue;
            };
            let sinf_children = iter_boxes(data, sinf.payload_start, sinf.end);
            let mut scheme = Scheme::Cenc;
            if let Some(schm) = find_box(&sinf_children, b"schm") {
                let p = schm.payload(data);
                if p.len() >= 8 {
                    if let Some(parsed) = Scheme::from_fourcc(&p[4..8]) {
                        scheme = parsed;
                    }
                }
            }
            let Some(schi) = find_box(&sinf_children, b"schi") else {
                continue;
            };
            let schi_children = iter_boxes(data, schi.payload_start, schi.end);
            let Some(tenc) = find_box(&schi_children, b"tenc") else {
                continue;
            };
            let info = parse_track_encryption(data, scheme, tenc, Some(tenc.start))?;
            tracks.insert(track_id, info);
        }
    }
    Ok(tracks)
}

#[derive(Debug, Clone)]
struct SencSample {
    iv: [u8; 16],
    subsamples: Vec<(u16, u32)>,
}

#[derive(Debug, Clone)]
struct TfhdInfo {
    track_id: u32,
    base_data_offset: Option<u64>,
    default_sample_size: u32,
}

#[derive(Debug, Clone)]
struct TrunSample {
    size: u32,
}

#[derive(Debug, Clone)]
struct TrunInfo {
    data_offset: Option<i32>,
    samples: Vec<TrunSample>,
}

fn parse_tfhd(data: &[u8], b: &BoxHeader) -> std::result::Result<TfhdInfo, String> {
    let p = b.payload(data);
    if p.len() < 8 {
        return Err("tfhd box is too short".into());
    }
    let flags = u32::from_be_bytes([0, p[1], p[2], p[3]]);
    let track_id = u32::from_be_bytes(p[4..8].try_into().unwrap());
    let mut cursor = 8usize;
    let need = |cursor: usize, n: usize| -> std::result::Result<(), String> {
        if cursor + n > p.len() {
            Err("tfhd box is truncated".into())
        } else {
            Ok(())
        }
    };
    let mut base_data_offset = None;
    if flags & 0x01 != 0 {
        need(cursor, 8)?;
        base_data_offset = Some(u64::from_be_bytes(
            p[cursor..cursor + 8].try_into().unwrap(),
        ));
        cursor += 8;
    }
    if flags & 0x02 != 0 {
        need(cursor, 4)?;
        cursor += 4;
    }
    if flags & 0x08 != 0 {
        need(cursor, 4)?;
        cursor += 4;
    }
    let mut default_sample_size = 0u32;
    if flags & 0x10 != 0 {
        need(cursor, 4)?;
        default_sample_size = u32::from_be_bytes(p[cursor..cursor + 4].try_into().unwrap());
        cursor += 4;
    }
    if flags & 0x20 != 0 {
        // default-base-is-moof (only check presence, no value needed).
        need(cursor, 4)?;
    }
    Ok(TfhdInfo {
        track_id,
        base_data_offset,
        default_sample_size,
    })
}

fn parse_trun(
    data: &[u8],
    b: &BoxHeader,
    default_size: u32,
) -> std::result::Result<TrunInfo, String> {
    let p = b.payload(data);
    if p.len() < 8 {
        return Err("trun box is too short".into());
    }
    let flags = u32::from_be_bytes([0, p[1], p[2], p[3]]);
    let sample_count = u32::from_be_bytes(p[4..8].try_into().unwrap()) as usize;
    let mut cursor = 8usize;
    let mut data_offset = None;
    if flags & 0x01 != 0 {
        if cursor + 4 > p.len() {
            return Err("trun data_offset missing".into());
        }
        data_offset = Some(i32::from_be_bytes(
            p[cursor..cursor + 4].try_into().unwrap(),
        ));
        cursor += 4;
    }
    if flags & 0x04 != 0 {
        if cursor + 4 > p.len() {
            return Err("trun first_sample_flags missing".into());
        }
        cursor += 4;
    }
    let per_sample_bytes = ((flags & 0x100 != 0) as usize) * 4
        + ((flags & 0x200 != 0) as usize) * 4
        + ((flags & 0x400 != 0) as usize) * 4
        + ((flags & 0x800 != 0) as usize) * 4;
    if cursor + sample_count.saturating_mul(per_sample_bytes) > p.len() {
        return Err("trun sample table is truncated".into());
    }
    let mut samples = Vec::with_capacity(sample_count);
    for _ in 0..sample_count {
        if flags & 0x100 != 0 {
            cursor += 4;
        }
        let size = if flags & 0x200 != 0 {
            let s = u32::from_be_bytes(p[cursor..cursor + 4].try_into().unwrap());
            cursor += 4;
            s
        } else {
            default_size
        };
        if flags & 0x400 != 0 {
            cursor += 4;
        }
        if flags & 0x800 != 0 {
            cursor += 4;
        }
        samples.push(TrunSample { size });
    }
    Ok(TrunInfo {
        data_offset,
        samples,
    })
}

fn parse_senc(
    data: &[u8],
    b: &BoxHeader,
    track: &TrackEncryption,
) -> std::result::Result<Vec<SencSample>, String> {
    let p = b.payload(data);
    if p.len() < 8 {
        return Err("senc box is too short".into());
    }
    let flags = u32::from_be_bytes([0, p[1], p[2], p[3]]);
    let use_subsamples = flags & 0x02 != 0;
    let sample_count = u32::from_be_bytes(p[4..8].try_into().unwrap()) as usize;
    let mut cursor = 8usize;
    let iv_size = track.per_sample_iv_size as usize;
    let mut samples = Vec::with_capacity(sample_count);
    for _ in 0..sample_count {
        let mut iv = [0u8; 16];
        if iv_size > 0 {
            if cursor + iv_size > p.len() {
                return Err("senc IV truncated".into());
            }
            iv[..iv_size].copy_from_slice(&p[cursor..cursor + iv_size]);
            cursor += iv_size;
        } else if !track.constant_iv.is_empty() {
            let len = track.constant_iv.len().min(16);
            iv[..len].copy_from_slice(&track.constant_iv[..len]);
        } else {
            return Err("neither per-sample IV nor constant_IV present".into());
        }
        let mut subsamples = Vec::new();
        if use_subsamples {
            if cursor + 2 > p.len() {
                return Err("senc subsample count truncated".into());
            }
            let count = u16::from_be_bytes(p[cursor..cursor + 2].try_into().unwrap()) as usize;
            cursor += 2;
            if cursor + count * 6 > p.len() {
                return Err("senc subsample table truncated".into());
            }
            for _ in 0..count {
                let clear = u16::from_be_bytes(p[cursor..cursor + 2].try_into().unwrap());
                let protected = u32::from_be_bytes(p[cursor + 2..cursor + 6].try_into().unwrap());
                cursor += 6;
                subsamples.push((clear, protected));
            }
        }
        samples.push(SencSample { iv, subsamples });
    }
    Ok(samples)
}

fn iv_as_16(iv: &[u8; 16]) -> [u8; 16] {
    *iv
}

/// Decrypts a NAL/sample subset according to CENC (AES-CTR, full data).
/// Repeated calls with the same `cipher` instance continue the CTR counter.
fn decrypt_cenc_range(
    key: &[u8; 16],
    iv: &[u8; 16],
    data: &mut [u8],
    cipher: &mut Option<Aes128Ctr>,
) {
    if cipher.is_none() {
        *cipher = Some(Aes128Ctr::new(key.into(), iv_as_16(iv).as_slice().into()));
    }
    if let Some(c) = cipher.as_mut() {
        c.apply_keystream(data);
    }
}

/// Decrypts CENS blocks consecutively: `crypt_byte_block` full blocks are
/// encrypted, then `skip_byte_block` full blocks are skipped. The CTR
/// counter only advances over blocks that are actually decrypted and is
/// kept across the protected ranges of a sample.
fn decrypt_cens_into(cipher: &mut Aes128Ctr, crypt_blocks: u8, skip_blocks: u8, data: &mut [u8]) {
    let crypt_bytes = crypt_blocks as usize * 16;
    let skip_bytes = skip_blocks as usize * 16;
    if crypt_bytes == 0 {
        // FFmpeg bails out immediately when crypt_byte_block == 0: nothing is
        // decrypted.
        return;
    }
    let mut pos = 0usize;
    while data.len().saturating_sub(pos) >= crypt_bytes {
        cipher.apply_keystream(&mut data[pos..pos + crypt_bytes]);
        pos += crypt_bytes;
        let skip = skip_bytes.min(data.len() - pos);
        pos += skip;
    }
}

/// Decrypts a CBCS range block by block with AES-128-CBC. The CBC chain
/// restarts with the sample IV for every protected range. If
/// `skip_blocks == 0`, all full blocks are decrypted; otherwise
/// `crypt_blocks` full blocks are decrypted and `skip_blocks` full blocks
/// are skipped. Incomplete trailing blocks stay unchanged.
fn decrypt_cbcs_range(
    key: &[u8; 16],
    iv: &[u8; 16],
    crypt_blocks: u8,
    skip_blocks: u8,
    data: &mut [u8],
) {
    let mut decryptor = Aes128CbcDec::new(key.into(), iv_as_16(iv).as_slice().into());
    decrypt_cbcs_with(&mut decryptor, crypt_blocks, skip_blocks, data);
}

fn decrypt_cbcs_with(
    decryptor: &mut Aes128CbcDec,
    crypt_blocks: u8,
    skip_blocks: u8,
    data: &mut [u8],
) {
    let crypt = crypt_blocks as usize;
    let skip = skip_blocks as usize;
    if skip == 0 {
        let mut pos = 0usize;
        while data.len().saturating_sub(pos) >= 16 {
            let block = GenericArray::from_mut_slice(&mut data[pos..pos + 16]);
            decryptor.decrypt_block_mut(block);
            pos += 16;
        }
        return;
    }
    if crypt == 0 {
        return;
    }
    let mut pos = 0usize;
    while data.len().saturating_sub(pos) >= 16 {
        let remaining_blocks = (data.len() - pos) / 16;
        let blocks = crypt.min(remaining_blocks);
        for _ in 0..blocks {
            let block = GenericArray::from_mut_slice(&mut data[pos..pos + 16]);
            decryptor.decrypt_block_mut(block);
            pos += 16;
        }
        let skipped = (skip * 16).min(data.len() - pos);
        pos += skipped;
    }
}

fn validate_subsamples(
    subsamples: &[(u16, u32)],
    sample_len: usize,
) -> std::result::Result<(), String> {
    let mut total = 0usize;
    for (clear, protected) in subsamples {
        total = total
            .checked_add(*clear as usize)
            .and_then(|v| v.checked_add(*protected as usize))
            .ok_or_else(|| "subsample sizes overflow".to_string())?;
    }
    if total != sample_len {
        return Err(format!(
            "subsample sizes cover {total} of {sample_len} bytes"
        ));
    }
    Ok(())
}

fn decrypt_sample(
    track: &TrackEncryption,
    senc: &SencSample,
    key: &[u8; 16],
    sample: &mut [u8],
) -> std::result::Result<(), String> {
    let subsamples = &senc.subsamples;
    if !subsamples.is_empty() {
        validate_subsamples(subsamples, sample.len())?;
    }
    match track.scheme {
        Scheme::Cenc => {
            // One CTR stream per sample; clear bytes are skipped without
            // consuming the counter.
            let mut cipher = None;
            if subsamples.is_empty() {
                decrypt_cenc_range(key, &senc.iv, sample, &mut cipher);
            } else {
                let mut cursor = 0usize;
                for (clear, protected) in subsamples {
                    cursor += *clear as usize;
                    let len = *protected as usize;
                    decrypt_cenc_range(
                        key,
                        &senc.iv,
                        &mut sample[cursor..cursor + len],
                        &mut cipher,
                    );
                    cursor += len;
                }
            }
        }
        Scheme::Cens => {
            if subsamples.is_empty() {
                // FFmpeg decrypts samples without subsamples entirely with
                // CTR (the pattern only applies to subsamples).
                let mut cipher = None;
                decrypt_cenc_range(key, &senc.iv, sample, &mut cipher);
            } else {
                if track.crypt_byte_block == 0 && track.skip_byte_block == 0 {
                    return Err(
                        "cens with subsamples requires crypt_byte_block/skip_byte_block".into(),
                    );
                }
                let mut cipher = Some(Aes128Ctr::new(
                    key.into(),
                    iv_as_16(&senc.iv).as_slice().into(),
                ));
                let mut cursor = 0usize;
                for (clear, protected) in subsamples {
                    cursor += *clear as usize;
                    let len = *protected as usize;
                    if let Some(c) = cipher.as_mut() {
                        decrypt_cens_into(
                            c,
                            track.crypt_byte_block,
                            track.skip_byte_block,
                            &mut sample[cursor..cursor + len],
                        );
                    }
                    cursor += len;
                }
            }
        }
        Scheme::Cbcs => {
            if subsamples.is_empty() {
                decrypt_cbcs_range(
                    key,
                    &senc.iv,
                    track.crypt_byte_block,
                    track.skip_byte_block,
                    sample,
                );
            } else {
                let mut cursor = 0usize;
                for (clear, protected) in subsamples {
                    cursor += *clear as usize;
                    let len = *protected as usize;
                    decrypt_cbcs_range(
                        key,
                        &senc.iv,
                        track.crypt_byte_block,
                        track.skip_byte_block,
                        &mut sample[cursor..cursor + len],
                    );
                    cursor += len;
                }
            }
        }
        Scheme::Cbc1 => {
            // The CBC chain continues across protected ranges of the same sample.
            let mut decryptor = Aes128CbcDec::new(key.into(), iv_as_16(&senc.iv).as_slice().into());
            if subsamples.is_empty() {
                decrypt_cbcs_with(&mut decryptor, u8::MAX, 0, sample);
            } else {
                let mut cursor = 0usize;
                for (clear, protected) in subsamples {
                    cursor += *clear as usize;
                    let len = *protected as usize;
                    if len % 16 != 0 {
                        return Err(format!(
                            "cbc1 protected range is {len} bytes long but must be a multiple of 16"
                        ));
                    }
                    decrypt_cbcs_with(
                        &mut decryptor,
                        u8::MAX,
                        0,
                        &mut sample[cursor..cursor + len],
                    );
                    cursor += len;
                }
            }
        }
    }
    Ok(())
}

struct ProtectBox {
    start: usize,
}

struct SampleRange {
    offset: usize,
    size: usize,
}

/// Decrypts a (fragmented) MP4 with CENC/CBCS in place. The `tenc` box is
/// marked as unprotected and `senc`/`saiz`/`saio` are renamed to `free`
/// boxes, so that FFmpeg can subsequently read the file as a clear
/// file.
pub fn decrypt_mp4_bytes(data: &mut [u8], keys: &[ContentKey]) -> Result<()> {
    let len = data.len();
    if len < 8 {
        return Err(CrdlError::Decrypt("MP4 is too short".into()));
    }
    let top = iter_boxes(data, 0, len);
    let moov = top
        .iter()
        .find(|b| &b.typ == b"moov")
        .ok_or_else(|| CrdlError::Decrypt("MP4 contains no moov box".into()))?;

    let tracks = parse_moov_tracks(data, moov).map_err(CrdlError::Decrypt)?;
    if tracks.is_empty() {
        // Nothing encrypted -> nothing to do.
        return Ok(());
    }

    // Read all moof boxes (offsets + metadata) before mutating.
    let moofs = top.iter().filter(|b| &b.typ == b"moof").collect::<Vec<_>>();
    if moofs.is_empty() {
        return Err(CrdlError::Decrypt(
            "MP4 contains encrypted tracks but no moof boxes (not fragmented?)".into(),
        ));
    }

    struct TrafWork {
        _track_id: u32,
        samples: Vec<SampleRange>,
        senc: Vec<SencSample>,
        protect_boxes: Vec<ProtectBox>,
    }

    let mut works: Vec<(u32, TrafWork)> = Vec::new();
    for moof in &moofs {
        let moof_children = iter_boxes(data, moof.payload_start, moof.end);
        for traf in moof_children.iter().filter(|b| &b.typ == b"traf") {
            let traf_children = iter_boxes(data, traf.payload_start, traf.end);
            let Some(tfhd_box) = find_box(&traf_children, b"tfhd") else {
                continue;
            };
            let tfhd = parse_tfhd(data, tfhd_box).map_err(CrdlError::Decrypt)?;
            let Some(track) = tracks.get(&tfhd.track_id) else {
                continue;
            };
            if !track.is_protected {
                continue;
            }
            let Some(senc_box) = find_box(&traf_children, b"senc") else {
                return Err(CrdlError::Decrypt(format!(
                    "traf for track {} has no senc; saiz/saio-only encryption is not supported by the built-in decryptor",
                    tfhd.track_id
                )));
            };
            let senc = parse_senc(data, senc_box, track).map_err(CrdlError::Decrypt)?;
            let mut trun_list = Vec::new();
            for trun_box in traf_children.iter().filter(|b| &b.typ == b"trun") {
                trun_list.push(
                    parse_trun(data, trun_box, tfhd.default_sample_size)
                        .map_err(CrdlError::Decrypt)?,
                );
            }
            if trun_list.is_empty() {
                return Err(CrdlError::Decrypt("traf contains no trun box".into()));
            }
            // Base address: tfhd base_data_offset or moof start.
            let base = tfhd
                .base_data_offset
                .map(|v| v as usize)
                .unwrap_or(moof.start);
            let mut samples = Vec::new();
            let mut next_data_offset: Option<usize> = None;
            for trun in &trun_list {
                let mut cursor = match trun.data_offset {
                    Some(off) => {
                        let rel = off as i64;
                        let base_i = base as i64;
                        let pos = base_i.checked_add(rel).ok_or_else(|| {
                            CrdlError::Decrypt("trun data_offset overflows".into())
                        })?;
                        if pos < 0 {
                            return Err(CrdlError::Decrypt(
                                "trun data_offset points before the start of the file".into(),
                            ));
                        }
                        pos as usize
                    }
                    None => next_data_offset.unwrap_or(base),
                };
                for s in &trun.samples {
                    let end = cursor
                        .checked_add(s.size as usize)
                        .ok_or_else(|| CrdlError::Decrypt("sample offset overflows".into()))?;
                    if end > len {
                        return Err(CrdlError::Decrypt(
                            "sample extends past the end of the file".into(),
                        ));
                    }
                    samples.push(SampleRange {
                        offset: cursor,
                        size: s.size as usize,
                    });
                    cursor = end;
                }
                next_data_offset = Some(cursor);
            }
            if senc.len() < samples.len() {
                return Err(CrdlError::Decrypt(format!(
                    "senc contains only {} entries for {} samples",
                    senc.len(),
                    samples.len()
                )));
            }
            let mut protect_boxes = Vec::new();
            for b in &traf_children {
                if &b.typ == b"senc" || &b.typ == b"saiz" || &b.typ == b"saio" {
                    protect_boxes.push(ProtectBox { start: b.start });
                }
            }
            works.push((
                tfhd.track_id,
                TrafWork {
                    _track_id: tfhd.track_id,
                    samples,
                    senc,
                    protect_boxes,
                },
            ));
        }
    }

    let mut renamed_boxes: Vec<ProtectBox> = Vec::new();
    let mut patched_tenc: Vec<usize> = Vec::new();
    for (track_id, work) in works {
        let Some(track) = tracks.get(&track_id) else {
            continue;
        };
        if let Some(offset) = track.tenc_offset {
            if !patched_tenc.contains(&offset) {
                // isProtected byte: box header(8) + FullBox(4) + reserved(1) + pattern(1) = +14
                if offset + 14 < data.len() {
                    data[offset + 14] = 0;
                    patched_tenc.push(offset);
                }
            }
        }
        let key = select_key_for_kid(keys, &track.kid).ok_or_else(|| {
            CrdlError::Decrypt(format!(
                "No license key available for KID {}",
                hex::encode(track.kid)
            ))
        })?;
        for (idx, range) in work.samples.iter().enumerate() {
            let Some(senc) = work.senc.get(idx) else {
                continue;
            };
            let sample = &mut data[range.offset..range.offset + range.size];
            decrypt_sample(track, senc, &key.key, sample)
                .map_err(|e| CrdlError::Decrypt(format!("Sample {idx}: {e}")))?;
        }
        for pb in work.protect_boxes {
            renamed_boxes.push(pb);
        }
    }

    for pb in renamed_boxes {
        if pb.start + 8 <= data.len() {
            data[pb.start + 4..pb.start + 8].copy_from_slice(b"free");
        }
    }
    Ok(())
}

struct TempFileGuard {
    path: PathBuf,
    active: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn defuse(&mut self) {
        self.active = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct StreamBoxHeader {
    start: u64,
    size: u64,
    header_bytes: Vec<u8>,
    typ: [u8; 4],
}

enum HeaderRead {
    Box(StreamBoxHeader),
    Eof,
    Fallback,
}

enum StreamOutcome {
    Done,
    UnencryptedInPlace,
    Fallback,
}

fn read_stream_box_header<R: Read>(
    reader: &mut R,
    file_pos: u64,
    file_len: u64,
) -> Result<HeaderRead> {
    if file_pos >= file_len {
        return Ok(HeaderRead::Eof);
    }
    let remaining = file_len - file_pos;
    if remaining < 8 {
        return Ok(HeaderRead::Fallback);
    }
    let mut hdr8 = [0u8; 8];
    reader
        .read_exact(&mut hdr8)
        .map_err(|e| CrdlError::Decrypt(format!("Could not read box header: {e}")))?;
    let size32 = u32::from_be_bytes(hdr8[0..4].try_into().unwrap()) as u64;
    let typ: [u8; 4] = hdr8[4..8].try_into().unwrap();
    let (size, header_bytes) = if size32 == 1 {
        if remaining < 16 {
            return Ok(HeaderRead::Fallback);
        }
        let mut ext8 = [0u8; 8];
        reader
            .read_exact(&mut ext8)
            .map_err(|e| CrdlError::Decrypt(format!("Could not read 64-bit box size: {e}")))?;
        let size64 = u64::from_be_bytes(ext8);
        let mut hb = Vec::with_capacity(16);
        hb.extend_from_slice(&hdr8);
        hb.extend_from_slice(&ext8);
        (size64, hb)
    } else if size32 == 0 {
        (remaining, hdr8.to_vec())
    } else {
        (size32, hdr8.to_vec())
    };
    if size < header_bytes.len() as u64 {
        return Ok(HeaderRead::Fallback);
    }
    let Some(end) = file_pos.checked_add(size) else {
        return Ok(HeaderRead::Fallback);
    };
    if end > file_len {
        return Ok(HeaderRead::Fallback);
    }
    Ok(HeaderRead::Box(StreamBoxHeader {
        start: file_pos,
        size,
        header_bytes,
        typ,
    }))
}

fn read_box_into_vec<R: Read>(reader: &mut R, hdr: &StreamBoxHeader) -> Result<Vec<u8>> {
    let total = usize::try_from(hdr.size)
        .map_err(|_| CrdlError::Decrypt("box size exceeds addressable memory".into()))?;
    let mut buf = vec![0u8; total];
    let hlen = hdr.header_bytes.len();
    buf[..hlen].copy_from_slice(&hdr.header_bytes);
    reader
        .read_exact(&mut buf[hlen..])
        .map_err(|e| CrdlError::Decrypt(format!("Could not read box payload: {e}")))?;
    Ok(buf)
}

fn copy_box_through<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    hdr: &StreamBoxHeader,
) -> Result<()> {
    writer
        .write_all(&hdr.header_bytes)
        .map_err(|e| CrdlError::Decrypt(format!("Could not write box header: {e}")))?;
    let payload_len = hdr.size - hdr.header_bytes.len() as u64;
    if payload_len > 0 {
        let copied = io::copy(&mut reader.by_ref().take(payload_len), writer)
            .map_err(|e| CrdlError::Decrypt(format!("Could not copy box payload: {e}")))?;
        if copied != payload_len {
            return Err(CrdlError::Decrypt(
                "unexpected EOF while copying MP4 box".into(),
            ));
        }
    }
    Ok(())
}

struct StreamTrafWork {
    track_id: u32,
    key: [u8; 16],
    samples: Vec<(u64, usize)>,
    senc: Vec<SencSample>,
    protect_boxes: Vec<ProtectBox>,
}

fn decrypt_mp4_file_streaming(
    input: &Path,
    tmp: &Path,
    inplace: bool,
    keys: &[ContentKey],
) -> Result<StreamOutcome> {
    const STREAM_BUF_CAP: usize = 256 * 1024;
    const MAX_INTERVENING_BOX_SIZE: u64 = 16 * 1024 * 1024;

    let in_file = File::open(input)
        .map_err(|e| CrdlError::Decrypt(format!("Could not read {}: {e}", input.display())))?;
    let file_len = in_file
        .metadata()
        .map_err(|e| CrdlError::Decrypt(format!("Could not stat {}: {e}", input.display())))?
        .len();
    if file_len < 8 {
        return Err(CrdlError::Decrypt("MP4 is too short".into()));
    }

    let mut reader = BufReader::with_capacity(STREAM_BUF_CAP, in_file);
    let out_file = File::create(tmp)
        .map_err(|e| CrdlError::Decrypt(format!("Could not create {}: {e}", tmp.display())))?;
    let mut writer = BufWriter::with_capacity(STREAM_BUF_CAP, out_file);

    let mut file_pos: u64 = 0;
    let mut tracks: Option<HashMap<u32, TrackEncryption>> = None;
    let mut saw_moof = false;

    loop {
        let hdr = match read_stream_box_header(&mut reader, file_pos, file_len)? {
            HeaderRead::Eof => break,
            HeaderRead::Fallback => return Ok(StreamOutcome::Fallback),
            HeaderRead::Box(h) => h,
        };

        if &hdr.typ == b"moov" && tracks.is_none() {
            let mut moov_buf = read_box_into_vec(&mut reader, &hdr)?;
            file_pos += hdr.size;
            let moov_header =
                parse_box_header(&moov_buf, 0, moov_buf.len()).map_err(CrdlError::Decrypt)?;
            let parsed_tracks =
                parse_moov_tracks(&moov_buf, &moov_header).map_err(CrdlError::Decrypt)?;
            if parsed_tracks.is_empty() {
                if inplace {
                    return Ok(StreamOutcome::UnencryptedInPlace);
                }
                writer.write_all(&moov_buf).map_err(|e| {
                    CrdlError::Decrypt(format!("Could not write {}: {e}", tmp.display()))
                })?;
                io::copy(&mut reader, &mut writer).map_err(|e| {
                    CrdlError::Decrypt(format!("Could not copy {}: {e}", input.display()))
                })?;
                writer.flush().map_err(|e| {
                    CrdlError::Decrypt(format!("Could not flush {}: {e}", tmp.display()))
                })?;
                return Ok(StreamOutcome::Done);
            }
            for track in parsed_tracks.values() {
                if track.is_protected {
                    if let Some(offset) = track.tenc_offset {
                        if offset + 14 < moov_buf.len() {
                            moov_buf[offset + 14] = 0;
                        }
                    }
                }
            }
            writer.write_all(&moov_buf).map_err(|e| {
                CrdlError::Decrypt(format!("Could not write {}: {e}", tmp.display()))
            })?;
            tracks = Some(parsed_tracks);
            continue;
        }

        if &hdr.typ == b"moof" {
            let Some(ref track_map) = tracks else {
                // moof before moov (e.g. moov at EOF) -> fall back to in-memory path.
                return Ok(StreamOutcome::Fallback);
            };
            saw_moof = true;
            let moof_file_offset = hdr.start;
            let moof_end_offset = hdr.start + hdr.size;
            let mut moof_buf = read_box_into_vec(&mut reader, &hdr)?;
            file_pos = moof_end_offset;

            let moof_header =
                parse_box_header(&moof_buf, 0, moof_buf.len()).map_err(CrdlError::Decrypt)?;
            let moof_children = iter_boxes(&moof_buf, moof_header.payload_start, moof_header.end);

            let mut moof_works: Vec<StreamTrafWork> = Vec::new();
            for traf in moof_children.iter().filter(|b| &b.typ == b"traf") {
                let traf_children = iter_boxes(&moof_buf, traf.payload_start, traf.end);
                let Some(tfhd_box) = find_box(&traf_children, b"tfhd") else {
                    continue;
                };
                let tfhd = parse_tfhd(&moof_buf, tfhd_box).map_err(CrdlError::Decrypt)?;
                let Some(track) = track_map.get(&tfhd.track_id) else {
                    continue;
                };
                if !track.is_protected {
                    continue;
                }
                let base = match tfhd.base_data_offset {
                    None => moof_file_offset,
                    Some(off) if off == moof_file_offset => off,
                    Some(_) => return Ok(StreamOutcome::Fallback),
                };
                let Some(senc_box) = find_box(&traf_children, b"senc") else {
                    return Err(CrdlError::Decrypt(format!(
                        "traf for track {} has no senc; saiz/saio-only encryption is not supported by the built-in decryptor",
                        tfhd.track_id
                    )));
                };
                let senc = parse_senc(&moof_buf, senc_box, track).map_err(CrdlError::Decrypt)?;
                let mut trun_list = Vec::new();
                for trun_box in traf_children.iter().filter(|b| &b.typ == b"trun") {
                    trun_list.push(
                        parse_trun(&moof_buf, trun_box, tfhd.default_sample_size)
                            .map_err(CrdlError::Decrypt)?,
                    );
                }
                if trun_list.is_empty() {
                    return Err(CrdlError::Decrypt("traf contains no trun box".into()));
                }

                let mut samples = Vec::new();
                let mut next_data_offset: Option<u64> = None;
                for trun in &trun_list {
                    let mut cursor = match trun.data_offset {
                        Some(off) => {
                            let pos = i128::from(base) + i128::from(off);
                            if pos < 0 {
                                return Err(CrdlError::Decrypt(
                                    "trun data_offset points before the start of the file".into(),
                                ));
                            }
                            u64::try_from(pos).map_err(|_| {
                                CrdlError::Decrypt("trun data_offset overflows".into())
                            })?
                        }
                        None => next_data_offset.unwrap_or(base),
                    };
                    for s in &trun.samples {
                        let end = cursor
                            .checked_add(u64::from(s.size))
                            .ok_or_else(|| CrdlError::Decrypt("sample offset overflows".into()))?;
                        if end > file_len {
                            return Err(CrdlError::Decrypt(
                                "sample extends past the end of the file".into(),
                            ));
                        }
                        samples.push((cursor, s.size as usize));
                        cursor = end;
                    }
                    next_data_offset = Some(cursor);
                }
                if senc.len() < samples.len() {
                    return Err(CrdlError::Decrypt(format!(
                        "senc contains only {} entries for {} samples",
                        senc.len(),
                        samples.len()
                    )));
                }
                let key = select_key_for_kid(keys, &track.kid).ok_or_else(|| {
                    CrdlError::Decrypt(format!(
                        "No license key available for KID {}",
                        hex::encode(track.kid)
                    ))
                })?;
                let mut protect_boxes = Vec::new();
                for b in &traf_children {
                    if &b.typ == b"senc" || &b.typ == b"saiz" || &b.typ == b"saio" {
                        protect_boxes.push(ProtectBox { start: b.start });
                    }
                }
                moof_works.push(StreamTrafWork {
                    track_id: tfhd.track_id,
                    key: key.key,
                    samples,
                    senc,
                    protect_boxes,
                });
            }

            let mut min_offset: Option<u64> = None;
            let mut max_end: Option<u64> = None;
            for work in &moof_works {
                for &(offset, size) in &work.samples {
                    let end = offset + size as u64;
                    min_offset = Some(min_offset.map_or(offset, |m| m.min(offset)));
                    max_end = Some(max_end.map_or(end, |m| m.max(end)));
                }
            }

            let (Some(min_off), Some(max_end_off)) = (min_offset, max_end) else {
                for work in &moof_works {
                    for pb in &work.protect_boxes {
                        if pb.start + 8 <= moof_buf.len() {
                            moof_buf[pb.start + 4..pb.start + 8].copy_from_slice(b"free");
                        }
                    }
                }
                writer.write_all(&moof_buf).map_err(|e| {
                    CrdlError::Decrypt(format!("Could not write {}: {e}", tmp.display()))
                })?;
                continue;
            };

            if min_off < moof_end_offset {
                return Ok(StreamOutcome::Fallback);
            }

            let region_start = moof_end_offset;
            let mut region_buf: Vec<u8> = Vec::new();
            let mut mdat_ranges: Vec<(u64, u64)> = Vec::new();
            while file_pos < max_end_off {
                let next_hdr = match read_stream_box_header(&mut reader, file_pos, file_len)? {
                    HeaderRead::Box(h) => h,
                    HeaderRead::Eof | HeaderRead::Fallback => return Ok(StreamOutcome::Fallback),
                };
                if &next_hdr.typ == b"moof" || &next_hdr.typ == b"moov" {
                    return Ok(StreamOutcome::Fallback);
                }
                if &next_hdr.typ != b"mdat" && next_hdr.size > MAX_INTERVENING_BOX_SIZE {
                    return Ok(StreamOutcome::Fallback);
                }
                let payload_start = next_hdr.start + next_hdr.header_bytes.len() as u64;
                let box_end = next_hdr.start + next_hdr.size;
                if &next_hdr.typ == b"mdat" {
                    mdat_ranges.push((payload_start, box_end));
                }
                let box_len = usize::try_from(next_hdr.size).map_err(|_| {
                    CrdlError::Decrypt("box size exceeds addressable memory".into())
                })?;
                let old_len = region_buf.len();
                region_buf.resize(old_len + box_len, 0);
                let hlen = next_hdr.header_bytes.len();
                region_buf[old_len..old_len + hlen].copy_from_slice(&next_hdr.header_bytes);
                reader
                    .read_exact(&mut region_buf[old_len + hlen..])
                    .map_err(|e| CrdlError::Decrypt(format!("Could not read mdat box: {e}")))?;
                file_pos = box_end;
            }

            for work in &moof_works {
                for &(offset, size) in &work.samples {
                    let end = offset + size as u64;
                    let in_mdat = mdat_ranges
                        .iter()
                        .any(|&(p_start, b_end)| offset >= p_start && end <= b_end);
                    if !in_mdat {
                        return Ok(StreamOutcome::Fallback);
                    }
                }
            }

            for work in &moof_works {
                let track = &track_map[&work.track_id];
                for (idx, &(offset, size)) in work.samples.iter().enumerate() {
                    let Some(senc) = work.senc.get(idx) else {
                        continue;
                    };
                    let rel_start = (offset - region_start) as usize;
                    let rel_end = rel_start + size;
                    decrypt_sample(track, senc, &work.key, &mut region_buf[rel_start..rel_end])
                        .map_err(|e| CrdlError::Decrypt(format!("Sample {idx}: {e}")))?;
                }
                for pb in &work.protect_boxes {
                    if pb.start + 8 <= moof_buf.len() {
                        moof_buf[pb.start + 4..pb.start + 8].copy_from_slice(b"free");
                    }
                }
            }

            writer.write_all(&moof_buf).map_err(|e| {
                CrdlError::Decrypt(format!("Could not write {}: {e}", tmp.display()))
            })?;
            writer.write_all(&region_buf).map_err(|e| {
                CrdlError::Decrypt(format!("Could not write {}: {e}", tmp.display()))
            })?;
            continue;
        }

        copy_box_through(&mut reader, &mut writer, &hdr)?;
        file_pos += hdr.size;
    }

    if tracks.is_none() {
        return Err(CrdlError::Decrypt("MP4 contains no moov box".into()));
    }
    if !saw_moof {
        return Err(CrdlError::Decrypt(
            "MP4 contains encrypted tracks but no moof boxes (not fragmented?)".into(),
        ));
    }

    writer
        .flush()
        .map_err(|e| CrdlError::Decrypt(format!("Could not flush {}: {e}", tmp.display())))?;
    Ok(StreamOutcome::Done)
}

fn decrypt_mp4_file_in_memory(input: &Path, target: &Path, keys: &[ContentKey]) -> Result<()> {
    let mut data = fs::read(input)
        .map_err(|e| CrdlError::Decrypt(format!("Could not read {}: {e}", input.display())))?;
    decrypt_mp4_bytes(&mut data, keys)?;
    let tmp = target.with_extension(format!("dec.{}.tmp", uuid::Uuid::new_v4()));
    let mut guard = TempFileGuard::new(tmp.clone());
    fs::write(&tmp, &data)
        .map_err(|e| CrdlError::Decrypt(format!("Could not write {}: {e}", tmp.display())))?;
    fs::rename(&tmp, target)
        .map_err(|e| CrdlError::Decrypt(format!("Could not replace {}: {e}", target.display())))?;
    guard.defuse();
    Ok(())
}

/// Streams a fragmented MP4 box-by-box, decrypting it in place and replacing it
/// atomically (or writing to `output`). Falls back to in-memory decryption for
/// exotic box layouts (e.g. `moov` at EOF or non-local `base_data_offset`).
pub fn decrypt_mp4_file(input: &Path, output: Option<&Path>, keys: &[ContentKey]) -> Result<()> {
    let target = output.unwrap_or(input);
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = target.with_extension(format!("dec.{}.tmp", uuid::Uuid::new_v4()));
    let mut guard = TempFileGuard::new(tmp.clone());
    match decrypt_mp4_file_streaming(input, &tmp, output.is_none(), keys)? {
        StreamOutcome::Done => {
            fs::rename(&tmp, target).map_err(|e| {
                CrdlError::Decrypt(format!("Could not replace {}: {e}", target.display()))
            })?;
            guard.defuse();
            Ok(())
        }
        StreamOutcome::UnencryptedInPlace => Ok(()),
        StreamOutcome::Fallback => {
            drop(guard);
            decrypt_mp4_file_in_memory(input, target, keys)
        }
    }
}

/// Checks whether a file contains encrypted sample entries (`encv`/`enca`).
pub fn is_encrypted_mp4(data: &[u8]) -> bool {
    data.windows(4)
        .any(|w| w == b"encv" || w == b"enca" || w == b"tenc")
}

fn content_key_pairs(keys: &[ContentKey]) -> Vec<(String, String)> {
    let content: Vec<&ContentKey> = keys.iter().filter(|k| k.key_type == 2).collect();
    let chosen: Vec<&ContentKey> = if content.is_empty() {
        keys.iter().collect()
    } else {
        content
    };
    chosen
        .into_iter()
        .map(|k| (hex::encode(k.kid), hex::encode(k.key)))
        .collect()
}

async fn run_decrypt_tool(
    program: &std::path::Path,
    args: &[String],
    output: &std::path::Path,
) -> std::result::Result<(), String> {
    let _ = tokio::fs::remove_file(output).await;
    let result = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .await;
    let output_res = match result {
        Ok(res) => res,
        Err(e) => return Err(format!("Could not start {}: {e}", program.display())),
    };
    if !output_res.status.success() {
        let stderr = String::from_utf8_lossy(&output_res.stderr);
        let _ = tokio::fs::remove_file(output).await;
        return Err(format!(
            "{} failed (exit {}): {}",
            program.display(),
            output_res
                .status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into()),
            stderr.trim().chars().take(600).collect::<String>()
        ));
    }
    match tokio::fs::metadata(output).await {
        Ok(meta) if meta.len() > 0 => Ok(()),
        _ => {
            let _ = tokio::fs::remove_file(output).await;
            Err(format!("{} produced no output file", program.display()))
        }
    }
}

/// Decrypts a media file: prefers the built-in Rust decryptor, falls back
/// to FFmpeg (`-decryption_keys`/`-decryption_key`) if needed and then to
/// `mp4decrypt` (Bento4). On success `path` contains the decrypted
/// file.
pub async fn decrypt_file_with_fallback(
    path: &Path,
    keys: &[ContentKey],
    ffmpeg: &Path,
) -> Result<()> {
    // CPU-bound: keep it off the async threads so parallel downloads continue.
    let (owned_path, owned_keys) = (path.to_path_buf(), keys.to_vec());
    let pure_result =
        tokio::task::spawn_blocking(move || decrypt_mp4_file(&owned_path, None, &owned_keys))
            .await
            .map_err(|e| CrdlError::Decrypt(format!("decryption task failed: {e}")))?;
    match pure_result {
        Ok(()) => {
            tracing::debug!(
                "{} decrypted with the built-in Rust decryptor",
                path.display()
            );
            return Ok(());
        }
        Err(err) => {
            tracing::warn!(
                "Built-in decryptor could not decrypt {} ({err}); trying FFmpeg/mp4decrypt",
                path.display()
            );
            if keys.is_empty() {
                return Err(CrdlError::Decrypt(format!(
                    "No keys available to decrypt {} ({err})",
                    path.display()
                )));
            }
        }
    }

    let pairs = content_key_pairs(keys);
    if pairs.is_empty() {
        return Err(CrdlError::Decrypt(
            "License contained no content keys".into(),
        ));
    }
    let tmp = path.with_file_name(format!(".crdl-dec-{}.mp4", uuid::Uuid::new_v4()));
    let mut errors: Vec<String> = Vec::new();

    // 1) FFmpeg with a KID=>key dictionary (multiple keys).
    let dict = pairs
        .iter()
        .map(|(kid, key)| format!("{kid}={key}"))
        .collect::<Vec<_>>()
        .join(":");
    let ff_args = vec![
        "-nostdin".to_string(),
        "-y".to_string(),
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-decryption_keys".to_string(),
        dict.clone(),
        "-i".to_string(),
        path.to_string_lossy().to_string(),
        "-map".to_string(),
        "0".to_string(),
        "-c".to_string(),
        "copy".to_string(),
        "-f".to_string(),
        "mp4".to_string(),
        tmp.to_string_lossy().to_string(),
    ];
    match run_decrypt_tool(ffmpeg, &ff_args, &tmp).await {
        Ok(()) => {
            replace_file(&tmp, path).await?;
            tracing::info!("{} decrypted via FFmpeg (-decryption_keys)", path.display());
            return Ok(());
        }
        Err(e) => errors.push(format!("FFmpeg -decryption_keys: {e}")),
    }

    // 2) FFmpeg with a single default key.
    if pairs.len() == 1 {
        let key = &pairs[0].1;
        let ff_args_single = vec![
            "-nostdin".to_string(),
            "-y".to_string(),
            "-hide_banner".to_string(),
            "-loglevel".to_string(),
            "error".to_string(),
            "-decryption_key".to_string(),
            key.clone(),
            "-i".to_string(),
            path.to_string_lossy().to_string(),
            "-map".to_string(),
            "0".to_string(),
            "-c".to_string(),
            "copy".to_string(),
            "-f".to_string(),
            "mp4".to_string(),
            tmp.to_string_lossy().to_string(),
        ];
        match run_decrypt_tool(ffmpeg, &ff_args_single, &tmp).await {
            Ok(()) => {
                replace_file(&tmp, path).await?;
                tracing::info!("{} decrypted via FFmpeg (-decryption_key)", path.display());
                return Ok(());
            }
            Err(e) => errors.push(format!("FFmpeg -decryption_key: {e}")),
        }
    }

    // 3) mp4decrypt (Bento4), if installed.
    if let Some(mp4decrypt) = crate::util::find_in_path("mp4decrypt") {
        let mut args: Vec<String> = Vec::new();
        for (kid, key) in &pairs {
            args.push("--key".to_string());
            args.push(format!("{kid}:{key}"));
        }
        args.push(path.to_string_lossy().to_string());
        args.push(tmp.to_string_lossy().to_string());
        match run_decrypt_tool(&mp4decrypt, &args, &tmp).await {
            Ok(()) => {
                replace_file(&tmp, path).await?;
                tracing::info!("{} decrypted via mp4decrypt", path.display());
                return Ok(());
            }
            Err(e) => errors.push(format!("mp4decrypt: {e}")),
        }
    } else {
        errors.push("mp4decrypt not found in PATH".into());
    }

    let _ = tokio::fs::remove_file(&tmp).await;
    Err(CrdlError::Decrypt(format!(
        "Decryption of {} failed. {}",
        path.display(),
        errors.join(" | ")
    )))
}

async fn replace_file(from: &Path, to: &Path) -> Result<()> {
    tokio::fs::rename(from, to).await.map_err(|e| {
        CrdlError::Decrypt(format!(
            "Could not move decrypted file {} to {}: {e}",
            from.display(),
            to.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widevine::ContentKey;
    use aes::cipher::{BlockEncrypt, BlockEncryptMut, KeyInit};

    const KEY: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];
    const KID: [u8; 16] = [
        0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
        0x99,
    ];

    fn fixture_key() -> Vec<ContentKey> {
        vec![ContentKey {
            kid: KID,
            key: KEY,
            key_type: 2,
        }]
    }

    #[test]
    fn decrypts_ffmpeg_cenc_fixtures() {
        let dir = tempfile::tempdir().unwrap();
        for (name, expected_codec) in [("enc_video.mp4", "h264"), ("enc_audio.m4a", "aac")] {
            let input = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name);
            let mut data = fs::read(&input).unwrap();
            assert!(is_encrypted_mp4(&data));
            let original = data.clone();
            decrypt_mp4_bytes(&mut data, &fixture_key()).unwrap();
            assert_ne!(data, original);
            let output = dir.path().join(name);
            fs::write(&output, &data).unwrap();

            // tenc isProtected must be 0; senc/saiz/saio were turned into free.
            let tenc_pos = data.windows(4).position(|w| w == b"tenc").expect("tenc");
            assert_eq!(data[tenc_pos - 4 + 14], 0);
            assert!(!data.windows(4).any(|w| w == b"senc"));

            let out = std::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_name",
                    "-of",
                    "default=nw=1:nk=1",
                ])
                .arg(&output)
                .output()
                .expect("ffprobe must be installed");
            assert!(
                out.status.success(),
                "ffprobe failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let codec = String::from_utf8_lossy(&out.stdout).trim().to_string();
            assert_eq!(codec, expected_codec);

            // Full decoding must succeed without errors.
            let decode = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&output)
                .args(["-f", "null", "-"])
                .output()
                .expect("ffmpeg must be installed");
            assert!(
                decode.status.success(),
                "ffmpeg decoding failed: {}",
                String::from_utf8_lossy(&decode.stderr)
            );
            assert!(
                decode.stderr.is_empty(),
                "ffmpeg reported errors: {}",
                String::from_utf8_lossy(&decode.stderr)
            );
        }
    }

    #[test]
    fn errors_on_missing_key() {
        let input = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enc_video.mp4");
        let mut data = fs::read(&input).unwrap();
        let wrong = vec![ContentKey {
            kid: [0u8; 16],
            key: KEY,
            key_type: 2,
        }];
        let err = decrypt_mp4_bytes(&mut data, &wrong).unwrap_err();
        assert!(err.to_string().contains("KID"), "{err}");
    }

    #[test]
    fn cenc_ctr_matches_known_vector_and_continues_counter() {
        // AES-ECB of a zero block as reference for the first CTR keystream block.
        let iv = [0u8; 16];
        let key = [0u8; 16];
        let mut data = vec![0u8; 32];
        let mut cipher = None;
        decrypt_cenc_range(&key, &iv, &mut data, &mut cipher);
        let aes = Aes128::new(&key.into());
        let mut expected_first = GenericArray::clone_from_slice(&iv);
        BlockEncrypt::encrypt_block(&aes, &mut expected_first);
        assert_eq!(&data[..16], expected_first.as_slice());
        // The second block uses counter 1 (big endian in the last byte).
        let mut counter = iv;
        counter[15] = 1;
        let mut expected_second = GenericArray::clone_from_slice(&counter);
        BlockEncrypt::encrypt_block(&aes, &mut expected_second);
        assert_eq!(&data[16..32], expected_second.as_slice());
    }

    #[test]
    fn cbcs_pattern_semantics_with_known_ciphertext() {
        // 64 bytes of plaintext: 3 blocks encrypted, 1 block skipped
        // (cbcs crypt=1 skip=1 -> blocks 0 and 2 encrypted, blocks 1 and 3 clear).
        let key = [0x11u8; 16];
        let iv = [0x22u8; 16];
        let plain: Vec<u8> = (0..64u8).collect();
        let mut ciphertext = plain.clone();
        let mut enc = cbc::Encryptor::<Aes128>::new(&key.into(), &iv.into());
        // Encrypt block 0 (CBC chain starts with the IV)
        enc.encrypt_block_mut(GenericArray::from_mut_slice(&mut ciphertext[0..16]));
        // Block 1 skipped; block 2 uses the chain from block 0 (CBC IV = C0)
        enc.encrypt_block_mut(GenericArray::from_mut_slice(&mut ciphertext[32..48]));
        assert_eq!(&ciphertext[16..32], &plain[16..32]);
        assert_eq!(&ciphertext[48..64], &plain[48..64]);
        let mut decrypted = ciphertext.clone();
        decrypt_cbcs_range(&key, &iv, 1, 1, &mut decrypted);
        assert_eq!(decrypted, plain);

        // An incomplete trailing block stays unchanged, even with crypt=2.
        let mut short_plain = plain[..40].to_vec();
        let mut short_ct = short_plain.clone();
        let mut enc2 = cbc::Encryptor::<Aes128>::new(&key.into(), &iv.into());
        // crypt=2, skip=1: blocks 0,1 encrypted, block 2 skipped; 8 trailing bytes clear.
        enc2.encrypt_block_mut(GenericArray::from_mut_slice(&mut short_ct[0..16]));
        enc2.encrypt_block_mut(GenericArray::from_mut_slice(&mut short_ct[16..32]));
        assert_eq!(&short_ct[32..], &short_plain[32..]);
        decrypt_cbcs_range(&key, &iv, 2, 1, &mut short_ct);
        assert_eq!(short_ct, short_plain);
        short_plain.clear();
    }

    #[test]
    fn subsample_layout_validation() {
        let key = [1u8; 16];
        let iv = [2u8; 16];
        let mut sample = vec![0u8; 32];
        let track = TrackEncryption {
            scheme: Scheme::Cenc,
            crypt_byte_block: 0,
            skip_byte_block: 0,
            is_protected: true,
            per_sample_iv_size: 8,
            constant_iv: vec![],
            kid: [0u8; 16],
            tenc_offset: None,
        };
        let senc = SencSample {
            iv,
            subsamples: vec![(4, 10), (2, 100)],
        };
        let err = decrypt_sample(&track, &senc, &key, &mut sample).unwrap_err();
        assert!(err.contains("subsample"), "{err}");
    }

    #[test]
    fn streaming_decrypt_mp4_file_matches_in_memory_fixtures() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["enc_video.mp4", "enc_audio.m4a"] {
            let input = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name);
            let mut expected = fs::read(&input).unwrap();
            decrypt_mp4_bytes(&mut expected, &fixture_key()).unwrap();

            // Explicit output path
            let out_path = dir.path().join(format!("out_{name}"));
            decrypt_mp4_file(&input, Some(&out_path), &fixture_key()).unwrap();
            let streamed = fs::read(&out_path).unwrap();
            assert_eq!(streamed, expected, "mismatch for {name} (explicit output)");

            // In-place decryption (output = None)
            let inplace_path = dir.path().join(format!("inplace_{name}"));
            fs::copy(&input, &inplace_path).unwrap();
            decrypt_mp4_file(&inplace_path, None, &fixture_key()).unwrap();
            let inplace = fs::read(&inplace_path).unwrap();
            assert_eq!(inplace, expected, "mismatch for {name} (in-place)");
        }
    }

    #[test]
    fn streaming_decrypt_mp4_file_matches_in_memory_multi_fragment() {
        let dir = tempfile::tempdir().unwrap();
        let input = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enc_video.mp4");
        let fixture = fs::read(&input).unwrap();
        let top = iter_boxes(&fixture, 0, fixture.len());

        let ftyp = find_box(&top, b"ftyp").expect("ftyp");
        let moov = find_box(&top, b"moov").expect("moov");
        let moof = find_box(&top, b"moof").expect("moof");
        let mdat = top
            .iter()
            .find(|b| &b.typ == b"mdat" && b.start >= moof.end)
            .expect("mdat after moof");

        // Build a multi-fragment MP4: ftyp + moov + 5 * (moof + mdat) with a
        // small `free` box between fragments to exercise passthrough boxes too.
        let mut multi = Vec::new();
        multi.extend_from_slice(&fixture[ftyp.start..ftyp.end]);
        multi.extend_from_slice(&fixture[moov.start..moov.end]);
        for i in 0..5 {
            if i == 2 {
                // 8-byte free box
                multi.extend_from_slice(&8u32.to_be_bytes());
                multi.extend_from_slice(b"free");
            }
            multi.extend_from_slice(&fixture[moof.start..moof.end]);
            multi.extend_from_slice(&fixture[mdat.start..mdat.end]);
        }

        let mut expected = multi.clone();
        decrypt_mp4_bytes(&mut expected, &fixture_key()).unwrap();
        assert_ne!(expected, multi);

        let multi_in = dir.path().join("multi.mp4");
        let multi_out = dir.path().join("multi_dec.mp4");
        fs::write(&multi_in, &multi).unwrap();

        decrypt_mp4_file(&multi_in, Some(&multi_out), &fixture_key()).unwrap();
        let actual = fs::read(&multi_out).unwrap();
        assert_eq!(actual, expected);

        // Verify fallback path when moov is placed at EOF (after moof + mdat).
        let mut moov_at_eof = Vec::new();
        moov_at_eof.extend_from_slice(&fixture[ftyp.start..ftyp.end]);
        moov_at_eof.extend_from_slice(&fixture[moof.start..moof.end]);
        moov_at_eof.extend_from_slice(&fixture[mdat.start..mdat.end]);
        moov_at_eof.extend_from_slice(&fixture[moov.start..moov.end]);

        let mut expected_eof = moov_at_eof.clone();
        decrypt_mp4_bytes(&mut expected_eof, &fixture_key()).unwrap();
        let eof_in = dir.path().join("moov_eof.mp4");
        let eof_out = dir.path().join("moov_eof_dec.mp4");
        fs::write(&eof_in, &moov_at_eof).unwrap();
        decrypt_mp4_file(&eof_in, Some(&eof_out), &fixture_key()).unwrap();
        assert_eq!(fs::read(&eof_out).unwrap(), expected_eof);
    }
}
