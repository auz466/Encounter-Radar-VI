//! Synthesized soft two-tone radar ping played through `pengvin_mod::audio::Audio`.

use std::f32::consts::TAU;
use std::sync::OnceLock;

use pengvin_mod::audio::Audio;

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 1;
const AUDIO_SLOT: u32 = 0;
const CHIME_GAIN: f32 = 0.28;

fn ping_pcm() -> &'static [f32] {
    static PCM: OnceLock<Vec<f32>> = OnceLock::new();
    PCM.get_or_init(|| {
        // Two gentle ascending sine chimes (E5 -> B5) with smooth exponential decay (~320 ms).
        let total_samples = (SAMPLE_RATE as f32 * 0.34) as usize;
        let mut out = Vec::with_capacity(total_samples);
        for i in 0..total_samples {
            let t = i as f32 / SAMPLE_RATE as f32;
            let note1 = if t < 0.18 {
                let env = (t / 0.008).min(1.0) * (-t * 18.0).exp();
                (TAU * 659.25 * t).sin() * env
            } else {
                0.0
            };
            let note2 = if t >= 0.095 {
                let lt = t - 0.095;
                let env = (lt / 0.008).min(1.0) * (-lt * 14.0).exp();
                (TAU * 987.77 * lt).sin() * env
            } else {
                0.0
            };
            out.push((note1 * 0.55 + note2 * 0.65).clamp(-1.0, 1.0));
        }
        out
    })
}

/// Plays the synthesized radar ping on slot 0.
pub fn play_ping(audio: &Audio) {
    let _ = audio.play_pcm(AUDIO_SLOT, SAMPLE_RATE, CHANNELS, ping_pcm(), CHIME_GAIN);
}
