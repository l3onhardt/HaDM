//! Pure-Rust lossless ISO-BMFF fragmented MP4 (fMP4 / CMAF) remuxer.
//!
//! Performs zero-`ffmpeg`, sub-10ms lossless track muxing for single-track and
//! separated video+audio fMP4 streams (DASH fMP4, HLS `#EXT-X-MAP` CMAF):
//! - Parses 32-bit and 64-bit (`largesize`) ISO-BMFF boxes cleanly.
//! - Merges `moov` boxes: preserves all codec/HDR descriptor boxes (`stsd`, `avcC`,
//!   `hvcC`, `av1C`, `mp4a`, `esds`, `colr`, `mdcv`, `clli`) verbatim, remaps
//!   `tkhd.track_ID` and `mvex`/`trex.track_ID` (`1, 2, ...`), and updates `mvhd`
//!   (`duration`, `next_track_ID`) and `mehd`.
//! - Interleaves `moof` + `mdat` fragments in integer microsecond decode-time order
//!   (`tfdt` / cumulative sample duration), rewrites `mfhd.sequence_number` monotonically
//!   (`1, 2, 3...`), remaps `tfhd.track_ID`, and keeps `trun` `data_offset` and
//!   `tfhd.base_data_offset` exact.
//! - Streams `mdat` payloads directly from input files to buffered disk output so peak
//!   memory stays tiny even on multi-gigabyte 4K streams.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use pdm_core::Fault;

use crate::model::RationalTime;

/// Maximum `moov` or `moof` metadata box size accepted in RAM (32 MiB safety cap).
const MAX_META_BOX_BYTES: u64 = 32 * 1024 * 1024;
/// Streaming copy buffer size for `mdat` payloads (128 KiB).
const STREAM_COPY_BUF_BYTES: usize = 128 * 1024;

/// Parsed ISO-BMFF box header within a slice or stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoxHeader {
    /// Four-character box type (e.g. `*b"ftyp"`, `*b"moov"`, `*b"moof"`, `*b"mdat"`).
    pub fourcc: [u8; 4],
    /// Byte offset where this box starts in its parent stream or slice.
    pub offset: u64,
    /// Header length in bytes (`8` for standard 32-bit size, `16` for 64-bit `largesize`).
    pub header_len: u64,
    /// Total box length in bytes (header + payload).
    pub total_len: u64,
}

impl BoxHeader {
    #[inline]
    pub const fn payload_offset(self) -> u64 {
        self.offset + self.header_len
    }

    #[inline]
    pub const fn payload_len(self) -> u64 {
        self.total_len.saturating_sub(self.header_len)
    }

    #[inline]
    pub const fn end_offset(self) -> u64 {
        self.offset + self.total_len
    }
}

/// Checks whether a file on disk begins with an ISO-BMFF fMP4 box (`ftyp`, `styp`, or `moof`).
pub fn is_fmp4_file(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut head = [0u8; 8];
    if f.read_exact(&mut head).is_err() {
        return false;
    }
    let fourcc = &head[4..8];
    fourcc == b"ftyp" || fourcc == b"styp" || fourcc == b"moof"
}

/// Checks whether an in-memory byte slice begins with an ISO-BMFF fMP4 box (`ftyp`, `styp`, `moof`).
pub fn is_fmp4_bytes(data: &[u8]) -> bool {
    if data.len() < 8 {
        return false;
    }
    let fourcc = &data[4..8];
    fourcc == b"ftyp" || fourcc == b"styp" || fourcc == b"moof"
}

/// Parses the next ISO-BMFF box header from a slice starting at `offset`.
pub fn parse_box_header_slice(data: &[u8], offset: usize) -> Result<BoxHeader, Fault> {
    if offset + 8 > data.len() {
        return Err(fmp4_err("Truncated ISO-BMFF box header"));
    }
    let size32 = u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap());
    let fourcc: [u8; 4] = data[offset + 4..offset + 8].try_into().unwrap();
    let remaining = (data.len() - offset) as u64;

    let (header_len, total_len) = if size32 == 0 {
        (8u64, remaining)
    } else if size32 == 1 {
        if offset + 16 > data.len() {
            return Err(fmp4_err("Truncated ISO-BMFF 64-bit largesize box header"));
        }
        let large = u64::from_be_bytes(data[offset + 8..offset + 16].try_into().unwrap());
        if large < 16 || large > remaining {
            return Err(fmp4_err("Invalid ISO-BMFF 64-bit largesize"));
        }
        (16u64, large)
    } else {
        let len = u64::from(size32);
        if len < 8 || len > remaining {
            return Err(fmp4_err("Invalid ISO-BMFF box size"));
        }
        (8u64, len)
    };

    Ok(BoxHeader {
        fourcc,
        offset: offset as u64,
        header_len,
        total_len,
    })
}

