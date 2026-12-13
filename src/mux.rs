//! Minimal MP4 (ISO BMFF) writer for a single video track.
//!
//! Clips are saved from the ring buffer in one pass: `ftyp`, `mdat`, then
//! `moov` built from the sample table we already have in memory. No re-encode,
//! no seek-back, no external muxer.
//!
//! Deliberately video-only for now; an audio track slots in as a second `trak`
//! once the capture path is proven.

use anyhow::{Result, bail};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

/// Media timescale: 10 MHz, i.e. plain 100 ns ticks, matching the packet PTS
/// exactly and avoiding rounding drift.
const TS: u32 = 10_000_000;

pub enum CodecConfig {
    Avc {
        sps: Vec<u8>,
        pps: Vec<u8>,
    },
    Hevc {
        vps: Vec<u8>,
        sps: Vec<u8>,
        pps: Vec<u8>,
    },
}

pub struct VideoTrackInfo {
    pub width: u32,
    pub height: u32,
    pub codec: CodecConfig,
}

pub struct Sample {
    pub pts: i64,
    pub dur: i64,
    pub keyframe: bool,
    /// Length-prefixed NAL units (4-byte big-endian lengths).
    pub data: Vec<u8>,
}

pub struct AacTrackInfo {
    /// AudioSpecificConfig (`DecoderSpecificInfo`) from the encoder.
    pub asc: Vec<u8>,
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate: u32,
}

pub struct AacSample {
    pub pts: i64,
    pub dur: i64,
    /// One raw AAC access unit (no ADTS header).
    pub data: Vec<u8>,
}

// ---------------------------------------------------------------------------
// box helpers
// ---------------------------------------------------------------------------

fn begin(out: &mut Vec<u8>, kind: &[u8; 4]) -> usize {
    let pos = out.len();
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(kind);
    pos
}

fn end(out: &mut Vec<u8>, pos: usize) {
    let size = (out.len() - pos) as u32;
    out[pos..pos + 4].copy_from_slice(&size.to_be_bytes());
}

fn full(
    out: &mut Vec<u8>,
    kind: &[u8; 4],
    version: u8,
    flags: u32,
    body: impl FnOnce(&mut Vec<u8>),
) {
    let pos = begin(out, kind);
    out.push(version);
    out.extend_from_slice(&flags.to_be_bytes()[1..]);
    body(out);
    end(out, pos);
}

fn container(out: &mut Vec<u8>, kind: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let pos = begin(out, kind);
    body(out);
    end(out, pos);
}

fn u16be(v: u16) -> [u8; 2] {
    v.to_be_bytes()
}
fn u32be(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}

fn matrix_identity(out: &mut Vec<u8>) {
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn now_1904() -> u32 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (unix + 2_082_844_800) as u32
}

// ---------------------------------------------------------------------------
// codec config boxes
// ---------------------------------------------------------------------------

fn avcc(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(16 + sps.len() + pps.len());
    let pos = begin(&mut b, b"avcC");
    b.push(1); // configurationVersion
    // profile / compatibility / level come from the SPS payload
    b.push(*sps.get(1).unwrap_or(&0x64));
    b.push(*sps.get(2).unwrap_or(&0x00));
    b.push(*sps.get(3).unwrap_or(&0x1f));
    b.push(0xff); // 6 bits reserved | lengthSizeMinusOne = 3
    b.push(0xe1); // 3 bits reserved | numOfSPS = 1
    b.extend_from_slice(&u16be(sps.len() as u16));
    b.extend_from_slice(sps);
    b.push(1); // numOfPPS
    b.extend_from_slice(&u16be(pps.len() as u16));
    b.extend_from_slice(pps);
    end(&mut b, pos);
    b
}

