use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink};
use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

const MAX_VOICES: usize = 4;
const VARIANT_SPEEDS: [f32; 4] = [0.986, 1.000, 1.012, 1.022];
const VARIANT_GAINS: [f32; 4] = [0.960, 1.006, 1.041, 0.977];
const MIN_ACOUSTIC_INTERVAL_MS: u128 = 22;
const RAPID_SCRUB_SOFTEN_MS: u128 = 60;
const RAPID_SCRUB_GAIN_MULT: f32 = 0.78;

#[derive(Debug, Clone, Copy, Default)]
pub struct VoiceSlot {
    pub is_busy: bool,
    pub started_at: u64,
    pub generation: u64,
}

/// Fixed-capacity polyphonic voice pool that steals the oldest active voice on overflow
/// so rapid triggers overlap without queuing.
#[derive(Debug, Clone)]
pub struct PolyphonicVoicePool {
    pub max_voices: usize,
    pub slots: Vec<VoiceSlot>,
    next_sequence: u64,
}

impl PolyphonicVoicePool {
    pub fn new(max_voices: usize) -> Self {
        let count = max_voices.max(1);
        Self {
            max_voices: count,
            slots: vec![VoiceSlot::default(); count],
            next_sequence: 0,
        }
    }

    /// Acquires a voice slot, returning `(slot_idx, stolen, generation)`.
    pub fn acquire(&mut self) -> (usize, bool, u64) {
        self.next_sequence = self.next_sequence.wrapping_add(1);
        let seq = self.next_sequence;

        if let Some(free_idx) = self.slots.iter().position(|s| !s.is_busy) {
            let slot = &mut self.slots[free_idx];
            slot.is_busy = true;
            slot.started_at = seq;
            slot.generation = slot.generation.wrapping_add(1);
            return (free_idx, false, slot.generation);
        }

        let mut oldest_idx = 0;
        let mut oldest_seq = self.slots[0].started_at;
        for (idx, slot) in self.slots.iter().enumerate().skip(1) {
            if slot.started_at < oldest_seq {
                oldest_seq = slot.started_at;
                oldest_idx = idx;
            }
        }

        let slot = &mut self.slots[oldest_idx];
        slot.is_busy = true;
        slot.started_at = seq;
        slot.generation = slot.generation.wrapping_add(1);
        (oldest_idx, true, slot.generation)
    }

    /// Releases a voice slot only if its generation matches, preventing stale callbacks from
    /// freeing a stolen slot.
    pub fn release(&mut self, slot_idx: usize, generation: u64) -> bool {
        let Some(slot) = self.slots.get_mut(slot_idx) else {
            return false;
        };
        if slot.is_busy && slot.generation == generation {
            slot.is_busy = false;
            return true;
        }
        false
    }

    pub fn active_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_busy).count()
    }
}

#[derive(Debug, Clone, Copy)]
enum FeedbackIntensity {
    Light,
    Medium,
    Firm,
    Strong,
}

impl FeedbackIntensity {
    fn parse(raw: Option<&str>) -> Self {
        let norm = raw.unwrap_or("").trim().to_ascii_lowercase();
        match norm.as_str() {
            "light" | "1" | "subtle" => Self::Light,
            "medium" | "2" => Self::Medium,
            "strong" | "4" | "5" | "max" => Self::Strong,
            _ => Self::Firm,
        }
    }

    fn tick_gain(self) -> f32 {
        match self {
            Self::Light => 0.58,
            Self::Medium => 0.78,
            Self::Firm => 0.94,
            Self::Strong => 1.00,
        }
    }

    fn fx_gain(self) -> f32 {
        match self {
            Self::Light => 0.78,
            Self::Medium => 0.88,
            Self::Firm => 0.96,
            Self::Strong => 1.00,
        }
    }
}

enum AudioCmd {
    Play {
        kind: String,
        wav_path: Option<PathBuf>,
        intensity: Option<String>,
    },
    SetWheelOpen(bool),
}

#[derive(Default, Clone)]
struct AssetBundle {
    tick: Option<Arc<[u8]>>,
    error: Option<Arc<[u8]>>,
    success: Option<Arc<[u8]>>,
}

struct AudioWorker {
    stream: Option<(OutputStream, OutputStreamHandle)>,
    cache: HashMap<PathBuf, AssetBundle>,
    last_wav_path: Option<PathBuf>,
    tick_pool: PolyphonicVoicePool,
    fx_pool: PolyphonicVoicePool,
    tick_sinks: Vec<Option<Sink>>,
    fx_sinks: Vec<Option<Sink>>,
    variant_cursor: usize,
    last_tick_at: Option<Instant>,
    wheel_open: bool,
}

