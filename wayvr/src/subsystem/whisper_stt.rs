use std::{
    path::{Path, PathBuf},
    sync::mpsc,
};

use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use super::stt::{PttProgress, SAMPLE_RATE, SttProvider, ms_to_samples, normalize_transcript};

#[derive(Clone, Debug)]
pub struct WhisperSttConfig {
    pub model_path: PathBuf,

    pub initial_prompt: Option<String>,
    pub n_threads: i32,

    /// lower values reduce release-time lag but cost more CPU/GPU
    pub partial_decode_interval_ms: u64,

    /// ignore extremely short accidental taps
    pub min_audio_ms: u64,

    /// force a specific recording device; see `rodio::microphone::available_inputs()`
    pub rodio_input_device_name: Option<String>,

    pub use_gpu: bool,
    pub gpu_device: i32,
    pub flash_attn: bool,
}

impl WhisperSttConfig {
    pub fn new(model_path: impl AsRef<Path>) -> Self {
        let n_threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(4) as i32);

        Self {
            model_path: model_path.as_ref().to_path_buf(),
            initial_prompt: None,
            n_threads,
            partial_decode_interval_ms: 700,
            min_audio_ms: 250,
            rodio_input_device_name: None,
            use_gpu: true,
            gpu_device: 0,
            flash_attn: false,
        }
    }
}

pub struct WhisperStt {
    config: WhisperSttConfig,
    ctx: WhisperContext,
}

impl WhisperStt {
    pub fn new(model_path: impl AsRef<Path>, gpu_idx: u32) -> anyhow::Result<Self> {
        let mut config = WhisperSttConfig::new(model_path);
        config.gpu_device = gpu_idx as i32;
        Self::init(config)
    }

    pub fn init(config: WhisperSttConfig) -> anyhow::Result<Self> {
        let ctx_params = WhisperContextParameters {
            use_gpu: config.use_gpu,
            gpu_device: config.gpu_device,
            flash_attn: config.flash_attn,
            ..Default::default()
        };

        let ctx = WhisperContext::new_with_params(&config.model_path, ctx_params)
            .map_err(|e| anyhow::anyhow!("failed to load whisper model: {e}"))?;

        Ok(Self { config, ctx })
    }
}

impl SttProvider for WhisperStt {
    fn input_device_name(&self) -> Option<&str> {
        self.config.rodio_input_device_name.as_deref()
    }

    fn recognize(
        &self,
        language: Option<&str>,
        audio_rx: mpsc::Receiver<Vec<f32>>,
        progress_tx: &mpsc::Sender<PttProgress>,
    ) -> anyhow::Result<String> {
        let partial_stride_samples =
            ms_to_samples(self.config.partial_decode_interval_ms).max(SAMPLE_RATE / 4);
        let min_samples = ms_to_samples(self.config.min_audio_ms);
        let mut audio = Vec::<f32>::new();
        let mut last_decoded_len = 0;
        let mut latest_partial = String::new();

        while let Ok(chunk) = audio_rx.recv() {
            audio.extend_from_slice(&chunk);

            if audio.len() >= min_samples
                && audio.len().saturating_sub(last_decoded_len) >= partial_stride_samples
                && let Ok(text) = transcribe_audio(&self.ctx, &self.config, language, &audio)
            {
                latest_partial = text;
                last_decoded_len = audio.len();
                let _ = progress_tx.send(PttProgress::ProcessedSamples(last_decoded_len as u32));
            }
        }

        if audio.len() < min_samples {
            return Ok(String::new());
        }

        match transcribe_audio(&self.ctx, &self.config, language, &audio) {
            Ok(text) => Ok(text),
            Err(e) if !latest_partial.trim().is_empty() => {
                log::warn!("Final Whisper transcription failed: {e}");
                Ok(latest_partial)
            }
            Err(e) => Err(e),
        }
    }
}

fn transcribe_audio(
    ctx: &WhisperContext,
    config: &WhisperSttConfig,
    language: Option<&str>,
    audio: &[f32],
) -> anyhow::Result<String> {
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });

    params.set_n_threads(config.n_threads);
    params.set_language(language);
    params.set_no_timestamps(true);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);

    if let Some(prompt) = config.initial_prompt.as_deref() {
        params.set_initial_prompt(prompt);
    }

    let mut state = ctx
        .create_state()
        .map_err(|e| anyhow::anyhow!("whisper error: {e}"))?;

    state
        .full(params, audio)
        .map_err(|e| anyhow::anyhow!("whisper error: {e}"))?;

    let text = state
        .as_iter()
        .map(|segment| segment.to_string())
        .collect::<String>();

    Ok(normalize_transcript(text))
}