/// ISO BMFF `colr` (`nclx`) box for SDR BT.709, studio-range video.
fn colr_bt709_limited() -> Vec<u8> {
    let mut b = Vec::with_capacity(19);
    let pos = begin(&mut b, b"colr");
    b.extend_from_slice(b"nclx");
    b.extend_from_slice(&u16be(1)); // colour primaries: BT.709
    b.extend_from_slice(&u16be(1)); // transfer characteristics: BT.709
    b.extend_from_slice(&u16be(1)); // matrix coefficients: BT.709
    b.push(0); // full_range_flag = 0 (limited range), reserved bits = 0
    end(&mut b, pos);
    b
}

fn hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Vec<u8> {
    // profile_tier_level lives at NAL offset 3 (2-byte header + 1 byte of SPS
    // params). Everything below mirrors ISO/IEC 14496-15 8.3.3.1.
    let ptl = |i: usize| *sps.get(i).unwrap_or(&0);
    let profile_space_tier_idc = ptl(3);
    let compat = [ptl(4), ptl(5), ptl(6), ptl(7)];
    let constraint = [ptl(8), ptl(9), ptl(10), ptl(11), ptl(12), ptl(13)];
    let level = ptl(14);

    let mut b = Vec::with_capacity(32 + vps.len() + sps.len() + pps.len());
    let pos = begin(&mut b, b"hvcC");
    b.push(1); // configurationVersion
    b.push(profile_space_tier_idc);
    b.extend_from_slice(&compat);
    b.extend_from_slice(&constraint);
    b.push(level);
    b.extend_from_slice(&u16be(0xf000)); // reserved(4) | min_spatial_segmentation_idc = 0
    b.push(0xfc); // reserved(6) | parallelismType = 0
    b.push(0xfd); // reserved(6) | chromaFormat = 1 (4:2:0)
    b.push(0xf8); // reserved(5) | bitDepthLumaMinus8 = 0
    b.push(0xf8); // reserved(5) | bitDepthChromaMinus8 = 0
    b.extend_from_slice(&u16be(0)); // avgFrameRate
    b.push(0x0f); // constantFrameRate=0, numTemporalLayers=1, temporalIdNested=1, lengthSizeMinusOne=3
    b.push(3); // numOfArrays
    for (nal_type, data) in [(0x20u8, vps), (0x21, sps), (0x22, pps)] {
        b.push(0x80 | nal_type); // array_completeness=1, reserved=0, NAL_unit_type
        b.extend_from_slice(&u16be(1)); // numNalus
        b.extend_from_slice(&u16be(data.len() as u16));
        b.extend_from_slice(data);
    }
    end(&mut b, pos);
    b
}

// ---------------------------------------------------------------------------
// writer
// ---------------------------------------------------------------------------

pub fn write_video_mp4(path: &Path, info: &VideoTrackInfo, samples: &[Sample]) -> Result<()> {
    write_mp4(path, info, samples, None)
}