impl AudioWorker {
    fn new() -> Self {
        let stream = OutputStream::try_default().ok();
        let mut tick_sinks = Vec::with_capacity(MAX_VOICES);
        let mut fx_sinks = Vec::with_capacity(MAX_VOICES);
        for _ in 0..MAX_VOICES {
            tick_sinks.push(None);
            fx_sinks.push(None);
        }
        Self {
            stream,
            cache: HashMap::new(),
            last_wav_path: None,
            tick_pool: PolyphonicVoicePool::new(MAX_VOICES),
            fx_pool: PolyphonicVoicePool::new(MAX_VOICES),
            tick_sinks,
            fx_sinks,
            variant_cursor: 0,
            last_tick_at: None,
            wheel_open: false,
        }
    }

    fn load_bundle(&mut self, wav_path: Option<&Path>) -> Option<AssetBundle> {
        let resolved = wav_path
            .map(PathBuf::from)
            .or_else(|| self.last_wav_path.clone())?;

        if let Some(bundle) = self.cache.get(&resolved) {
            self.last_wav_path = Some(resolved);
            return Some(bundle.clone());
        }

        let tick = fs::read(&resolved).ok().map(Arc::<[u8]>::from);
        let base_dir = resolved.parent();
        let error = base_dir
            .map(|d| d.join("flip-error.wav"))
            .and_then(|p| fs::read(p).ok())
            .map(Arc::<[u8]>::from);
        let success = base_dir
            .map(|d| d.join("flip-success.wav"))
            .and_then(|p| fs::read(p).ok())
            .map(Arc::<[u8]>::from);

        let bundle = AssetBundle {
            tick,
            error,
            success,
        };
        self.cache.insert(resolved.clone(), bundle.clone());
        self.last_wav_path = Some(resolved);
        Some(bundle)
    }

    fn reclaim_finished(pool: &mut PolyphonicVoicePool, sinks: &mut [Option<Sink>]) {
        for (idx, sink_slot) in sinks.iter_mut().enumerate() {
            let finished = sink_slot.as_ref().is_none_or(Sink::empty);
            if finished {
                let gen = pool.slots[idx].generation;
                pool.release(idx, gen);
                *sink_slot = None;
            }
        }
    }

    fn play_on_pool(
        handle: &OutputStreamHandle,
        pool: &mut PolyphonicVoicePool,
        sinks: &mut [Option<Sink>],
        bytes: &Arc<[u8]>,
        speed: f32,
        gain: f32,
    ) {
        Self::reclaim_finished(pool, sinks);

        let Ok(decoder) = Decoder::new(Cursor::new(Arc::clone(bytes))) else {
            return;
        };
        let Ok(sink) = Sink::try_new(handle) else {
            return;
        };

        let (slot_idx, stolen, _gen) = pool.acquire();
        if stolen || sinks[slot_idx].is_some() {
            if let Some(old) = sinks[slot_idx].take() {
                old.stop();
            }
        }

        sink.set_speed(speed);
        sink.set_volume(gain.clamp(0.0, 1.5));
        sink.append(decoder);
        sinks[slot_idx] = Some(sink);
    }

    fn handle_play(&mut self, kind: &str, wav_path: Option<&Path>, intensity: Option<&str>) {
        let norm_kind = kind.trim().to_ascii_lowercase();
        if matches!(
            norm_kind.as_str(),
            "alignment" | "level" | "generic" | "success_haptic"
        ) {
            return;
        }

        let level = FeedbackIntensity::parse(intensity);
        let Some(bundle) = self.load_bundle(wav_path) else {
            return;
        };
        let Some((_, ref handle)) = self.stream else {
            return;
        };

        match norm_kind.as_str() {
            "tick" | "sound" => {
                let Some(ref bytes) = bundle.tick else {
                    return;
                };
                let now = Instant::now();
                let mut gain = level.tick_gain();
                if let Some(prev) = self.last_tick_at {
                    let elapsed_ms = now.duration_since(prev).as_millis();
                    if elapsed_ms < MIN_ACOUSTIC_INTERVAL_MS {
                        return;
                    }
                    if elapsed_ms < RAPID_SCRUB_SOFTEN_MS {
                        gain *= RAPID_SCRUB_GAIN_MULT;
                    }
                }
                self.last_tick_at = Some(now);

                let idx = self.variant_cursor % VARIANT_SPEEDS.len();
                self.variant_cursor = self.variant_cursor.wrapping_add(1);
                let speed = VARIANT_SPEEDS[idx];
                let final_gain = gain * VARIANT_GAINS[idx];

                Self::play_on_pool(
                    handle,
                    &mut self.tick_pool,
                    &mut self.tick_sinks,
                    bytes,
                    speed,
                    final_gain,
                );
            }
            "error" => {
                if let Some(ref bytes) = bundle.error {
                    Self::play_on_pool(
                        handle,
                        &mut self.fx_pool,
                        &mut self.fx_sinks,
                        bytes,
                        1.0,
                        level.fx_gain(),
                    );
                }
            }
            "success" | "success_sound" => {
                if let Some(ref bytes) = bundle.success {
                    Self::play_on_pool(
                        handle,
                        &mut self.fx_pool,
                        &mut self.fx_sinks,
                        bytes,
                        1.0,
                        level.fx_gain(),
                    );
                }
            }
            _ => {}
        }
    }

