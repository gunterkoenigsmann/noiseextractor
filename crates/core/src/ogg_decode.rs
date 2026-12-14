//! Decoding Ogg Vorbis and Ogg Opus with the reference libraries.
//!
//! Symphonia 0.5, which decodes every other format, gets Ogg wrong in two
//! ways (issue #35): it ignores the end trimming that the last page's
//! granule position asks for, so a Vorbis file comes back up to one block
//! (hundreds of samples) too long, and it has no Opus decoder at all. Both
//! reference decoders are compiled into the program anyway, for export
//! (`crate::export`), so Ogg files are decoded with them:
//!
//! * Vorbis through `vorbis_rs` (libvorbisfile), which honours the granule
//!   positions itself.
//! * Opus through `opus` (libopus) on packets that the `ogg` crate reads.
//!   The trimming that RFC 7845 asks for is done here: the first
//!   `pre_skip` decoded samples are dropped (section 4.2), and the stream
//!   ends at the granule position of its last page (section 4.4).
//!
//! The decoded samples go to an [`Collector`], so long recordings
//! end up in scratch files just like the ones Symphonia decodes.

use crate::audio::Collector;
use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

/// The sample rate libopus always decodes at here. Opus works internally
/// at 48 kHz; the "input sample rate" in the header is only informative
/// (RFC 7845 section 5.1).
const OPUS_RATE: u32 = 48_000;

/// The longest Opus packet: 120 ms at 48 kHz (RFC 6716 section 3.2.5).
const OPUS_MAX_PACKET_SAMPLES: usize = 5760;

/// The codec in an Ogg file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OggCodec {
    /// Vorbis (identification header `\x01vorbis`).
    Vorbis,
    /// Opus (identification header `OpusHead`).
    Opus,
}

/// Whether `path` is an Ogg file with Vorbis or Opus audio, judged by its
/// content rather than its extension. `None` for anything else (including
/// Ogg files with other codecs, such as FLAC in Ogg, which Symphonia gets).
pub(crate) fn sniff(path: &Path) -> Result<Option<OggCodec>> {
    let mut file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut magic = [0u8; 4];
    // Shorter than an Ogg page header: certainly not Ogg.
    if file.read_exact(&mut magic).is_err() || &magic != b"OggS" {
        return Ok(None);
    }
    let mut reader = ogg::PacketReader::new(BufReader::new(File::open(path)?));
    // Every logical stream starts with a page that holds only its
    // identification header, and all these pages come first (RFC 3533
    // section 4), so looking at the leading beginning-of-stream packets
    // finds the audio stream even next to, say, a video stream.
    while let Ok(Some(p)) = reader.read_packet() {
        if !p.first_in_stream() {
            break;
        }
        if p.data.starts_with(b"\x01vorbis") {
            return Ok(Some(OggCodec::Vorbis));
        }
        if p.data.starts_with(b"OpusHead") {
            return Ok(Some(OggCodec::Opus));
        }
    }
    Ok(None)
}

/// Decodes `path` (sniffed as `codec`) into `out`; returns the sample rate.
pub(crate) fn decode(path: &Path, codec: OggCodec, out: &mut Collector) -> Result<u32> {
    let file = BufReader::new(File::open(path).with_context(|| format!("cannot open {}", path.display()))?);
    match codec {
        OggCodec::Vorbis => decode_vorbis(file, out),
        OggCodec::Opus => decode_opus(file, out),
    }
}

/// Decodes Ogg Vorbis with libvorbisfile, which already trims the start
/// and end the way the granule positions say.
fn decode_vorbis(file: BufReader<File>, out: &mut Collector) -> Result<u32> {
    let mut dec = vorbis_rs::VorbisDecoder::new(file).context("not a valid Ogg Vorbis file")?;
    let rate = dec.sampling_frequency().get();
    while let Some(block) = dec.decode_audio_block().context("damaged Ogg Vorbis file")? {
        out.push_planar(block.samples())?;
    }
    Ok(rate)
}

/// The fields of an `OpusHead` packet that decoding needs (RFC 7845
/// section 5.1).
#[derive(Debug, PartialEq, Eq)]
struct OpusHead {
    /// Output channels (byte 9).
    channels: usize,
    /// Samples at 48 kHz to drop from the decoder's output (bytes 10-11).
    pre_skip: u64,
    /// Gain to apply, in dB as Q7.8 fixed point (bytes 16-17).
    output_gain: i16,
}