/// Write a clip with a video track and, optionally, one AAC audio track.
///
/// Layout stays `ftyp | mdat | moov`. Each track's samples occupy one chunk, so
/// the audio chunk offset is simply the video payload size past the mdat start.
pub fn write_mp4(
    path: &Path,
    info: &VideoTrackInfo,
    samples: &[Sample],
    audio: Option<(&AacTrackInfo, &[AacSample])>,
) -> Result<()> {
    if samples.is_empty() {
        bail!("nothing to mux: empty sample list");
    }

    // Duration of sample i is the distance to the next PTS. Trusting a fixed
    // per-sample duration would make the whole clip play too fast whenever the
    // encoder dropped frames (PTS gaps), so the timeline is rebuilt from the
    // timestamps themselves and only the final sample falls back to its own
    // duration.
    let v_entries: Vec<(i64, i64)> = samples.iter().map(|s| (s.pts, s.dur)).collect();
    let v_durations = timeline(&v_entries);
    let total_v: i64 = v_durations.iter().sum();

    let (a_durations, total_a) = match audio {
        Some((_, frames)) if !frames.is_empty() => {
            let entries: Vec<(i64, i64)> = frames.iter().map(|f| (f.pts, f.dur)).collect();
            let durs = timeline(&entries);
            let total = durs.iter().sum();
            (durs, total)
        }
        _ => (Vec::new(), 0),
    };
    let has_audio = !a_durations.is_empty();
    let total = total_v.max(total_a);

    // --- mdat -------------------------------------------------------------
    let mut mdat = Vec::with_capacity(
        samples.iter().map(|s| s.data.len()).sum::<usize>()
            + audio
                .map(|(_, f)| f.iter().map(|s| s.data.len()).sum::<usize>())
                .unwrap_or(0)
            + 8,
    );
    let mdat_pos = begin(&mut mdat, b"mdat");
    let video_bytes: usize = samples.iter().map(|s| s.data.len()).sum();
    for s in samples {
        mdat.extend_from_slice(&s.data);
    }
    if let Some((_, frames)) = audio {
        for f in frames {
            mdat.extend_from_slice(&f.data);
        }
    }
    end(&mut mdat, mdat_pos);

    // --- ftyp -------------------------------------------------------------
    let mut ftyp = Vec::new();
    let pos = begin(&mut ftyp, b"ftyp");
    ftyp.extend_from_slice(b"isom");
    ftyp.extend_from_slice(&u32be(0x200));
    let mut brands: Vec<&[u8; 4]> = vec![b"isom", b"iso2", b"mp41"];
    brands.push(if has_audio { b"mp42" } else { b"avc1" });
    for brand in brands {
        ftyp.extend_from_slice(brand);
    }
    end(&mut ftyp, pos);

    // --- moov -------------------------------------------------------------
    let mut moov = Vec::new();
    let moov_pos = begin(&mut moov, b"moov");

    let created = now_1904();
    full(&mut moov, b"mvhd", 0, 0, |b| {
        b.extend_from_slice(&u32be(created));
        b.extend_from_slice(&u32be(created));
        b.extend_from_slice(&u32be(1000));
        b.extend_from_slice(&u32be((total as u64 * 1000 / TS as u64) as u32));
        b.extend_from_slice(&u32be(0x0001_0000)); // rate 1.0
        b.extend_from_slice(&u16be(0x0100)); // volume 1.0
        b.extend_from_slice(&[0; 2]);
        b.extend_from_slice(&[0; 8]);
        matrix_identity(b);
        b.extend_from_slice(&[0; 24]);
        b.extend_from_slice(&u32be(if has_audio { 3 } else { 2 })); // next_track_ID
    });

    let video_patch = page_trak(
        &mut moov,
        info,
        samples,
        &v_durations,
        created,
        total_v.min(u32::MAX as i64 - 1) as u32,
        1,
    );
    let audio_patch = match audio {
        Some((info, frames)) if has_audio => Some(page_audio_trak(
            &mut moov,
            info,
            frames,
            &a_durations,
            created,
            total_a.min(u32::MAX as i64 - 1) as u32,
            2,
        )),
        _ => None,
    };

    end(&mut moov, moov_pos);

    // --- assemble ---------------------------------------------------------
    // Layout is ftyp | mdat | moov, so each track's single chunk starts at a
    // known offset: video right after both headers, audio right after the video
    // payload. The positions inside moov were recorded while serializing stco,
    // which is far safer than scanning for a magic value.
    let mut w = BufWriter::new(File::create(path)?);
    w.write_all(&ftyp)?;
    let mdat_payload_offset = (ftyp.len() + 8) as u64;
    w.write_all(&mdat)?;

    let mut moov = moov;
    patch_stco(&mut moov, video_patch, mdat_payload_offset)?;
    if let Some(pos) = audio_patch {
        patch_stco(&mut moov, pos, mdat_payload_offset + video_bytes as u64)?;
    }
    w.write_all(&moov)?;
    w.flush()?;
    Ok(())
}

fn patch_stco(moov: &mut [u8], at: usize, offset: u64) -> Result<()> {
    if at + 4 > moov.len() {
        bail!("internal error: stco patch offset out of range");
    }
    if offset > u32::MAX as u64 {
        bail!("clip too large for 32-bit chunk offsets ({} bytes)", offset);
    }
    moov[at..at + 4].copy_from_slice(&(offset as u32).to_be_bytes());
    Ok(())
}