/// Reads the next ISO-BMFF box header from a seekable reader at `offset` (given total `file_len`).
fn read_box_header_stream<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    file_len: u64,
) -> Result<Option<BoxHeader>, Fault> {
    if offset >= file_len {
        return Ok(None);
    }
    let remaining = file_len - offset;
    if remaining < 8 {
        return Err(fmp4_err("Trailing truncated bytes at end of fMP4 stream"));
    }
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|e| fmp4_io("Failed seeking fMP4 input", e))?;
    let mut head = [0u8; 8];
    reader
        .read_exact(&mut head)
        .map_err(|e| fmp4_io("Failed reading fMP4 box header", e))?;

    let size32 = u32::from_be_bytes(head[0..4].try_into().unwrap());
    let fourcc: [u8; 4] = head[4..8].try_into().unwrap();

    let (header_len, total_len) = if size32 == 0 {
        (8u64, remaining)
    } else if size32 == 1 {
        if remaining < 16 {
            return Err(fmp4_err("Truncated 64-bit largesize header in fMP4 stream"));
        }
        let mut ext = [0u8; 8];
        reader
            .read_exact(&mut ext)
            .map_err(|e| fmp4_io("Failed reading fMP4 64-bit largesize", e))?;
        let large = u64::from_be_bytes(ext);
        if large < 16 || large > remaining {
            return Err(fmp4_err("Out-of-bounds 64-bit largesize in fMP4 stream"));
        }
        (16u64, large)
    } else {
        let len = u64::from(size32);
        if len < 8 || len > remaining {
            return Err(fmp4_err("Out-of-bounds 32-bit box size in fMP4 stream"));
        }
        (8u64, len)
    };

    Ok(Some(BoxHeader {
        fourcc,
        offset,
        header_len,
        total_len,
    }))
}

/// Encodes an ISO-BMFF box (automatically using 64-bit `largesize` if `payload.len() + 8 > u32::MAX`).
pub fn encode_box(fourcc: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let std_total = payload.len() as u64 + 8;
    if std_total <= u64::from(u32::MAX) {
        let mut out = Vec::with_capacity(std_total as usize);
        out.extend_from_slice(&(std_total as u32).to_be_bytes());
        out.extend_from_slice(&fourcc);
        out.extend_from_slice(payload);
        out
    } else {
        let large_total = payload.len() as u64 + 16;
        let mut out = Vec::with_capacity(large_total as usize);
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&fourcc);
        out.extend_from_slice(&large_total.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }
}

/// Child box range inside a parent payload slice.
fn iterate_child_boxes(payload: &[u8]) -> Result<Vec<BoxHeader>, Fault> {
    let mut boxes = Vec::new();
    let mut off = 0usize;
    while off < payload.len() {
        let hdr = parse_box_header_slice(payload, off)?;
        boxes.push(hdr);
        off = hdr.end_offset() as usize;
    }
    Ok(boxes)
}

#[derive(Clone, Debug)]
struct TrackInfo {
    orig_track_id: u32,
    new_track_id: u32,
    mdhd_timescale: u64,
    default_sample_duration: u32,
    rewritten_trak: Vec<u8>,
    rewritten_trex: Vec<u8>,
}

#[derive(Clone, Debug)]
struct FragmentIndex {
    input_idx: usize,
    frag_ordinal: usize,
    moof_offset: u64,
    moof_len: u64,
    mdat_offset: u64,
    mdat_len: u64,
    /// Interleaving timestamp in exact integer microseconds.
    decode_time_us: u64,
    /// Primary mapped output track_ID for deterministic tie-breaking.
    primary_track_id: u32,
}

struct ScannedTrackFile {
    path: PathBuf,
    ftyp: Option<Vec<u8>>,
    mvhd: Vec<u8>,
    mvhd_timescale: u64,
    tracks: Vec<TrackInfo>,
    fragments: Vec<FragmentIndex>,
    max_end_time_us: u64,
}