/// Parses and checks an `OpusHead` packet. Only what one libopus decoder
/// (not the multistream one, which the `opus` crate lacks) can play is
/// accepted: mono or stereo in a single stream.
fn parse_opus_head(data: &[u8]) -> Result<OpusHead> {
    if data.len() < 19 || !data.starts_with(b"OpusHead") {
        bail!("damaged Opus header");
    }
    // The upper nibble of the version is the major version; only 0 exists,
    // and a decoder must refuse any other (section 5.1).
    if data[8] >> 4 != 0 {
        bail!("unsupported Opus version {}", data[8]);
    }
    let channels = usize::from(data[9]);
    let head = OpusHead {
        channels,
        pre_skip: u64::from(u16::from_le_bytes([data[10], data[11]])),
        output_gain: i16::from_le_bytes([data[16], data[17]]),
    };
    let mapping_family = data[18];
    let single_stream = match mapping_family {
        // Family 0: one stream, mono or (coupled) stereo, no table.
        0 => matches!(channels, 1 | 2),
        // Family 1 with one stream that is coupled exactly when there are
        // two channels, and the identity mapping, is the same as family 0.
        // Table: stream count, coupled count, one index per channel.
        1 => {
            let table = data.get(19..21 + channels);
            matches!((channels, table), (1, Some([1, 0, 0])) | (2, Some([1, 1, 0, 1])))
        }
        _ => false,
    };
    if !single_stream {
        bail!(
            "Opus files with {channels} channels (channel mapping family {mapping_family}) cannot be opened yet; \
             mono and stereo can"
        );
    }
    Ok(head)
}

/// Decodes Ogg Opus with libopus.
///
/// Positions are counted as RFC 7845 counts granule positions: at 48 kHz,
/// including the pre-skip. Decoded sample `i` of the stream has position
/// `start + i`, where `start` is 0 for any file that begins at the
/// beginning (section 4.5 allows streams that start later). It is kept if
/// `i >= pre_skip` and its position is below the last page's granule
/// position. Since granule positions only grow, samples below any page's
/// granule position can be handed on before the end is known; only the
/// last page's worth is held back.
fn decode_opus(file: BufReader<File>, out: &mut Collector) -> Result<u32> {
    let mut reader = ogg::PacketReader::new(file);
    // The first Opus stream; packets of other streams are skipped.
    let (serial, head) = loop {
        let p = reader
            .read_packet()
            .context("damaged Ogg file")?
            .context("no Opus stream found")?;
        if p.data.starts_with(b"OpusHead") {
            break (p.stream_serial(), parse_opus_head(&p.data)?);
        }
    };
    let ch = head.channels;
    let mut dec = opus::Decoder::new(
        OPUS_RATE,
        if ch == 1 {
            opus::Channels::Mono
        } else {
            opus::Channels::Stereo
        },
    )
    .map_err(|e| anyhow::anyhow!("Opus decoder: {e}"))?;
    // libopus applies the header's output gain itself (same Q7.8 unit).
    dec.set_gain(i32::from(head.output_gain))
        .map_err(|e| anyhow::anyhow!("Opus decoder: {e}"))?;

    let mut tags_seen = false;
    // Decoded samples (interleaved) not handed on yet, and the stream index
    // of the first of them.
    let mut pending: Vec<f32> = Vec::new();
    let mut pending_from: u64 = 0;
    // Samples decoded so far.
    let mut decoded: u64 = 0;
    // Position of decoded sample 0, known once the first audio page ends;
    // never negative.
    let mut start: Option<i64> = None;
    let mut buf = vec![0f32; OPUS_MAX_PACKET_SAMPLES * ch];
    loop {
        let p = match reader.read_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            // A file cut off in the middle of a page: keep what we have,
            // as for a damaged packet below.
            Err(_) => break,
        };
        if p.stream_serial() != serial {
            continue;
        }
        // The second packet is the comment header (section 5.2).
        if !tags_seen {
            tags_seen = true;
            continue;
        }
        let n = match dec.decode_float(&p.data, &mut buf, false) {
            Ok(n) => n,
            // A damaged packet: let the decoder conceal it for the length
            // the packet claims, so the timing behind it stays right.
            Err(_) => {
                let len = dec.get_nb_samples(&p.data).unwrap_or(0).min(OPUS_MAX_PACKET_SAMPLES);
                dec.decode_float(&[], &mut buf[..len * ch], false).unwrap_or(0)
            }
        };
        pending.extend_from_slice(&buf[..n * ch]);
        decoded += n as u64;
        // ogg reports -1 (u64::MAX) for pages on which no packet ends; a
        // packet that ends a page carries that page's granule position.
        let granule = p.absgp_page();
        if !p.last_in_page() || granule == u64::MAX {
            continue;
        }
        let granule = granule as i64;
        // A first page that ends before its samples do is only valid as
        // the last page too, where the difference is end trimming
        // (section 4.5); either way the stream starts at 0 then.
        let start = *start.get_or_insert((granule - decoded as i64).max(0));
        // Everything below this position is certainly in the output range.
        let keep_below = (granule - start).max(0) as u64;
        let end = if p.last_in_stream() {
            keep_below
        } else {
            // Not the end yet: only hand on what is surely kept.
            keep_below.min(decoded)
        };
        flush(&mut pending, &mut pending_from, end, head.pre_skip, ch, out)?;
        if p.last_in_stream() {
            pending.clear();
            break;
        }
    }
    // A stream without an end-of-stream page (a recording cut off): keep
    // everything that was decoded.
    let all = pending_from + (pending.len() / ch) as u64;
    flush(&mut pending, &mut pending_from, all, head.pre_skip, ch, out)?;
    Ok(OPUS_RATE)
}