/// Durations from PTS deltas, with the last sample keeping its own duration.
fn timeline(entries: &[(i64, i64)]) -> Vec<i64> {
    let mut out = Vec::with_capacity(entries.len());
    for w in entries.windows(2) {
        let d = w[1].0 - w[0].0;
        out.push(if d > 0 { d } else { w[0].1.max(1) });
    }
    if let Some(last) = entries.last() {
        out.push(last.1.max(1));
    }
    out
}

/// Serialize the video `trak`. Returns the absolute index inside `moov` of the
/// `stco` chunk-offset field that the caller must patch once the mdat payload
/// position is known.
fn page_trak(
    moov: &mut Vec<u8>,
    info: &VideoTrackInfo,
    samples: &[Sample],
    durations: &[i64],
    created: u32,
    total: u32,
    track_id: u32,
) -> usize {
    let mut patch_at = 0usize;
    container(moov, b"trak", |b| {
        full(b, b"tkhd", 0, 0x000003, |b| {
            b.extend_from_slice(&u32be(created));
            b.extend_from_slice(&u32be(created));
            b.extend_from_slice(&u32be(track_id));
            b.extend_from_slice(&[0; 4]);
            b.extend_from_slice(&u32be((total as u64 * 1000 / TS as u64) as u32));
            b.extend_from_slice(&[0; 8]);
            b.extend_from_slice(&u16be(0)); // layer
            b.extend_from_slice(&u16be(0)); // alternate_group
            b.extend_from_slice(&u16be(0)); // volume (video)
            b.extend_from_slice(&u16be(0));
            matrix_identity(b);
            b.extend_from_slice(&u32be(info.width << 16));
            b.extend_from_slice(&u32be(info.height << 16));
        });

        container(b, b"mdia", |b| {
            full(b, b"mdhd", 0, 0, |b| {
                b.extend_from_slice(&u32be(created));
                b.extend_from_slice(&u32be(created));
                b.extend_from_slice(&u32be(TS));
                b.extend_from_slice(&u32be(total));
                b.extend_from_slice(&u16be(0x55c4)); // 'und'
                b.extend_from_slice(&u16be(0));
            });
            full(b, b"hdlr", 0, 0, |b| {
                b.extend_from_slice(&u32be(0));
                b.extend_from_slice(b"vide");
                b.extend_from_slice(&[0; 12]);
                b.extend_from_slice(b"VideoHandler\0");
            });

            container(b, b"minf", |b| {
                full(b, b"vmhd", 0, 1, |b| {
                    b.extend_from_slice(&u16be(0));
                    b.extend_from_slice(&[0; 6]);
                });
                container(b, b"dinf", |b| {
                    full(b, b"dref", 0, 0, |b| {
                        b.extend_from_slice(&u32be(1));
                        full(b, b"url ", 0, 1, |_| {});
                    });
                });

                container(b, b"stbl", |b| {
                    // stsd
                    full(b, b"stsd", 0, 0, |b| {
                        b.extend_from_slice(&u32be(1));
                        let fourcc: &[u8; 4] = match info.codec {
                            CodecConfig::Avc { .. } => b"avc1",
                            CodecConfig::Hevc { .. } => b"hvc1",
                        };
                        let entry = begin(b, fourcc);
                        b.extend_from_slice(&[0; 6]); // reserved
                        b.extend_from_slice(&u16be(1)); // data_reference_index
                        b.extend_from_slice(&u16be(0)); // pre_defined
                        b.extend_from_slice(&u16be(0)); // reserved
                        b.extend_from_slice(&[0; 12]); // pre_defined
                        b.extend_from_slice(&u16be(info.width as u16));
                        b.extend_from_slice(&u16be(info.height as u16));
                        b.extend_from_slice(&u32be(0x0048_0000)); // 72 dpi
                        b.extend_from_slice(&u32be(0x0048_0000));
                        b.extend_from_slice(&u32be(0)); // reserved
                        b.extend_from_slice(&u16be(1)); // frame_count
                        b.extend_from_slice(&[0; 32]); // compressor name
                        b.extend_from_slice(&u16be(0x0018)); // depth
                        b.extend_from_slice(&u16be(0xffff)); // pre_defined = -1
                        match &info.codec {
                            CodecConfig::Avc { sps, pps } => b.extend_from_slice(&avcc(sps, pps)),
                            CodecConfig::Hevc { vps, sps, pps } => {
                                b.extend_from_slice(&hvcc(vps, sps, pps))
                            }
                        }
                        b.extend_from_slice(&colr_bt709_limited());
                        end(b, entry);
                    });

                    // stts (run-length encoded durations)
                    full(b, b"stts", 0, 0, |b| {
                        write_stts(b, durations);
                    });

                    // stss (sync samples)
                    full(b, b"stss", 0, 0, |b| {
                        let keys: Vec<u32> = samples
                            .iter()
                            .enumerate()
                            .filter(|(_, s)| s.keyframe)
                            .map(|(i, _)| (i + 1) as u32)
                            .collect();
                        b.extend_from_slice(&u32be(keys.len() as u32));
                        for k in keys {
                            b.extend_from_slice(&u32be(k));
                        }
                    });

                    // stsc: one chunk holding every sample
                    write_stsc(b, samples.len());

                    // stsz
                    full(b, b"stsz", 0, 0, |b| {
                        b.extend_from_slice(&u32be(0)); // sample_size = 0 → per-sample
                        b.extend_from_slice(&u32be(samples.len() as u32));
                        for s in samples {
                            b.extend_from_slice(&u32be(s.data.len() as u32));
                        }
                    });

                    // stco (single entry, patched after mdat is written)
                    patch_at = write_stco(b);
                });
            });
        });
    });
    patch_at
}