/// Losslessly muxes one or more fMP4 track files (e.g. video.mp4 + audio.mp4, or single-track
/// CMAF fMP4) into a single valid fragmented `.mp4` output file using pure Rust (zero `ffmpeg`).
///
/// Returns the final written byte length on success.
pub fn mux_fmp4_files(input_paths: &[PathBuf], output_path: &Path) -> Result<u64, Fault> {
    if input_paths.is_empty() {
        return Err(fmp4_err("Cannot mux zero fMP4 input files"));
    }

    let mut next_track_id: u32 = 1;
    let mut scanned_files: Vec<ScannedTrackFile> = Vec::with_capacity(input_paths.len());
    let mut track_id_maps: Vec<HashMap<u32, u32>> = Vec::with_capacity(input_paths.len());

    // Pass 1: Scan box headers & `moov` metadata across every input file (skipping `mdat` bodies)
    for (input_idx, path) in input_paths.iter().enumerate() {
        let scanned = scan_fmp4_file(input_idx, path, &mut next_track_id)?;
        let mut id_map = HashMap::new();
        for t in &scanned.tracks {
            id_map.insert(t.orig_track_id, t.new_track_id);
        }
        track_id_maps.push(id_map);
        scanned_files.push(scanned);
    }

    // Build merged `ftyp`
    let merged_ftyp = build_merged_ftyp(&scanned_files);

    // Compute exact integer presentation duration across all tracks
    let global_end_us = scanned_files
        .iter()
        .map(|s| s.max_end_time_us)
        .max()
        .unwrap_or(0);

    let mvhd_timescale = scanned_files
        .first()
        .map(|s| s.mvhd_timescale)
        .unwrap_or(1_000)
        .max(1);
    let mvhd_duration_ticks = RationalTime::from_micros(global_end_us)
        .rescale(mvhd_timescale)
        .ticks;

    // Build merged `moov` (`mvhd` + all remapped `trak`s + `mvex` with `mehd` & remapped `trex`s)
    let merged_moov = build_merged_moov(
        &scanned_files,
        mvhd_timescale,
        mvhd_duration_ticks,
        next_track_id,
    )?;

    // Gather & stably interleave all fragments by integer decode timestamp (`decode_time_us`)
    let mut all_frags: Vec<FragmentIndex> = scanned_files
        .iter()
        .flat_map(|s| s.fragments.iter().cloned())
        .collect();
    if all_frags.is_empty() {
        return Err(fmp4_err(
            "Input MP4 has no moof/mdat fragments (non-fragmented MP4 requires fallback muxer)",
        ));
    }

    all_frags.sort_by_key(|f| (f.decode_time_us, f.primary_track_id, f.frag_ordinal));

    // Pass 2: Stream `ftyp`, merged `moov`, and rewritten `moof` + raw `mdat` chunks to disk
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| fmp4_io("Failed to create fMP4 output directory", e))?;
    }

    let out_file = File::create(output_path)
        .map_err(|e| fmp4_io("Failed to create fMP4 output file", e))?;
    let mut writer = BufWriter::with_capacity(STREAM_COPY_BUF_BYTES, out_file);
    let mut out_pos: u64 = 0;

    writer
        .write_all(&merged_ftyp)
        .map_err(|e| fmp4_io("Failed writing ftyp box", e))?;
    out_pos += merged_ftyp.len() as u64;

    writer
        .write_all(&merged_moov)
        .map_err(|e| fmp4_io("Failed writing moov box", e))?;
    out_pos += merged_moov.len() as u64;

    // Open input readers once for sequential/seek streaming
    let mut readers: Vec<BufReader<File>> = Vec::with_capacity(scanned_files.len());
    for sf in &scanned_files {
        let f = File::open(&sf.path).map_err(|e| fmp4_io("Failed opening fMP4 input", e))?;
        readers.push(BufReader::with_capacity(STREAM_COPY_BUF_BYTES, f));
    }

    let mut copy_buf = vec![0u8; STREAM_COPY_BUF_BYTES];

    for (seq_idx, frag) in all_frags.iter().enumerate() {
        let seq_number = (seq_idx as u32).saturating_add(1);
        let reader = &mut readers[frag.input_idx];
        let id_map = &track_id_maps[frag.input_idx];

        // Read `moof` box bytes
        reader
            .seek(SeekFrom::Start(frag.moof_offset))
            .map_err(|e| fmp4_io("Failed seeking moof box", e))?;
        let mut moof_bytes = vec![0u8; frag.moof_len as usize];
        reader
            .read_exact(&mut moof_bytes)
            .map_err(|e| fmp4_io("Failed reading moof box", e))?;

        // Distance between original moof end and original mdat start (normally 0)
        let old_gap = frag
            .mdat_offset
            .checked_sub(frag.moof_offset + frag.moof_len)
            .ok_or_else(|| fmp4_err("mdat appears before end of its moof"))?;

        rewrite_moof_in_place(
            &mut moof_bytes,
            seq_number,
            id_map,
            frag.moof_offset,
            out_pos,
            old_gap,
        )?;

        writer
            .write_all(&moof_bytes)
            .map_err(|e| fmp4_io("Failed writing moof box", e))?;
        out_pos += moof_bytes.len() as u64;

        // Stream `mdat` bytes directly from input to output without loading whole mdat into RAM
        reader
            .seek(SeekFrom::Start(frag.mdat_offset))
            .map_err(|e| fmp4_io("Failed seeking mdat box", e))?;
        let mut remaining = frag.mdat_len;
        while remaining > 0 {
            let chunk = (remaining as usize).min(copy_buf.len());
            reader
                .read_exact(&mut copy_buf[..chunk])
                .map_err(|e| fmp4_io("Failed reading mdat payload", e))?;
            writer
                .write_all(&copy_buf[..chunk])
                .map_err(|e| fmp4_io("Failed writing mdat payload", e))?;
            remaining -= chunk as u64;
            out_pos += chunk as u64;
        }
    }

    writer
        .flush()
        .map_err(|e| fmp4_io("Failed flushing muxed fMP4 output", e))?;
    Ok(out_pos)
}

/// Convenience helper for muxing in-memory fMP4 track buffers (each `init` + ordered fragments)
/// directly to an output file path.
pub fn mux_fmp4_buffers(tracks: &[(&[u8], &[&[u8]])], output_path: &Path) -> Result<u64, Fault> {
    let temp_dir = output_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".fmp4_buf_tmp_{}", std::process::id()));
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| fmp4_io("Failed to create temp buffer dir", e))?;

    let mut paths = Vec::with_capacity(tracks.len());
    for (idx, (init, frags)) in tracks.iter().enumerate() {
        let p = temp_dir.join(format!("t{idx}.mp4"));
        let mut f = File::create(&p).map_err(|e| fmp4_io("Failed to create temp track", e))?;
        f.write_all(init)
            .map_err(|e| fmp4_io("Failed to write temp init", e))?;
        for seg in *frags {
            f.write_all(seg)
                .map_err(|e| fmp4_io("Failed to write temp frag", e))?;
        }
        f.flush()
            .map_err(|e| fmp4_io("Failed to flush temp track", e))?;
        paths.push(p);
    }

    let result = mux_fmp4_files(&paths, output_path);
    let _ = std::fs::remove_dir_all(&temp_dir);
    result
}

