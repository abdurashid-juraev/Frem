//! Pure-Rust, zero-dependency streaming ISO BMFF (MP4) muxer for H.264 (AVC) video.
//!
//! Streams length-prefixed AVCC NAL units directly into a 64-bit `mdat` box on disk
//! so memory usage stays constant regardless of recording length, then writes a
//! standards-compliant `moov` atom (using `co64` chunk offsets) upon [`Mp4Writer::finish`].

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};

/// 90 kHz media timescale (standard for H.264/MPEG, divides cleanly by 15, 24, 25, 30, 60 FPS).
pub const VIDEO_TIMESCALE: u32 = 90_000;

/// Free space (bytes) reclaimed beyond the estimated `moov` size when salvaging on a full disk,
/// growing on each retry.
const SALVAGE_RESERVES: [u64; 4] = [4 << 10, 64 << 10, 1 << 20, 16 << 20];

/// Seekable output whose length can be cut, so a recording can be salvaged on a full disk.
pub trait ResizableFile: Write + Seek {
    fn resize(&mut self, len: u64) -> io::Result<()>;
}

impl ResizableFile for File {
    fn resize(&mut self, len: u64) -> io::Result<()> {
        self.set_len(len)
    }
}

/// What a finished MP4 file actually contains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinishedMp4 {
    pub samples: usize,
    pub duration_ticks: u64,
}

impl FinishedMp4 {
    fn from_durations(durations: &[u32]) -> Self {
        Self {
            samples: durations.len(),
            duration_ticks: durations.iter().map(|&d| u64::from(d)).sum(),
        }
    }
}

/// Streaming H.264-in-MP4 writer.
pub struct Mp4Writer<W: Write + Seek> {
    writer: W,
    width: u16,
    height: u16,
    timescale: u32,
    mdat_header_pos: u64,
    mdat_data_start: u64,
    mdat_bytes_written: u64,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    sample_sizes: Vec<u32>,
    sample_offsets: Vec<u64>,
    sample_durations: Vec<u32>,
    sync_samples: Vec<u32>,
    finished: bool,
}