/// Serialize the AAC `trak`. Same shape as the video track, minus visual
/// fields, plus an `esds` decoder config.
fn page_audio_trak(
    moov: &mut Vec<u8>,
    info: &AacTrackInfo,
    samples: &[AacSample],
    durations: &[i64],
    created: u32,
    total: u32,
    track_id: u32,
) -> usize {
    let mut patch_at = 0usize;
    container(moov, b"trak", |b| {
        full(b, b"tkhd", 0, 0x000003, |b| {
            b.extend_from_slice(&u32be(created));
            b.extend_from_slice(&u32be(created));
            b.extend_from_slice(&u32be(track_id));
            b.extend_from_slice(&[0; 4]);
            b.extend_from_slice(&u32be((total as u64 * 1000 / TS as u64) as u32));
            b.extend_from_slice(&[0; 8]);
            b.extend_from_slice(&u16be(0)); // layer
            b.extend_from_slice(&u16be(0)); // alternate_group
            b.extend_from_slice(&u16be(0x0100)); // volume 1.0
            b.extend_from_slice(&u16be(0));
            matrix_identity(b);
            b.extend_from_slice(&u32be(0));
            b.extend_from_slice(&u32be(0));
        });

        container(b, b"mdia", |b| {
            full(b, b"mdhd", 0, 0, |b| {
                b.extend_from_slice(&u32be(created));
                b.extend_from_slice(&u32be(created));
                b.extend_from_slice(&u32be(TS));
                b.extend_from_slice(&u32be(total));
                b.extend_from_slice(&u16be(0x55c4)); // 'und'
                b.extend_from_slice(&u16be(0));
            });
            full(b, b"hdlr", 0, 0, |b| {
                b.extend_from_slice(&u32be(0));
                b.extend_from_slice(b"soun");
                b.extend_from_slice(&[0; 12]);
                b.extend_from_slice(b"SoundHandler\0");
            });

            container(b, b"minf", |b| {
                full(b, b"smhd", 0, 0, |b| {
                    b.extend_from_slice(&u16be(0)); // balance
                    b.extend_from_slice(&u16be(0)); // reserved
                });
                container(b, b"dinf", |b| {
                    full(b, b"dref", 0, 0, |b| {
                        b.extend_from_slice(&u32be(1));
                        full(b, b"url ", 0, 1, |_| {});
                    });
                });

                container(b, b"stbl", |b| {
                    full(b, b"stsd", 0, 0, |b| {
                        b.extend_from_slice(&u32be(1));
                        let entry = begin(b, b"mp4a");
                        b.extend_from_slice(&[0; 6]); // reserved
                        b.extend_from_slice(&u16be(1)); // data_reference_index
                        b.extend_from_slice(&[0; 8]); // reserved
                        b.extend_from_slice(&u16be(info.channels));
                        b.extend_from_slice(&u16be(16)); // sample size
                        b.extend_from_slice(&u16be(0)); // pre_defined
                        b.extend_from_slice(&u16be(0)); // reserved
                        // 16.16 fixed-point sample rate
                        b.extend_from_slice(&u32be(info.sample_rate << 16));
                        b.extend_from_slice(&esds(&info.asc, info.bitrate));
                        end(b, entry);
                    });

                    full(b, b"stts", 0, 0, |b| {
                        write_stts(b, durations);
                    });

                    write_stsc(b, samples.len());

                    full(b, b"stsz", 0, 0, |b| {
                        b.extend_from_slice(&u32be(0));
                        b.extend_from_slice(&u32be(samples.len() as u32));
                        for s in samples {
                            b.extend_from_slice(&u32be(s.data.len() as u32));
                        }
                    });

                    patch_at = write_stco(b);
                });
            });
        });
    });
    patch_at
}