/// Hands the pending samples with stream index below `end` to `out`,
/// dropping the first `pre_skip` of the stream, and removes them from
/// `pending`, whose first sample has index `*from`.
fn flush(
    pending: &mut Vec<f32>,
    from: &mut u64,
    end: u64,
    pre_skip: u64,
    ch: usize,
    out: &mut Collector,
) -> Result<()> {
    let have = (pending.len() / ch) as u64;
    let take = end.saturating_sub(*from).min(have);
    let skip = pre_skip.saturating_sub(*from).min(take);
    // Nothing to hand on: don't let `out` see a channel count yet, so a
    // stream without audio ends in "no audio" rather than an empty file.
    if skip == take {
        pending.drain(..(take as usize) * ch);
        *from += take;
        return Ok(());
    }
    out.push_interleaved(&pending[(skip as usize) * ch..(take as usize) * ch], ch)?;
    pending.drain(..(take as usize) * ch);
    *from += take;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `OpusHead` packet for `channels` channels in `family` with the
    /// given table bytes.
    fn head(channels: u8, family: u8, table: &[u8]) -> Vec<u8> {
        let mut h = b"OpusHead".to_vec();
        h.push(1); // version
        h.push(channels);
        h.extend_from_slice(&312u16.to_le_bytes()); // pre-skip
        h.extend_from_slice(&44_100u32.to_le_bytes()); // input rate
        h.extend_from_slice(&(-256i16).to_le_bytes()); // gain: -1 dB
        h.push(family);
        h.extend_from_slice(table);
        h
    }

    #[test]
    fn opus_head_fields_are_read() {
        let h = parse_opus_head(&head(2, 0, &[])).unwrap();
        assert_eq!(
            h,
            OpusHead {
                channels: 2,
                pre_skip: 312,
                output_gain: -256
            }
        );
    }

    #[test]
    fn single_stream_family_1_is_accepted() {
        assert_eq!(parse_opus_head(&head(1, 1, &[1, 0, 0])).unwrap().channels, 1);
        assert_eq!(parse_opus_head(&head(2, 1, &[1, 1, 0, 1])).unwrap().channels, 2);
    }

    #[test]
    fn surround_and_odd_headers_are_refused_cleanly() {
        // 5.1 in family 1: four streams, two coupled.
        let err = parse_opus_head(&head(6, 1, &[4, 2, 0, 4, 1, 2, 3, 5])).unwrap_err();
        assert!(format!("{err}").contains("6 channels"), "{err}");
        // Swapped stereo channels need the mapping table, which we ignore.
        assert!(parse_opus_head(&head(2, 1, &[1, 1, 1, 0])).is_err());
        // Family 1 header without its table.
        assert!(parse_opus_head(&head(2, 1, &[])).is_err());
        // Too short, wrong magic, unknown major version.
        assert!(parse_opus_head(&head(2, 0, &[])[..18]).is_err());
        assert!(parse_opus_head(b"OpusTags...........").is_err());
        let mut v2 = head(2, 0, &[]);
        v2[8] = 0x10;
        assert!(parse_opus_head(&v2).is_err());
    }

    #[test]
    fn non_ogg_files_are_not_sniffed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.ogg");
        std::fs::write(&p, b"RIFF....WAVE").unwrap();
        assert_eq!(sniff(&p).unwrap(), None);
        std::fs::write(&p, b"Og").unwrap();
        assert_eq!(sniff(&p).unwrap(), None);
    }
}