impl<W: Write + Seek> Mp4Writer<W> {
    /// Creates a new MP4 writer and immediately writes the `ftyp` and `mdat` headers.
    pub fn new(mut writer: W, width: u32, height: u32, timescale: u32) -> io::Result<Self> {
        let w = u16::try_from(width).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "video width exceeds u16::MAX")
        })?;
        let h = u16::try_from(height).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "video height exceeds u16::MAX")
        })?;
        if w == 0 || h == 0 || timescale == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "video dimensions and timescale must be non-zero",
            ));
        }

        // Write `ftyp` box: major brand `isom`, minor version 512, compatible brands.
        let mut ftyp = Vec::with_capacity(32);
        ftyp.extend_from_slice(b"isom");
        ftyp.extend_from_slice(&512u32.to_be_bytes());
        ftyp.extend_from_slice(b"isom");
        ftyp.extend_from_slice(b"iso2");
        ftyp.extend_from_slice(b"avc1");
        ftyp.extend_from_slice(b"mp41");
        write_box(&mut writer, *b"ftyp", &ftyp)?;

        // Write 64-bit extended-size `mdat` header: size=1, type="mdat", largesize=placeholder.
        let mdat_header_pos = writer.stream_position()?;
        writer.write_all(&1u32.to_be_bytes())?;
        writer.write_all(b"mdat")?;
        writer.write_all(&16u64.to_be_bytes())?;
        let mdat_data_start = writer.stream_position()?;

        Ok(Self {
            writer,
            width: w,
            height: h,
            timescale,
            mdat_header_pos,
            mdat_data_start,
            mdat_bytes_written: 0,
            sps: None,
            pps: None,
            sample_sizes: Vec::new(),
            sample_offsets: Vec::new(),
            sample_durations: Vec::new(),
            sync_samples: Vec::new(),
            finished: false,
        })
    }

    /// Writes a single encoded H.264 access unit given a list of raw NAL units
    /// (with or without Annex-B start codes `00 00 01` / `00 00 00 01`).
    ///
    /// `duration_ticks` is the frame duration in `timescale` units (must be >= 1).
    pub fn write_sample_nals(
        &mut self,
        nal_units: &[&[u8]],
        duration_ticks: u32,
        is_keyframe_hint: bool,
    ) -> io::Result<bool> {
        if self.finished {
            return Err(io::Error::other("Mp4Writer is already finished"));
        }

        let sample_offset = self.mdat_data_start + self.mdat_bytes_written;
        let mut sample_bytes: u32 = 0;
        let mut is_idr = is_keyframe_hint;

        for raw_nal in nal_units {
            let nal = strip_annex_b_start_code(raw_nal);
            if nal.is_empty() {
                continue;
            }
            let nal_type = nal[0] & 0x1F;
            match nal_type {
                7 => {
                    if self.sps.is_none() {
                        self.sps = Some(nal.to_vec());
                    }
                    continue;
                }
                8 => {
                    if self.pps.is_none() {
                        self.pps = Some(nal.to_vec());
                    }
                    continue;
                }
                5 => {
                    is_idr = true;
                }
                _ => {}
            }

            let nal_len = u32::try_from(nal.len()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NAL unit exceeds u32::MAX")
            })?;
            self.writer.write_all(&nal_len.to_be_bytes())?;
            self.writer.write_all(nal)?;

            let written = 4u32.checked_add(nal_len).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "sample byte count overflow")
            })?;
            sample_bytes = sample_bytes.checked_add(written).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "sample byte count overflow")
            })?;
        }

        if sample_bytes == 0 {
            return Ok(false);
        }

        self.mdat_bytes_written += u64::from(sample_bytes);
        self.sample_offsets.push(sample_offset);
        self.sample_sizes.push(sample_bytes);
        self.sample_durations.push(duration_ticks.max(1));
        if is_idr {
            self.sync_samples.push(self.sample_sizes.len() as u32);
        }

        Ok(true)
    }

    /// Returns the number of video samples written so far.
    pub fn sample_count(&self) -> usize {
        self.sample_sizes.len()
    }

    /// Updates the display duration (in `timescale` ticks) of the most recently written sample.
    /// Used by the streaming recorder when the next frame arrives so each sample's `stts` delta
    /// reflects the true wall-clock interval it remained on screen.
    pub fn set_last_sample_duration(&mut self, duration_ticks: u32) {
        if let Some(last) = self.sample_durations.last_mut() {
            *last = duration_ticks.max(1);
        }
    }

    /// Patches the `mdat` box length, appends the `moov` box, and flushes the underlying writer.
    pub fn finish(mut self) -> io::Result<W> {
        self.write_trailer()?;
        Ok(self.writer)
    }

    fn write_trailer(&mut self) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;

        if self.sample_sizes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cannot finalize MP4 with zero video frames",
            ));
        }

        let sps = self.sps.as_deref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "missing H.264 SPS NAL unit in encoded stream",
            )
        })?;
        let pps = self.pps.as_deref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "missing H.264 PPS NAL unit in encoded stream",
            )
        })?;

        let mdat_end = self.mdat_data_start + self.mdat_bytes_written;
        if self.writer.stream_position()? != mdat_end {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a video sample was only partially written",
            ));
        }
        let mdat_total_size = 16u64 + self.mdat_bytes_written;

        // Patch 64-bit mdat largesize at mdat_header_pos + 8.
        self.writer
            .seek(SeekFrom::Start(self.mdat_header_pos + 8))?;
        self.writer.write_all(&mdat_total_size.to_be_bytes())?;
        self.writer.seek(SeekFrom::Start(mdat_end))?;

        let total_duration: u64 = self.sample_durations.iter().map(|&d| u64::from(d)).sum();
        let moov = build_moov(
            self.width,
            self.height,
            self.timescale,
            total_duration,
            sps,
            pps,
            &self.sample_sizes,
            &self.sample_offsets,
            &self.sample_durations,
            &self.sync_samples,
        );
        write_box(&mut self.writer, *b"moov", &moov)?;
        self.writer.flush()
    }
}