fn write_stts(b: &mut Vec<u8>, durations: &[i64]) {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for d in durations {
        let d = (*d).max(1) as u32;
        match runs.last_mut() {
            Some((count, delta)) if *delta == d => *count += 1,
            _ => runs.push((1, d)),
        }
    }
    b.extend_from_slice(&u32be(runs.len() as u32));
    for (count, delta) in runs {
        b.extend_from_slice(&u32be(count));
        b.extend_from_slice(&u32be(delta));
    }
}

fn write_stsc(b: &mut Vec<u8>, sample_count: usize) {
    full(b, b"stsc", 0, 0, |b| {
        b.extend_from_slice(&u32be(1));
        b.extend_from_slice(&u32be(1)); // first_chunk
        b.extend_from_slice(&u32be(sample_count as u32));
        b.extend_from_slice(&u32be(1)); // sample_description_index
    });
}

/// Write an `stco` with a single placeholder entry; returns the byte offset of
/// that entry inside the surrounding moov buffer.
fn write_stco(b: &mut Vec<u8>) -> usize {
    let mut patch_at = 0usize;
    full(b, b"stco", 0, 0, |b| {
        b.extend_from_slice(&u32be(1));
        patch_at = b.len();
        b.extend_from_slice(&u32be(0)); // patched by caller
    });
    patch_at
}