fn scan_fmp4_file(
    input_idx: usize,
    path: &Path,
    next_track_id: &mut u32,
) -> Result<ScannedTrackFile, Fault> {
    let file = File::open(path).map_err(|e| fmp4_io("Failed to open fMP4 input file", e))?;
    let file_len = file
        .metadata()
        .map_err(|e| fmp4_io("Failed to stat fMP4 input file", e))?
        .len();
    let mut reader = BufReader::with_capacity(64 * 1024, file);

    let mut ftyp: Option<Vec<u8>> = None;
    let mut moov_parsed: Option<(Vec<u8>, u64, Vec<TrackInfo>)> = None;
    let mut tracks_by_orig_id: HashMap<u32, (u32, u64, u32)> = HashMap::new();
    let mut cumulative_ticks: HashMap<u32, u64> = HashMap::new();
    let mut fragments: Vec<FragmentIndex> = Vec::new();
    let mut pending_moof: Option<(BoxHeader, u64, u32, u64)> = None;
    let mut max_end_time_us: u64 = 0;

    let mut offset: u64 = 0;
    while let Some(hdr) = read_box_header_stream(&mut reader, offset, file_len)? {
        match &hdr.fourcc {
            b"ftyp" => {
                if ftyp.is_none() {
                    ftyp = Some(read_box_bytes(&mut reader, hdr)?);
                }
            }
            b"moov" => {
                if moov_parsed.is_none() {
                    let moov_bytes = read_box_bytes(&mut reader, hdr)?;
                    let parsed = parse_and_remap_moov(&moov_bytes, next_track_id)?;
                    for t in &parsed.2 {
                        tracks_by_orig_id.insert(
                            t.orig_track_id,
                            (t.new_track_id, t.mdhd_timescale, t.default_sample_duration),
                        );
                    }
                    moov_parsed = Some(parsed);
                }
            }
            b"moof" => {
                if moov_parsed.is_none() {
                    return Err(fmp4_err("Encountered moof before moov in fMP4 input"));
                }
                let moof_bytes = read_box_bytes(&mut reader, hdr)?;
                let (decode_us, primary_new_id, end_us) =
                    inspect_moof_timing(&moof_bytes, &tracks_by_orig_id, &mut cumulative_ticks)?;
                max_end_time_us = max_end_time_us.max(end_us);
                pending_moof = Some((hdr, decode_us, primary_new_id, end_us));
            }
            b"mdat" => {
                if let Some((moof_hdr, decode_us, primary_new_id, _end_us)) = pending_moof.take() {
                    let frag_ordinal = fragments.len();
                    fragments.push(FragmentIndex {
                        input_idx,
                        frag_ordinal,
                        moof_offset: moof_hdr.offset,
                        moof_len: moof_hdr.total_len,
                        mdat_offset: hdr.offset,
                        mdat_len: hdr.total_len,
                        decode_time_us: decode_us,
                        primary_track_id: primary_new_id,
                    });
                } else {
                    // Non-fragmented mdat without preceding moof -> decline fast path cleanly
                    return Err(fmp4_err(
                        "Encountered standalone mdat without preceding moof (non-fragmented MP4)",
                    ));
                }
            }
            b"styp" | b"sidx" | b"free" | b"skip" | b"prft" | b"emsg" | b"mfra" | b"udta"
            | b"meta" => {
                // Allowed top-level housekeeping boxes skipped cleanly
            }
            _ => {
                // Unknown top-level box: skip cleanly without failing
            }
        }
        offset = hdr.end_offset();
    }

    let Some((mvhd, mvhd_timescale, tracks)) = moov_parsed else {
        return Err(fmp4_err("Input fMP4 file is missing a moov box"));
    };
    if tracks.is_empty() {
        return Err(fmp4_err("Input fMP4 moov contains zero tracks"));
    }

    Ok(ScannedTrackFile {
        path: path.to_path_buf(),
        ftyp,
        mvhd,
        mvhd_timescale,
        tracks,
        fragments,
        max_end_time_us,
    })
}

fn read_box_bytes<R: Read + Seek>(reader: &mut R, hdr: BoxHeader) -> Result<Vec<u8>, Fault> {
    if hdr.total_len > MAX_META_BOX_BYTES {
        return Err(fmp4_err("ISO-BMFF metadata box exceeds 32 MiB safety cap"));
    }
    reader
        .seek(SeekFrom::Start(hdr.offset))
        .map_err(|e| fmp4_io("Failed seeking metadata box", e))?;
    let mut buf = vec![0u8; hdr.total_len as usize];
    reader
        .read_exact(&mut buf)
        .map_err(|e| fmp4_io("Failed reading metadata box", e))?;
    Ok(buf)
}