    fn handle_wheel_open(&mut self, open: bool) {
        self.wheel_open = open;
        if !open {
            Self::reclaim_finished(&mut self.tick_pool, &mut self.tick_sinks);
            Self::reclaim_finished(&mut self.fx_pool, &mut self.fx_sinks);
        }
    }
}

fn sender() -> &'static Sender<AudioCmd> {
    static AUDIO_TX: OnceLock<Sender<AudioCmd>> = OnceLock::new();
    AUDIO_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<AudioCmd>();
        std::thread::Builder::new()
            .name("flip-audio-linux".to_string())
            .spawn(move || {
                let mut worker = AudioWorker::new();
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        AudioCmd::Play {
                            kind,
                            wav_path,
                            intensity,
                        } => {
                            worker.handle_play(&kind, wav_path.as_deref(), intensity.as_deref());
                        }
                        AudioCmd::SetWheelOpen(open) => {
                            worker.handle_wheel_open(open);
                        }
                    }
                }
            })
            .expect("spawn flip-audio-linux thread");
        tx
    })
}

pub fn play_feedback(kind: &str, wav_path: Option<&Path>, intensity: Option<&str>) {
    let _ = sender().send(AudioCmd::Play {
        kind: kind.to_string(),
        wav_path: wav_path.map(PathBuf::from),
        intensity: intensity.map(str::to_string),
    });
}

pub fn set_wheel_open(open: bool) {
    let _ = sender().send(AudioCmd::SetWheelOpen(open));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_concurrent_voices_overlap_without_stealing() {
        let mut pool = PolyphonicVoicePool::new(4);
        for expected_slot in 0..4 {
            let (slot, stolen, gen) = pool.acquire();
            assert_eq!(slot, expected_slot);
            assert!(!stolen);
            assert_eq!(gen, 1);
        }
        assert_eq!(pool.active_count(), 4);
    }

    #[test]
    fn fifth_voice_steals_oldest_slot_zero() {
        let mut pool = PolyphonicVoicePool::new(4);
        for _ in 0..4 {
            let _ = pool.acquire();
        }
        let (slot, stolen, gen) = pool.acquire();
        assert_eq!(slot, 0);
        assert!(stolen);
        assert_eq!(gen, 2);
        assert_eq!(pool.active_count(), 4);
    }

    #[test]
    fn stale_generation_release_does_not_free_stolen_slot() {
        let mut pool = PolyphonicVoicePool::new(4);
        let (slot0, _, old_gen) = pool.acquire();
        assert_eq!(slot0, 0);
        for _ in 0..3 {
            let _ = pool.acquire();
        }
        let (stolen_slot, stolen, new_gen) = pool.acquire();
        assert_eq!(stolen_slot, 0);
        assert!(stolen);
        assert_ne!(old_gen, new_gen);

        assert!(!pool.release(0, old_gen));
        assert_eq!(pool.active_count(), 4);

        assert!(pool.release(0, new_gen));
        assert_eq!(pool.active_count(), 3);
    }

    #[test]
    fn twenty_rapid_triggers_never_exceed_four_active_voices() {
        let mut pool = PolyphonicVoicePool::new(4);
        let mut expected_slot = 0usize;
        for step in 0..20 {
            let (slot, stolen, _) = pool.acquire();
            assert_eq!(slot, expected_slot);
            assert_eq!(stolen, step >= 4);
            assert!(pool.active_count() <= 4);
            expected_slot = (expected_slot + 1) % 4;
        }
        assert_eq!(pool.active_count(), 4);
    }
}
