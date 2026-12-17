use std::sync::Arc;

use crate::budget::BudgetCore;
use crate::media::audio::{ENGINE_RATE, MAX_SOUND_BYTES, err_audio_nondet};
use crate::media::audio::flac::decode_flac_to_stereo;
use crate::media::audio::mp3::{decode_mp3_to_stereo, parse_mp3_header};
use crate::media::audio::ogg::decode_ogg_to_stereo;
use crate::media::audio::sound::SoundData;
use crate::media::audio::wav::resample_stereo_linear;
use crate::media::{Digest, check_deadline, err_bad_opt, err_limit, temp_budget_guard};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressedCodec {
    Flac,
    OggVorbis,
    Mp3,
}

impl CompressedCodec {
    pub fn name(self) -> &'static str {
        match self {
            Self::Flac => "flac",
            Self::OggVorbis => "ogg",
            Self::Mp3 => "mp3",
        }
    }
}

pub fn detect_compressed_codec(data: &[u8]) -> Option<CompressedCodec> {
    if data.len() >= 4 {
        if &data[0..4] == b"fLaC" {
            return Some(CompressedCodec::Flac);
        }
        if &data[0..4] == b"OggS" {
            return Some(CompressedCodec::OggVorbis);
        }
    }
    if data.len() >= 3 && &data[0..3] == b"ID3" {
        return Some(CompressedCodec::Mp3);
    }
    if parse_mp3_header(data).is_some() {
        return Some(CompressedCodec::Mp3);
    }
    None
}

pub fn decode_compressed_sound(
    codec: CompressedCodec,
    data: &[u8],
    loop_override: Option<(u64, u64)>,
    allow_compressed_opt_in: bool,
    deterministic: bool,
    budget_core: Option<&Arc<BudgetCore>>,
    deadline: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<SoundData, String> {
    if deterministic {
        return Err(err_audio_nondet(format!(
            "compressed {} audio decoding is disabled in --deterministic mode",
            codec.name()
        )));
    }
    if !allow_compressed_opt_in {
        return Err(err_bad_opt(format!(
            "compressed {} audio requires explicit opt-in (`#{{ compressed: true }}`)",
            codec.name()
        )));
    }
    check_deadline(deadline)?;
    let max_frames = MAX_SOUND_BYTES / 8;
    let _tmp_guard = temp_budget_guard(budget_core, data.len().saturating_mul(8).min(MAX_SOUND_BYTES / 2))?;

    let (stereo_src, src_rate) = match codec {
        CompressedCodec::Flac => decode_flac_to_stereo(data, max_frames, deadline)?,
        CompressedCodec::OggVorbis => decode_ogg_to_stereo(data, max_frames, deadline)?,
        CompressedCodec::Mp3 => decode_mp3_to_stereo(data, max_frames, deadline)?,
    };
    check_deadline(deadline)?;
    let resampled = resample_stereo_linear(&stereo_src, src_rate, ENGINE_RATE, deadline)?;
    drop(stereo_src);
    drop(_tmp_guard);

    let frames = (resampled.len() / 2) as u64;
    if resampled.len().saturating_mul(4) > MAX_SOUND_BYTES {
        return Err(err_limit("decoded compressed audio exceeds 64 MiB limit"));
    }
    if let Some((a, b)) = loop_override {
        if a >= b || b > frames {
            return Err(err_bad_opt("audio loop points out of bounds"));
        }
    }
    let tag = match codec {
        CompressedCodec::Flac => b"askane.flac.v1|".as_slice(),
        CompressedCodec::OggVorbis => b"askane.ogg.v1|".as_slice(),
        CompressedCodec::Mp3 => b"askane.mp3.v1|".as_slice(),
    };
    let digest = Digest::from_parts(&[tag, data]);
    SoundData::from_pcm(resampled, loop_override, Some(digest), budget_core)
}