fn parse_and_remap_moov(
    moov_bytes: &[u8],
    next_track_id: &mut u32,
) -> Result<(Vec<u8>, u64, Vec<TrackInfo>), Fault> {
    let moov_hdr = parse_box_header_slice(moov_bytes, 0)?;
    let payload = &moov_bytes[moov_hdr.header_len as usize..moov_hdr.total_len as usize];
    let children = iterate_child_boxes(payload)?;

    let mut mvhd_box: Option<Vec<u8>> = None;
    let mut mvhd_timescale: u64 = 1_000;
    let mut raw_traks: Vec<&[u8]> = Vec::new();
    let mut trex_by_orig_id: HashMap<u32, (Vec<u8>, u32)> = HashMap::new();

    for child in &children {
        let slice = &payload[child.offset as usize..child.end_offset() as usize];
        match &child.fourcc {
            b"mvhd" => {
                let mvhd_payload = &slice[child.header_len as usize..];
                mvhd_timescale = read_mvhd_timescale(mvhd_payload)?;
                mvhd_box = Some(slice.to_vec());
            }
            b"trak" => {
                raw_traks.push(slice);
            }
            b"mvex" => {
                let mvex_payload = &slice[child.header_len as usize..];
                for mvex_child in iterate_child_boxes(mvex_payload)? {
                    if &mvex_child.fourcc == b"trex" {
                        let trex_slice =
                            &mvex_payload[mvex_child.offset as usize..mvex_child.end_offset() as usize];
                        let trex_payload = &trex_slice[mvex_child.header_len as usize..];
                        if trex_payload.len() >= 24 {
                            let tid = u32::from_be_bytes(trex_payload[4..8].try_into().unwrap());
                            let def_dur =
                                u32::from_be_bytes(trex_payload[12..16].try_into().unwrap());
                            trex_by_orig_id.insert(tid, (trex_slice.to_vec(), def_dur));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mvhd = mvhd_box.ok_or_else(|| fmp4_err("moov box is missing mvhd"))?;
    let mut tracks = Vec::with_capacity(raw_traks.len());

    for raw_trak in raw_traks {
        let assigned_id = *next_track_id;
        *next_track_id = next_track_id
            .checked_add(1)
            .ok_or_else(|| fmp4_err("Track ID overflow"))?;

        let (orig_track_id, mdhd_timescale, rewritten_trak) =
            rewrite_trak_box(raw_trak, assigned_id)?;

        let (rewritten_trex, default_sample_duration) =
            if let Some((mut trex_bytes, def_dur)) = trex_by_orig_id.remove(&orig_track_id) {
                let trex_hdr = parse_box_header_slice(&trex_bytes, 0)?;
                let id_off = trex_hdr.header_len as usize + 4;
                if id_off + 4 <= trex_bytes.len() {
                    trex_bytes[id_off..id_off + 4].copy_from_slice(&assigned_id.to_be_bytes());
                }
                (trex_bytes, def_dur)
            } else {
                (synthesize_trex(assigned_id), 0)
            };

        tracks.push(TrackInfo {
            orig_track_id,
            new_track_id: assigned_id,
            mdhd_timescale: mdhd_timescale.max(1),
            default_sample_duration,
            rewritten_trak,
            rewritten_trex,
        });
    }

    Ok((mvhd, mvhd_timescale, tracks))
}

fn rewrite_trak_box(raw_trak: &[u8], new_track_id: u32) -> Result<(u32, u64, Vec<u8>), Fault> {
    let hdr = parse_box_header_slice(raw_trak, 0)?;
    let mut out = raw_trak.to_vec();
    let payload_start = hdr.header_len as usize;
    let payload = &raw_trak[payload_start..hdr.total_len as usize];
    let children = iterate_child_boxes(payload)?;

    let mut orig_track_id: Option<u32> = None;
    let mut mdhd_timescale: u64 = 1_000;

    for child in &children {
        let abs_start = payload_start + child.offset as usize;
        let abs_payload = abs_start + child.header_len as usize;
        let child_payload_len = child.payload_len() as usize;

        match &child.fourcc {
            b"tkhd" => {
                if child_payload_len < 24 {
                    return Err(fmp4_err("Truncated tkhd box"));
                }
                let version = out[abs_payload];
                let tid_rel = if version == 1 { 20 } else { 12 };
                if tid_rel + 4 > child_payload_len {
                    return Err(fmp4_err("Truncated tkhd track_ID field"));
                }
                let tid_abs = abs_payload + tid_rel;
                orig_track_id = Some(u32::from_be_bytes(
                    out[tid_abs..tid_abs + 4].try_into().unwrap(),
                ));
                out[tid_abs..tid_abs + 4].copy_from_slice(&new_track_id.to_be_bytes());
            }
            b"mdia" => {
                let mdia_payload = &raw_trak[abs_payload..abs_start + child.total_len as usize];
                for m_child in iterate_child_boxes(mdia_payload)? {
                    if &m_child.fourcc == b"mdhd" {
                        let mdhd_p = &mdia_payload
                            [(m_child.offset + m_child.header_len) as usize..m_child.end_offset() as usize];
                        mdhd_timescale = read_mdhd_timescale(mdhd_p)?;
                    }
                }
            }
            _ => {}
        }
    }

    let orig_id = orig_track_id.ok_or_else(|| fmp4_err("trak box is missing tkhd"))?;
    Ok((orig_id, mdhd_timescale, out))
}

fn read_mvhd_timescale(payload: &[u8]) -> Result<u64, Fault> {
    if payload.len() < 20 {
        return Err(fmp4_err("Truncated mvhd box"));
    }
    let version = payload[0];
    let ts_off = if version == 1 { 20 } else { 12 };
    if payload.len() < ts_off + 4 {
        return Err(fmp4_err("Truncated mvhd timescale"));
    }
    Ok(u64::from(u32::from_be_bytes(
        payload[ts_off..ts_off + 4].try_into().unwrap(),
    ))
    .max(1))
}

fn read_mdhd_timescale(payload: &[u8]) -> Result<u64, Fault> {
    if payload.len() < 20 {
        return Err(fmp4_err("Truncated mdhd box"));
    }
    let version = payload[0];
    let ts_off = if version == 1 { 20 } else { 12 };
    if payload.len() < ts_off + 4 {
        return Err(fmp4_err("Truncated mdhd timescale"));
    }
    Ok(u64::from(u32::from_be_bytes(
        payload[ts_off..ts_off + 4].try_into().unwrap(),
    ))
    .max(1))
}

fn synthesize_trex(track_id: u32) -> Vec<u8> {
    let mut payload = [0u8; 24];
    payload[4..8].copy_from_slice(&track_id.to_be_bytes());
    payload[8..12].copy_from_slice(&1u32.to_be_bytes()); // default_sample_description_index = 1
    encode_box(*b"trex", &payload)
}

fn build_merged_ftyp(scanned: &[ScannedTrackFile]) -> Vec<u8> {
    let mut major = *b"isom";
    let mut minor: u32 = 0x0000_0200;
    let mut brands: Vec<[u8; 4]> = Vec::new();

    if let Some(raw_ftyp) = scanned.iter().find_map(|s| s.ftyp.as_deref())
        && let Ok(hdr) = parse_box_header_slice(raw_ftyp, 0)
    {
        let p = &raw_ftyp[hdr.header_len as usize..hdr.total_len as usize];
        if p.len() >= 8 {
            major.copy_from_slice(&p[0..4]);
            minor = u32::from_be_bytes(p[4..8].try_into().unwrap());
            let mut off = 8;
            while off + 4 <= p.len() {
                let b: [u8; 4] = p[off..off + 4].try_into().unwrap();
                if !brands.contains(&b) {
                    brands.push(b);
                }
                off += 4;
            }
        }
    }

    // Also merge compatible brands from remaining inputs and ensure iso5/iso6/mp41 support
    for s in scanned {
        if let Some(raw_ftyp) = s.ftyp.as_deref()
            && let Ok(hdr) = parse_box_header_slice(raw_ftyp, 0)
        {
            let p = &raw_ftyp[hdr.header_len as usize..hdr.total_len as usize];
            let mut off = 8;
            while off + 4 <= p.len() {
                let b: [u8; 4] = p[off..off + 4].try_into().unwrap();
                if !brands.contains(&b) {
                    brands.push(b);
                }
                off += 4;
            }
        }
    }

    for required in [*b"isom", *b"iso2", *b"iso5", *b"iso6", *b"mp41"] {
        if !brands.contains(&required) {
            brands.push(required);
        }
    }

    let mut payload = Vec::with_capacity(8 + brands.len() * 4);
    payload.extend_from_slice(&major);
    payload.extend_from_slice(&minor.to_be_bytes());
    for b in brands {
        payload.extend_from_slice(&b);
    }
    encode_box(*b"ftyp", &payload)
}

fn build_merged_moov(
    scanned: &[ScannedTrackFile],
    mvhd_timescale: u64,
    mvhd_duration_ticks: u64,
    next_track_id: u32,
) -> Result<Vec<u8>, Fault> {
    let mut mvhd = scanned[0].mvhd.clone();
    update_mvhd_fields(&mut mvhd, mvhd_duration_ticks, next_track_id)?;

    let mut mvex_payload = Vec::new();
    // Write version-1 `mehd` (Movie Extends Header) with exact 64-bit fragment_duration
    if mvhd_duration_ticks > 0 {
        let mut mehd_p = [0u8; 12];
        mehd_p[0] = 1; // version 1 (64-bit duration)
        mehd_p[4..12].copy_from_slice(&mvhd_duration_ticks.to_be_bytes());
        mvex_payload.extend_from_slice(&encode_box(*b"mehd", &mehd_p));
    }
    for sf in scanned {
        for t in &sf.tracks {
            mvex_payload.extend_from_slice(&t.rewritten_trex);
        }
    }
    let mvex_box = encode_box(*b"mvex", &mvex_payload);

    let mut moov_payload = Vec::new();
    moov_payload.extend_from_slice(&mvhd);
    for sf in scanned {
        for t in &sf.tracks {
            let mut trak = t.rewritten_trak.clone();
            let track_mvhd_dur = RationalTime::from_micros(sf.max_end_time_us)
                .rescale(mvhd_timescale)
                .ticks;
            update_tkhd_duration(&mut trak, track_mvhd_dur);
            moov_payload.extend_from_slice(&trak);
        }
    }
    moov_payload.extend_from_slice(&mvex_box);

    Ok(encode_box(*b"moov", &moov_payload))
}

fn update_mvhd_fields(
    mvhd_box: &mut [u8],
    duration_ticks: u64,
    next_track_id: u32,
) -> Result<(), Fault> {
    let hdr = parse_box_header_slice(mvhd_box, 0)?;
    let p_off = hdr.header_len as usize;
    let p_len = hdr.payload_len() as usize;
    if p_len < 100 {
        return Err(fmp4_err("Truncated mvhd box payload"));
    }
    let version = mvhd_box[p_off];
    if version == 1 {
        if p_len < 112 {
            return Err(fmp4_err("Truncated version-1 mvhd box payload"));
        }
        mvhd_box[p_off + 24..p_off + 32].copy_from_slice(&duration_ticks.to_be_bytes());
        mvhd_box[p_off + 108..p_off + 112].copy_from_slice(&next_track_id.to_be_bytes());
    } else {
        let dur32 = u32::try_from(duration_ticks).unwrap_or(u32::MAX);
        mvhd_box[p_off + 16..p_off + 20].copy_from_slice(&dur32.to_be_bytes());
        mvhd_box[p_off + 96..p_off + 100].copy_from_slice(&next_track_id.to_be_bytes());
    }
    Ok(())
}

fn update_tkhd_duration(trak_box: &mut [u8], mvhd_duration_ticks: u64) {
    let Ok(hdr) = parse_box_header_slice(trak_box, 0) else {
        return;
    };
    let p_start = hdr.header_len as usize;
    let Ok(children) = iterate_child_boxes(&trak_box[p_start..hdr.total_len as usize]) else {
        return;
    };
    for child in children {
        if &child.fourcc == b"tkhd" {
            let abs_p = p_start + child.offset as usize + child.header_len as usize;
            let p_len = child.payload_len() as usize;
            if p_len >= 36 && trak_box[abs_p] == 1 {
                trak_box[abs_p + 28..abs_p + 36]
                    .copy_from_slice(&mvhd_duration_ticks.to_be_bytes());
            } else if p_len >= 24 && trak_box[abs_p] == 0 {
                let dur32 = u32::try_from(mvhd_duration_ticks).unwrap_or(u32::MAX);
                trak_box[abs_p + 20..abs_p + 24].copy_from_slice(&dur32.to_be_bytes());
            }
            break;
        }
    }
}

/// Inspects a `moof` box to extract its earliest integer decode time (in microseconds),
/// its primary mapped track ID, and its end time (in microseconds).
fn inspect_moof_timing(
    moof_bytes: &[u8],
    tracks_by_orig_id: &HashMap<u32, (u32, u64, u32)>,
    cumulative_ticks: &mut HashMap<u32, u64>,
) -> Result<(u64, u32, u64), Fault> {
    let moof_hdr = parse_box_header_slice(moof_bytes, 0)?;
    let payload = &moof_bytes[moof_hdr.header_len as usize..moof_hdr.total_len as usize];
    let children = iterate_child_boxes(payload)?;

    let mut earliest_us: Option<u64> = None;
    let mut primary_new_id: Option<u32> = None;
    let mut max_end_us: u64 = 0;

    for child in &children {
        if &child.fourcc != b"traf" {
            continue;
        }
        let traf_payload = &payload[(child.offset + child.header_len) as usize..child.end_offset() as usize];
        let traf_children = iterate_child_boxes(traf_payload)?;

        let mut orig_tid: Option<u32> = None;
        let mut tfhd_def_dur: Option<u32> = None;
        let mut tfdt_ticks: Option<u64> = None;
        let mut frag_dur_ticks: u64 = 0;

        for tc in &traf_children {
            let tp = &traf_payload[(tc.offset + tc.header_len) as usize..tc.end_offset() as usize];
            match &tc.fourcc {
                b"tfhd" => {
                    if tp.len() < 8 {
                        return Err(fmp4_err("Truncated tfhd box"));
                    }
                    let flags = u32::from_be_bytes([0, tp[1], tp[2], tp[3]]);
                    let tid = u32::from_be_bytes(tp[4..8].try_into().unwrap());
                    orig_tid = Some(tid);
                    let mut cursor = 8usize;
                    if (flags & 0x000001) != 0 {
                        cursor += 8; // base_data_offset
                    }
                    if (flags & 0x000002) != 0 {
                        cursor += 4; // sample_description_index
                    }
                    if (flags & 0x000008) != 0 && cursor + 4 <= tp.len() {
                        tfhd_def_dur =
                            Some(u32::from_be_bytes(tp[cursor..cursor + 4].try_into().unwrap()));
                    }
                }
                b"tfdt" => {
                    if tp.len() >= 8 {
                        let ver = tp[0];
                        if ver == 1 && tp.len() >= 12 {
                            tfdt_ticks =
                                Some(u64::from_be_bytes(tp[4..12].try_into().unwrap()));
                        } else if ver == 0 {
                            tfdt_ticks =
                                Some(u64::from(u32::from_be_bytes(tp[4..8].try_into().unwrap())));
                        }
                    }
                }
                b"trun" => {
                    let fallback_dur = tfhd_def_dur.unwrap_or_else(|| {
                        orig_tid
                            .and_then(|id| tracks_by_orig_id.get(&id).map(|t| t.2))
                            .unwrap_or(0)
                    });
                    frag_dur_ticks =
                        frag_dur_ticks.saturating_add(sum_trun_duration(tp, fallback_dur));
                }
                _ => {}
            }
        }

        let Some(tid) = orig_tid else {
            return Err(fmp4_err("traf box is missing tfhd"));
        };
        let &(new_tid, timescale, _) = tracks_by_orig_id
            .get(&tid)
            .ok_or_else(|| fmp4_err("traf references unknown track_ID not in moov"))?;

        let start_ticks = match tfdt_ticks {
            Some(t) => t,
            None => *cumulative_ticks.get(&tid).unwrap_or(&0),
        };
        let end_ticks = start_ticks.saturating_add(frag_dur_ticks);
        cumulative_ticks.insert(tid, end_ticks);

        let start_us = RationalTime::new(start_ticks, timescale).to_micros();
        let end_us = RationalTime::new(end_ticks, timescale).to_micros();

        if earliest_us.is_none_or(|cur| start_us < cur) {
            earliest_us = Some(start_us);
            primary_new_id = Some(new_tid);
        }
        max_end_us = max_end_us.max(end_us);
    }

    let decode_us = earliest_us.ok_or_else(|| fmp4_err("moof box contains no traf"))?;
    let p_tid = primary_new_id.unwrap_or(1);
    Ok((decode_us, p_tid, max_end_us))
}

fn sum_trun_duration(tp: &[u8], default_sample_duration: u32) -> u64 {
    if tp.len() < 8 {
        return 0;
    }
    let flags = u32::from_be_bytes([0, tp[1], tp[2], tp[3]]);
    let sample_count = u32::from_be_bytes(tp[4..8].try_into().unwrap());
    let has_data_offset = (flags & 0x000001) != 0;
    let has_first_sample_flags = (flags & 0x000004) != 0;
    let has_sample_duration = (flags & 0x000100) != 0;
    let has_sample_size = (flags & 0x000200) != 0;
    let has_sample_flags = (flags & 0x000400) != 0;
    let has_sample_cto = (flags & 0x000800) != 0;

    if !has_sample_duration {
        return u64::from(sample_count).saturating_mul(u64::from(default_sample_duration));
    }

    let mut cursor = 8usize;
    if has_data_offset {
        cursor += 4;
    }
    if has_first_sample_flags {
        cursor += 4;
    }

    let entry_stride = (usize::from(has_sample_duration)
        + usize::from(has_sample_size)
        + usize::from(has_sample_flags)
        + usize::from(has_sample_cto))
        * 4;

    let mut total: u64 = 0;
    for _ in 0..sample_count {
        if cursor + entry_stride > tp.len() {
            break;
        }
        let d = u32::from_be_bytes(tp[cursor..cursor + 4].try_into().unwrap());
        total = total.saturating_add(u64::from(d));
        cursor += entry_stride;
    }
    total
}

/// Rewrites `mfhd.sequence_number`, `tfhd.track_ID`, optional `tfhd.base_data_offset`,
/// and adjusts `trun.data_offset` if there was a non-zero gap between `moof` and `mdat`.
fn rewrite_moof_in_place(
    moof_bytes: &mut [u8],
    new_seq_number: u32,
    id_map: &HashMap<u32, u32>,
    old_moof_offset: u64,
    new_moof_offset: u64,
    old_moof_to_mdat_gap: u64,
) -> Result<(), Fault> {
    let moof_hdr = parse_box_header_slice(moof_bytes, 0)?;
    let payload_start = moof_hdr.header_len as usize;
    let children = iterate_child_boxes(&moof_bytes[payload_start..moof_hdr.total_len as usize])?;

    for child in children {
        let abs_start = payload_start + child.offset as usize;
        let abs_p = abs_start + child.header_len as usize;
        let p_len = child.payload_len() as usize;

        match &child.fourcc {
            b"mfhd" => {
                if p_len < 8 {
                    return Err(fmp4_err("Truncated mfhd box"));
                }
                moof_bytes[abs_p + 4..abs_p + 8].copy_from_slice(&new_seq_number.to_be_bytes());
            }
            b"traf" => {
                let traf_children =
                    iterate_child_boxes(&moof_bytes[abs_p..abs_start + child.total_len as usize])?;
                let mut had_base_data_offset = false;

                for tc in traf_children {
                    let tc_abs_p = abs_p + tc.offset as usize + tc.header_len as usize;
                    let tc_p_len = tc.payload_len() as usize;

                    match &tc.fourcc {
                        b"tfhd" => {
                            if tc_p_len < 8 {
                                return Err(fmp4_err("Truncated tfhd box"));
                            }
                            let flags = u32::from_be_bytes([
                                0,
                                moof_bytes[tc_abs_p + 1],
                                moof_bytes[tc_abs_p + 2],
                                moof_bytes[tc_abs_p + 3],
                            ]);
                            let orig_tid = u32::from_be_bytes(
                                moof_bytes[tc_abs_p + 4..tc_abs_p + 8].try_into().unwrap(),
                            );
                            let new_tid = *id_map.get(&orig_tid).ok_or_else(|| {
                                fmp4_err("tfhd references unknown track_ID during rewrite")
                            })?;
                            moof_bytes[tc_abs_p + 4..tc_abs_p + 8]
                                .copy_from_slice(&new_tid.to_be_bytes());

                            // If `base_data_offset_present` (0x000001) is set, relocate offset to new output position
                            if (flags & 0x000001) != 0 {
                                had_base_data_offset = true;
                                if tc_p_len < 16 {
                                    return Err(fmp4_err("Truncated tfhd base_data_offset"));
                                }
                                let old_bdo = u64::from_be_bytes(
                                    moof_bytes[tc_abs_p + 8..tc_abs_p + 16].try_into().unwrap(),
                                );
                                let rel_from_moof = old_bdo
                                    .checked_sub(old_moof_offset)
                                    .ok_or_else(|| {
                                        fmp4_err("Unsupported tfhd base_data_offset before moof")
                                    })?;
                                let adjusted_rel = rel_from_moof
                                    .checked_sub(old_moof_to_mdat_gap)
                                    .unwrap_or(rel_from_moof);
                                let new_bdo = new_moof_offset.saturating_add(adjusted_rel);
                                moof_bytes[tc_abs_p + 8..tc_abs_p + 16]
                                    .copy_from_slice(&new_bdo.to_be_bytes());
                            }
                        }
                        b"trun"
                            if !had_base_data_offset
                                && old_moof_to_mdat_gap > 0
                                && tc_p_len >= 12 =>
                        {
                            let flags = u32::from_be_bytes([
                                0,
                                moof_bytes[tc_abs_p + 1],
                                moof_bytes[tc_abs_p + 2],
                                moof_bytes[tc_abs_p + 3],
                            ]);
                            if (flags & 0x000001) != 0 {
                                let old_do = i32::from_be_bytes(
                                    moof_bytes[tc_abs_p + 8..tc_abs_p + 12].try_into().unwrap(),
                                );
                                let gap_i32 = i32::try_from(old_moof_to_mdat_gap)
                                    .map_err(|_| fmp4_err("moof-to-mdat gap exceeds i32"))?;
                                let new_do = old_do.checked_sub(gap_i32).ok_or_else(|| {
                                    fmp4_err("trun data_offset underflow after gap removal")
                                })?;
                                moof_bytes[tc_abs_p + 8..tc_abs_p + 12]
                                    .copy_from_slice(&new_do.to_be_bytes());
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    Ok(())
}

fn fmp4_err(msg: impl Into<String>) -> Fault {
    Fault::new("FMP4_MUX_UNSUPPORTED", msg, false)
}

fn fmp4_io(prefix: &str, err: io::Error) -> Fault {
    Fault::storage_error(format!("{prefix}: {err}"), false)
}