/// MPEG-4 `esds` with an AAC `DecoderSpecificInfo`.
fn esds(asc: &[u8], bitrate: u32) -> Vec<u8> {
    let mut b = Vec::new();
    let pos = begin(&mut b, b"esds");
    b.extend_from_slice(&[0, 0, 0, 0]); // version + flags

    let mut dcd = Vec::new();
    dcd.push(0x40); // objectTypeIndication: MPEG-4 AAC
    dcd.push(0x15); // streamType: audio (5) << 2 | 1
    dcd.extend_from_slice(&[0, 0, 0]); // bufferSizeDB
    dcd.extend_from_slice(&u32be(bitrate)); // maxBitrate
    dcd.extend_from_slice(&u32be(bitrate)); // avgBitrate
    dcd.push(0x05); // DecoderSpecificInfo
    dcd.push(asc.len() as u8);
    dcd.extend_from_slice(asc);

    let mut es = Vec::new();
    es.extend_from_slice(&u16be(0)); // ES_ID
    es.push(0); // no dependency, no URL, no OCR
    es.push(0x04); // DecoderConfigDescriptor
    es.push(dcd.len() as u8);
    es.extend_from_slice(&dcd);
    es.push(0x06); // SLConfigDescriptor
    es.push(1);
    es.push(0x02);

    b.push(0x03); // ES_Descriptor
    b.push(es.len() as u8);
    b.extend_from_slice(&es);
    end(&mut b, pos);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_clip() -> Vec<Sample> {
        // Two samples with deliberately unequal PTS spacing.
        vec![
            Sample {
                pts: 0,
                dur: 333_333,
                keyframe: true,
                data: vec![0, 0, 0, 2, 0x65, 0x88],
            },
            Sample {
                pts: 333_333,
                dur: 333_333,
                keyframe: false,
                data: vec![0, 0, 0, 2, 0x41, 0x01],
            },
            Sample {
                pts: 700_000,
                dur: 333_333,
                keyframe: false,
                data: vec![0, 0, 0, 2, 0x41, 0x02],
            },
        ]
    }

    #[test]
    fn chunk_offset_points_at_mdat_payload() {
        let path = std::env::temp_dir().join("vidyaclips_mux_offset_test.mp4");
        let info = VideoTrackInfo {
            width: 1920,
            height: 1080,
            codec: CodecConfig::Avc {
                sps: vec![0x67, 0x64, 0x00, 0x1f, 0xac],
                pps: vec![0x68, 0xee],
            },
        };
        write_video_mp4(&path, &info, &tiny_clip()).unwrap();
        let data = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        // Layout: ftyp | mdat | moov
        assert_eq!(&data[4..8], b"ftyp");
        let mdat_size = u32::from_be_bytes(data[32..36].try_into().unwrap());
        assert_eq!(&data[36..40], b"mdat");
        let moov_at = 32 + mdat_size as usize;
        assert_eq!(&data[moov_at + 4..moov_at + 8], b"moov");

        // stco body: version/flags(4) count(4) offset(4)
        let colr = data.windows(4).position(|w| w == b"colr").unwrap();
        assert_eq!(&data[colr + 4..colr + 8], b"nclx");
        assert_eq!(&data[colr + 8..colr + 14], &[0, 1, 0, 1, 0, 1]);
        assert_eq!(data[colr + 14], 0, "SDR video uses limited range");

        let stco = data.windows(4).position(|w| w == b"stco").unwrap();
        let count = u32::from_be_bytes(data[stco + 8..stco + 12].try_into().unwrap());
        let offset = u32::from_be_bytes(data[stco + 12..stco + 16].try_into().unwrap());
        assert_eq!(count, 1);
        assert_eq!(
            offset as usize,
            32 + 8,
            "chunk must start after mdat header"
        );
    }

    #[test]
    fn durations_follow_pts_not_fixed_frame_time() {
        // Second gap is 366_667, third sample keeps its own duration.
        let path = std::env::temp_dir().join("vidyaclips_mux_stts_test.mp4");
        let info = VideoTrackInfo {
            width: 1920,
            height: 1080,
            codec: CodecConfig::Avc {
                sps: vec![0x67, 0x64, 0x00, 0x1f, 0xac],
                pps: vec![0x68, 0xee],
            },
        };
        write_video_mp4(&path, &info, &tiny_clip()).unwrap();
        let data = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        let stts = data.windows(4).position(|w| w == b"stts").unwrap();
        let entries = u32::from_be_bytes(data[stts + 8..stts + 12].try_into().unwrap());
        assert_eq!(entries, 3, "one entry per distinct delta");
        let mut deltas = Vec::new();
        for i in 0..entries as usize {
            let base = stts + 12 + i * 8;
            let count = u32::from_be_bytes(data[base..base + 4].try_into().unwrap());
            let delta = u32::from_be_bytes(data[base + 4..base + 8].try_into().unwrap());
            assert_eq!(count, 1);
            deltas.push(delta);
        }
        assert_eq!(deltas, vec![333_333, 366_667, 333_333]);
    }
}