impl<T: ResizableFile> Mp4Writer<BufWriter<T>> {
    /// Like [`Mp4Writer::finish`], but if the file cannot be completed (typically a full disk)
    /// drops just enough trailing frames to free room for the `moov` index and keeps the rest.
    ///
    /// Returns the original error if not even one frame could be made playable.
    pub fn finish_or_salvage(mut self) -> io::Result<FinishedMp4> {
        let err = match self.write_trailer() {
            Ok(()) => return Ok(FinishedMp4::from_durations(&self.sample_durations)),
            Err(e) => e,
        };
        let (Some(sps), Some(pps)) = (self.sps.take(), self.pps.take()) else {
            return Err(err);
        };

        // Discard whatever the buffer still holds: only bytes on disk can be salvaged.
        let (mut file, _unwritten) = self.writer.into_parts();
        let disk_len = file.seek(SeekFrom::End(0))?;
        let sample_end =
            |n: usize| -> u64 { self.sample_offsets[n - 1] + u64::from(self.sample_sizes[n - 1]) };

        let mut keep = self.sample_sizes.len();
        for reserve in SALVAGE_RESERVES {
            // Per sample: stsz 4 + co64 8 + stts 8 + stss 4 bytes; fixed boxes stay below 1 KiB.
            let trailer_max =
                |n: usize| 1024 + (sps.len() + pps.len()) as u64 + 24 * n as u64 + reserve;
            while keep > 0 && sample_end(keep) + trailer_max(keep) > disk_len {
                keep -= 1;
            }
            if keep == 0 {
                break;
            }

            let durations = &self.sample_durations[..keep];
            let kept = FinishedMp4::from_durations(durations);
            let sync_count = self
                .sync_samples
                .partition_point(|&idx| idx as usize <= keep);
            let moov = build_moov(
                self.width,
                self.height,
                self.timescale,
                kept.duration_ticks,
                &sps,
                &pps,
                &self.sample_sizes[..keep],
                &self.sample_offsets[..keep],
                durations,
                &self.sync_samples[..sync_count],
            );

            let mdat_end = sample_end(keep);
            let mdat_total_size = mdat_end - self.mdat_header_pos;
            let written = (|| -> io::Result<()> {
                file.resize(mdat_end)?;
                file.seek(SeekFrom::Start(self.mdat_header_pos + 8))?;
                file.write_all(&mdat_total_size.to_be_bytes())?;
                file.seek(SeekFrom::Start(mdat_end))?;
                write_box(&mut file, *b"moov", &moov)?;
                file.flush()
            })();
            if written.is_ok() {
                return Ok(kept);
            }
        }
        Err(err)
    }
}

/// Strips leading H.264 Annex-B start code (`00 00 00 01` or `00 00 01`) if present.
pub fn strip_annex_b_start_code(nal: &[u8]) -> &[u8] {
    if nal.len() >= 4 && nal[0] == 0 && nal[1] == 0 && nal[2] == 0 && nal[3] == 1 {
        &nal[4..]
    } else if nal.len() >= 3 && nal[0] == 0 && nal[1] == 0 && nal[2] == 1 {
        &nal[3..]
    } else {
        nal
    }
}

fn write_box<W: Write>(writer: &mut W, box_type: [u8; 4], payload: &[u8]) -> io::Result<()> {
    let total_len = u32::try_from(8 + payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "MP4 box exceeds 4 GiB"))?;
    writer.write_all(&total_len.to_be_bytes())?;
    writer.write_all(&box_type)?;
    writer.write_all(payload)?;
    Ok(())
}

fn append_box(dst: &mut Vec<u8>, box_type: [u8; 4], payload: &[u8]) {
    let total_len = (8 + payload.len()) as u32;
    dst.extend_from_slice(&total_len.to_be_bytes());
    dst.extend_from_slice(&box_type);
    dst.extend_from_slice(payload);
}

fn append_full_box(dst: &mut Vec<u8>, box_type: [u8; 4], version: u8, flags: u32, payload: &[u8]) {
    let total_len = (12 + payload.len()) as u32;
    dst.extend_from_slice(&total_len.to_be_bytes());
    dst.extend_from_slice(&box_type);
    dst.push(version);
    dst.push(((flags >> 16) & 0xFF) as u8);
    dst.push(((flags >> 8) & 0xFF) as u8);
    dst.push((flags & 0xFF) as u8);
    dst.extend_from_slice(payload);
}

#[allow(clippy::too_many_arguments)]
fn build_moov(
    width: u16,
    height: u16,
    timescale: u32,
    total_duration: u64,
    sps: &[u8],
    pps: &[u8],
    sample_sizes: &[u32],
    sample_offsets: &[u64],
    sample_durations: &[u32],
    sync_samples: &[u32],
) -> Vec<u8> {
    let mut moov = Vec::new();
    let duration_u32 = total_duration.min(u64::from(u32::MAX)) as u32;

    // 1. mvhd (version 0)
    let mut mvhd = Vec::with_capacity(96);
    mvhd.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    mvhd.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    mvhd.extend_from_slice(&timescale.to_be_bytes());
    mvhd.extend_from_slice(&duration_u32.to_be_bytes());
    mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd.extend_from_slice(&[0u8; 10]); // reserved
                                        // Identity matrix (3x3 fixed-point)
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        mvhd.extend_from_slice(&v.to_be_bytes());
    }
    mvhd.extend_from_slice(&[0u8; 24]); // pre_defined
    mvhd.extend_from_slice(&2u32.to_be_bytes()); // next_track_ID
    append_full_box(&mut moov, *b"mvhd", 0, 0, &mvhd);

    // 2. trak
    let mut trak = Vec::new();

    // 2a. tkhd (version 0, flags = 3: track enabled + in movie)
    let mut tkhd = Vec::with_capacity(80);
    tkhd.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    tkhd.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    tkhd.extend_from_slice(&1u32.to_be_bytes()); // track_ID
    tkhd.extend_from_slice(&0u32.to_be_bytes()); // reserved
    tkhd.extend_from_slice(&duration_u32.to_be_bytes());
    tkhd.extend_from_slice(&[0u8; 8]); // reserved
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // layer
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // volume (0 for video)
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        tkhd.extend_from_slice(&v.to_be_bytes());
    }
    tkhd.extend_from_slice(&(u32::from(width) << 16).to_be_bytes()); // width 16.16 fixed
    tkhd.extend_from_slice(&(u32::from(height) << 16).to_be_bytes()); // height 16.16 fixed
    append_full_box(&mut trak, *b"tkhd", 0, 0x0000_0003, &tkhd);

    // 2b. mdia
    let mut mdia = Vec::new();

    // mdhd (version 0)
    let mut mdhd = Vec::with_capacity(20);
    mdhd.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    mdhd.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    mdhd.extend_from_slice(&timescale.to_be_bytes());
    mdhd.extend_from_slice(&duration_u32.to_be_bytes());
    mdhd.extend_from_slice(&0x55C4u16.to_be_bytes()); // language "und"
    mdhd.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    append_full_box(&mut mdia, *b"mdhd", 0, 0, &mdhd);

    // hdlr
    let mut hdlr = Vec::with_capacity(32);
    hdlr.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    hdlr.extend_from_slice(b"vide");
    hdlr.extend_from_slice(&[0u8; 12]); // reserved
    hdlr.extend_from_slice(b"VideoHandler\0");
    append_full_box(&mut mdia, *b"hdlr", 0, 0, &hdlr);

    // minf
    let mut minf = Vec::new();

    // vmhd (flags = 1)
    let vmhd = [0u8; 8];
    append_full_box(&mut minf, *b"vmhd", 0, 1, &vmhd);

    // dinf -> dref -> url
    let mut url_box = Vec::new();
    append_full_box(&mut url_box, *b"url ", 0, 1, &[]);
    let mut dref = Vec::with_capacity(4 + url_box.len());
    dref.extend_from_slice(&1u32.to_be_bytes());
    dref.extend_from_slice(&url_box);
    let mut dinf = Vec::new();
    append_full_box(&mut dinf, *b"dref", 0, 0, &dref);
    append_box(&mut minf, *b"dinf", &dinf);

    // stbl
    let mut stbl = Vec::new();

    // stsd -> avc1 -> avcC
    let mut avcc = Vec::with_capacity(11 + sps.len() + pps.len());
    let profile_idc = sps.get(1).copied().unwrap_or(0x42);
    let profile_compat = sps.get(2).copied().unwrap_or(0xC0);
    let level_idc = sps.get(3).copied().unwrap_or(0x1F);
    avcc.push(1); // configurationVersion
    avcc.push(profile_idc);
    avcc.push(profile_compat);
    avcc.push(level_idc);
    avcc.push(0xFF); // 4-byte NAL length size minus 1 (0b111111_11)
    avcc.push(0xE1); // 1 SPS
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(sps);
    avcc.push(1); // 1 PPS
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(pps);

    let mut avc1 = Vec::with_capacity(78 + 8 + avcc.len());
    avc1.extend_from_slice(&[0u8; 6]); // reserved
    avc1.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    avc1.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    avc1.extend_from_slice(&width.to_be_bytes());
    avc1.extend_from_slice(&height.to_be_bytes());
    avc1.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
    avc1.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
    avc1.extend_from_slice(&0u32.to_be_bytes()); // reserved
    avc1.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    avc1.extend_from_slice(&[0u8; 32]); // compressorname
    avc1.extend_from_slice(&0x0018u16.to_be_bytes()); // depth 24-bit
    avc1.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined = -1
    append_box(&mut avc1, *b"avcC", &avcc);

    let mut stsd = Vec::with_capacity(4 + 8 + avc1.len());
    stsd.extend_from_slice(&1u32.to_be_bytes()); // entry_count
    append_box(&mut stsd, *b"avc1", &avc1);
    append_full_box(&mut stbl, *b"stsd", 0, 0, &stsd);

    // stts (run-length encoded sample durations)
    let mut rle_stts: Vec<(u32, u32)> = Vec::new();
    for &dur in sample_durations {
        if let Some(last) = rle_stts.last_mut() {
            if last.1 == dur {
                last.0 += 1;
                continue;
            }
        }
        rle_stts.push((1, dur));
    }
    let mut stts = Vec::with_capacity(4 + rle_stts.len() * 8);
    stts.extend_from_slice(&(rle_stts.len() as u32).to_be_bytes());
    for (count, delta) in rle_stts {
        stts.extend_from_slice(&count.to_be_bytes());
        stts.extend_from_slice(&delta.to_be_bytes());
    }
    append_full_box(&mut stbl, *b"stts", 0, 0, &stts);

    // stss (sync / keyframe table)
    if !sync_samples.is_empty() {
        let mut stss = Vec::with_capacity(4 + sync_samples.len() * 4);
        stss.extend_from_slice(&(sync_samples.len() as u32).to_be_bytes());
        for &idx in sync_samples {
            stss.extend_from_slice(&idx.to_be_bytes());
        }
        append_full_box(&mut stbl, *b"stss", 0, 0, &stss);
    }

    // stsc (1 sample per chunk, all using sample_description_index = 1)
    let mut stsc = Vec::with_capacity(16);
    stsc.extend_from_slice(&1u32.to_be_bytes()); // entry_count
    stsc.extend_from_slice(&1u32.to_be_bytes()); // first_chunk
    stsc.extend_from_slice(&1u32.to_be_bytes()); // samples_per_chunk
    stsc.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    append_full_box(&mut stbl, *b"stsc", 0, 0, &stsc);

    // stsz (per-sample byte sizes)
    let mut stsz = Vec::with_capacity(8 + sample_sizes.len() * 4);
    stsz.extend_from_slice(&0u32.to_be_bytes()); // variable sample_size
    stsz.extend_from_slice(&(sample_sizes.len() as u32).to_be_bytes());
    for &sz in sample_sizes {
        stsz.extend_from_slice(&sz.to_be_bytes());
    }
    append_full_box(&mut stbl, *b"stsz", 0, 0, &stsz);

    // co64 (64-bit chunk offsets so >4 GiB recordings work without overflow)
    let mut co64 = Vec::with_capacity(4 + sample_offsets.len() * 8);
    co64.extend_from_slice(&(sample_offsets.len() as u32).to_be_bytes());
    for &offset in sample_offsets {
        co64.extend_from_slice(&offset.to_be_bytes());
    }
    append_full_box(&mut stbl, *b"co64", 0, 0, &co64);

    append_box(&mut minf, *b"stbl", &stbl);
    append_box(&mut mdia, *b"minf", &minf);
    append_box(&mut trak, *b"mdia", &mdia);
    append_box(&mut moov, *b"trak", &trak);

    moov
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_strip_annex_b_start_code() {
        assert_eq!(
            strip_annex_b_start_code(&[0, 0, 0, 1, 0x67, 0x42]),
            &[0x67, 0x42]
        );
        assert_eq!(
            strip_annex_b_start_code(&[0, 0, 1, 0x68, 0xCE]),
            &[0x68, 0xCE]
        );
        assert_eq!(strip_annex_b_start_code(&[0x65, 0x88]), &[0x65, 0x88]);
    }

    /// In-memory "disk" that runs out of space after `capacity` bytes.
    #[derive(Clone)]
    struct SmallDisk {
        data: std::rc::Rc<std::cell::RefCell<Vec<u8>>>,
        pos: usize,
        capacity: usize,
    }

    impl Write for SmallDisk {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = buf.len().min(self.capacity.saturating_sub(self.pos));
            if n == 0 && !buf.is_empty() {
                return Err(io::Error::other("disk full"));
            }
            let mut data = self.data.borrow_mut();
            let end = self.pos + n;
            if data.len() < end {
                data.resize(end, 0);
            }
            data[self.pos..end].copy_from_slice(&buf[..n]);
            self.pos = end;
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for SmallDisk {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.pos = match to {
                SeekFrom::Start(p) => p as usize,
                SeekFrom::End(d) => (self.data.borrow().len() as i64 + d) as usize,
                SeekFrom::Current(d) => (self.pos as i64 + d) as usize,
            };
            Ok(self.pos as u64)
        }
    }

    impl ResizableFile for SmallDisk {
        fn resize(&mut self, len: u64) -> io::Result<()> {
            self.data.borrow_mut().resize(len as usize, 0);
            Ok(())
        }
    }

    const SPS: [u8; 5] = [0x67, 0x42, 0xC0, 0x1E, 0xDA];
    const PPS: [u8; 4] = [0x68, 0xCE, 0x38, 0x80];

    /// Records until the disk is full (or `max_frames`), then finishes. Returns bytes + result.
    fn record_on_small_disk(
        capacity: usize,
        max_frames: usize,
    ) -> (Vec<u8>, usize, io::Result<FinishedMp4>) {
        let disk = SmallDisk {
            data: Default::default(),
            pos: 0,
            capacity,
        };
        let data = disk.data.clone();
        let out = BufWriter::with_capacity(2048, disk);
        let mut writer = Mp4Writer::new(out, 320, 240, VIDEO_TIMESCALE).unwrap();
        let mut frame = vec![0xABu8; 700];
        for i in 0..max_frames {
            frame[0] = if i % 30 == 0 { 0x65 } else { 0x41 };
            if writer
                .write_sample_nals(&[&SPS, &PPS, &frame], 3000, i % 30 == 0)
                .is_err()
            {
                break;
            }
        }
        let accepted = writer.sample_count();
        let res = writer.finish_or_salvage();
        let bytes = data.borrow().clone();
        (bytes, accepted, res)
    }

    fn be32(b: &[u8], at: usize) -> usize {
        u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as usize
    }

    /// Checks box layout and that every indexed sample is an intact length-prefixed NAL.
    fn assert_playable(bytes: &[u8], samples: usize) {
        let mdat = be32(bytes, 0);
        let mdat_len = u64::from_be_bytes(bytes[mdat + 8..mdat + 16].try_into().unwrap()) as usize;
        let moov = mdat + mdat_len;
        assert_eq!(&bytes[moov + 4..moov + 8], b"moov");
        assert_eq!(moov + be32(bytes, moov), bytes.len());

        let co64 = moov + bytes[moov..].windows(4).position(|w| w == b"co64").unwrap();
        assert_eq!(be32(bytes, co64 + 8), samples);
        for i in 0..samples {
            let at = co64 + 12 + i * 8;
            let offset = u64::from_be_bytes(bytes[at..at + 8].try_into().unwrap()) as usize;
            assert_eq!(be32(bytes, offset), 700);
            assert!(offset + 704 <= moov);
            assert_eq!(bytes[offset + 703], 0xAB);
        }
    }

    #[test]
    fn test_full_disk_keeps_almost_all_frames_playable() {
        let (bytes, accepted, res) = record_on_small_disk(200_000, 10_000);
        let kept = res.expect("recording must be salvaged");
        assert!(kept.samples < accepted);
        // 200 kB holds about 283 frames; index + reserve may cost only a small tail.
        assert!(kept.samples > 260, "kept only {} frames", kept.samples);
        assert_eq!(kept.duration_ticks, kept.samples as u64 * 3000);
        assert!(bytes.len() <= 200_000);
        assert_playable(&bytes, kept.samples);
    }

    #[test]
    fn test_disk_filling_up_only_at_finish_is_salvaged() {
        // All 100 frames fit (about 70.5 kB) but the index does not.
        let (bytes, accepted, res) = record_on_small_disk(70_800, 100);
        assert_eq!(accepted, 100);
        let kept = res.expect("recording must be salvaged");
        assert!(kept.samples > 80 && kept.samples < 100);
        assert_playable(&bytes, kept.samples);
    }

    #[test]
    fn test_finish_or_salvage_keeps_everything_with_free_space() {
        let (bytes, _, res) = record_on_small_disk(1 << 20, 50);
        assert_eq!(
            res.unwrap(),
            FinishedMp4 {
                samples: 50,
                duration_ticks: 150_000
            }
        );
        assert_playable(&bytes, 50);
    }

    #[test]
    fn test_unsalvageable_recording_reports_error() {
        let (_, _, res) = record_on_small_disk(1500, 100);
        assert!(res.is_err());
    }

    #[test]
    fn test_mp4_writer_produces_valid_top_level_boxes() {
        let cursor = Cursor::new(Vec::<u8>::new());
        let mut writer = Mp4Writer::new(cursor, 320, 240, VIDEO_TIMESCALE).unwrap();

        let sps = [0u8, 0, 0, 1, 0x67, 0x42, 0xC0, 0x1E, 0xDA];
        let pps = [0u8, 0, 0, 1, 0x68, 0xCE, 0x38, 0x80];
        let idr = [0u8, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0xA0];
        let pframe = [0u8, 0, 0, 1, 0x41, 0x9A, 0x24, 0x6C];

        assert!(writer
            .write_sample_nals(&[&sps, &pps, &idr], 3000, true)
            .unwrap());
        writer.set_last_sample_duration(4500);
        assert!(writer.write_sample_nals(&[&pframe], 3000, false).unwrap());
        assert_eq!(writer.sample_count(), 2);
        assert_eq!(writer.sample_durations, vec![4500, 3000]);

        let bytes = writer.finish().unwrap().into_inner();
        assert!(bytes.len() > 100);

        // Verify top-level box sequence: ftyp -> mdat -> moov
        let ftyp_len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        assert_eq!(&bytes[4..8], b"ftyp");

        let mdat_pos = ftyp_len;
        assert_eq!(
            u32::from_be_bytes([
                bytes[mdat_pos],
                bytes[mdat_pos + 1],
                bytes[mdat_pos + 2],
                bytes[mdat_pos + 3]
            ]),
            1
        );
        assert_eq!(&bytes[mdat_pos + 4..mdat_pos + 8], b"mdat");
        let mdat_size = u64::from_be_bytes([
            bytes[mdat_pos + 8],
            bytes[mdat_pos + 9],
            bytes[mdat_pos + 10],
            bytes[mdat_pos + 11],
            bytes[mdat_pos + 12],
            bytes[mdat_pos + 13],
            bytes[mdat_pos + 14],
            bytes[mdat_pos + 15],
        ]) as usize;

        let moov_pos = mdat_pos + mdat_size;
        let moov_len = u32::from_be_bytes([
            bytes[moov_pos],
            bytes[moov_pos + 1],
            bytes[moov_pos + 2],
            bytes[moov_pos + 3],
        ]) as usize;
        assert_eq!(&bytes[moov_pos + 4..moov_pos + 8], b"moov");
        assert_eq!(moov_pos + moov_len, bytes.len());
    }
}
