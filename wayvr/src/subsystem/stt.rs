use std::{
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use wlx_common::audio::rodio::{
    Source,
    microphone::{MicrophoneBuilder, available_inputs},
};

pub(super) const SAMPLE_RATE: usize = 16_000;
const MAX_DURATION: Duration = Duration::from_secs(30);
const UNLOAD_AFTER: Duration = Duration::from_mins(5);

pub const WHISPER_LANGUAGES: &[(&str, &str)] = &[
    ("af", "Afrikaans"),
    ("am", "Amharic"),
    ("ar", "Arabic"),
    ("as", "Assamese"),
    ("az", "Azerbaijani"),
    ("ba", "Bashkir"),
    ("be", "Belarusian"),
    ("bg", "Bulgarian"),
    ("bn", "Bengali"),
    ("bo", "Tibetan"),
    ("br", "Breton"),
    ("bs", "Bosnian"),
    ("ca", "Catalan"),
    ("cs", "Czech"),
    ("cy", "Welsh"),
    ("da", "Danish"),
    ("de", "German"),
    ("el", "Greek"),
    ("en", "English"),
    ("es", "Spanish"),
    ("et", "Estonian"),
    ("eu", "Basque"),
    ("fa", "Persian"),
    ("fi", "Finnish"),
    ("fo", "Faroese"),
    ("fr", "French"),
    ("gl", "Galician"),
    ("gu", "Gujarati"),
    ("ha", "Hausa"),
    ("haw", "Hawaiian"),
    ("he", "Hebrew"),
    ("hi", "Hindi"),
    ("hr", "Croatian"),
    ("ht", "Haitian Creole"),
    ("hu", "Hungarian"),
    ("hy", "Armenian"),
    ("id", "Indonesian"),
    ("is", "Icelandic"),
    ("it", "Italian"),
    ("ja", "Japanese"),
    ("jw", "Javanese"),
    ("ka", "Georgian"),
    ("kk", "Kazakh"),
    ("km", "Khmer"),
    ("kn", "Kannada"),
    ("ko", "Korean"),
    ("la", "Latin"),
    ("lb", "Luxembourgish"),
    ("ln", "Lingala"),
    ("lo", "Lao"),
    ("lt", "Lithuanian"),
    ("lv", "Latvian"),
    ("mg", "Malagasy"),
    ("mi", "Maori"),
    ("mk", "Macedonian"),
    ("ml", "Malayalam"),
    ("mn", "Mongolian"),
    ("mr", "Marathi"),
    ("ms", "Malay"),
    ("mt", "Maltese"),
    ("my", "Myanmar"),
    ("ne", "Nepali"),
    ("nl", "Dutch"),
    ("nn", "Norwegian Nynorsk"),
    ("no", "Norwegian"),
    ("oc", "Occitan"),
    ("pa", "Punjabi"),
    ("pl", "Polish"),
    ("ps", "Pashto"),
    ("pt", "Portuguese"),
    ("ro", "Romanian"),
    ("ru", "Russian"),
    ("sa", "Sanskrit"),
    ("sd", "Sindhi"),
    ("si", "Sinhala"),
    ("sk", "Slovak"),
    ("sl", "Slovenian"),
    ("sn", "Shona"),
    ("so", "Somali"),
    ("sq", "Albanian"),
    ("sr", "Serbian"),
    ("su", "Sundanese"),
    ("sv", "Swedish"),
    ("sw", "Swahili"),
    ("ta", "Tamil"),
    ("te", "Telugu"),
    ("tg", "Tajik"),
    ("th", "Thai"),
    ("tk", "Turkmen"),
    ("tl", "Tagalog"),
    ("tr", "Turkish"),
    ("tt", "Tatar"),
    ("uk", "Ukrainian"),
    ("ur", "Urdu"),
    ("uz", "Uzbek"),
    ("vi", "Vietnamese"),
    ("yi", "Yiddish"),
    ("yo", "Yoruba"),
    ("zh", "Chinese"),
    ("yue", "Cantonese"),
];

pub enum PttProgress {
    VuVolume(f32),
    SentSamples(u32),
    ProcessedSamples(u32),
}

pub trait SttProvider: Send + Sync {
    fn input_device_name(&self) -> Option<&str> {
        None
    }

    fn recognize(
        &self,
        language: Option<&str>,
        audio_rx: mpsc::Receiver<Vec<f32>>,
        progress_tx: &mpsc::Sender<PttProgress>,
    ) -> anyhow::Result<String>;
}

struct StopCapture;

struct CaptureSession {
    stop_tx: mpsc::Sender<StopCapture>,
    capture_thread: Option<JoinHandle<()>>,
    recognizer_thread: JoinHandle<anyhow::Result<String>>,
    deadline: Instant,
}

impl CaptureSession {
    fn stop_capture(&mut self) -> anyhow::Result<()> {
        if let Some(thread) = self.capture_thread.take() {
            let _ = self.stop_tx.send(StopCapture);
            thread
                .join()
                .map_err(|_| anyhow::anyhow!("capture thread panicked"))?;
        }
        Ok(())
    }
}

pub struct SttSession {
    backend: Arc<dyn SttProvider>,
    language: Option<String>,
    active: Option<CaptureSession>,
    unload_at: Instant,
}

impl SttSession {
    pub fn new(backend: impl SttProvider + 'static, language: Option<String>) -> Self {
        Self {
            backend: Arc::new(backend),
            language,
            active: None,
            unload_at: Instant::now() + UNLOAD_AFTER,
        }
    }

    pub fn set_language(&mut self, language: Option<String>) {
        self.language = language;
    }

    pub fn ptt_start(&mut self) -> anyhow::Result<mpsc::Receiver<PttProgress>> {
        anyhow::ensure!(
            self.active.is_none(),
            "Previous STT session is still active"
        );
        self.unload_at = Instant::now() + UNLOAD_AFTER;

        let (audio_tx, audio_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel();
        let (progress_tx, progress_rx) = mpsc::channel();

        let input_device_name = self.backend.input_device_name().map(str::to_owned);
        let capture_progress_tx = progress_tx.clone();
        let capture_thread = thread::Builder::new()
            .name("stt-rodio-capture".to_string())
            .spawn(move || {
                rodio_capture_thread(
                    audio_tx,
                    stop_rx,
                    input_device_name,
                    ready_tx,
                    capture_progress_tx,
                );
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => {}
            result => {
                let _ = stop_tx.send(StopCapture);
                let _ = capture_thread.join();
                let error = match result {
                    Ok(Err(e)) => e,
                    Err(e) => e.to_string(),
                    Ok(Ok(())) => unreachable!(),
                };
                anyhow::bail!("failed to initialize capture: {error}");
            }
        }

        let backend = Arc::clone(&self.backend);
        let language = self.language.clone();
        let recognizer_thread = match thread::Builder::new()
            .name("stt-recognizer".to_string())
            .spawn(move || {
                backend
                    .recognize(language.as_deref(), audio_rx, &progress_tx)
                    .map(normalize_transcript)
            }) {
            Ok(thread) => thread,
            Err(e) => {
                let _ = stop_tx.send(StopCapture);
                let _ = capture_thread.join();
                return Err(e.into());
            }
        };

        self.active = Some(CaptureSession {
            stop_tx,
            capture_thread: Some(capture_thread),
            recognizer_thread,
            deadline: Instant::now() + MAX_DURATION,
        });
        Ok(progress_rx)
    }

    pub fn ptt_end(&mut self) -> anyhow::Result<()> {
        self.unload_at = Instant::now() + UNLOAD_AFTER;
        if let Some(session) = self.active.as_mut() {
            session.stop_capture()?;
        }
        Ok(())
    }

    pub fn take_transcription(&mut self) -> Option<anyhow::Result<String>> {
        let session = self.active.as_mut()?;
        if Instant::now() >= session.deadline
            && let Err(e) = session.stop_capture()
        {
            return Some(Err(e));
        }

        if !session.recognizer_thread.is_finished() {
            return None;
        }

        let mut session = self.active.take().unwrap();
        self.unload_at = Instant::now() + UNLOAD_AFTER;
        let capture_result = session.stop_capture();
        let result = session
            .recognizer_thread
            .join()
            .map_err(|_| anyhow::anyhow!("recognizer thread panicked"))
            .and_then(|result| result);
        Some(capture_result.and(result))
    }

    pub fn should_unload(&self) -> bool {
        self.active.is_none() && self.unload_at < Instant::now()
    }
}

impl Drop for SttSession {
    fn drop(&mut self) {
        if let Some(session) = self.active.as_mut() {
            let _ = session.stop_capture();
        }
    }
}

fn rodio_capture_thread(
    audio_tx: mpsc::Sender<Vec<f32>>,
    stop_rx: mpsc::Receiver<StopCapture>,
    input_device_name: Option<String>,
    ready_tx: mpsc::Sender<Result<(), String>>,
    progress_tx: mpsc::Sender<PttProgress>,
) {
    let mut ready_tx = Some(ready_tx);

    let result = run_rodio_capture(
        audio_tx,
        stop_rx,
        input_device_name,
        &mut ready_tx,
        progress_tx,
    );

    if let Err(e) = result {
        if let Some(ready_tx) = ready_tx.take() {
            let _ = ready_tx.send(Err(e.to_string()));
        } else {
            log::error!("STT capture failed: {e}");
        }
    }
}

fn run_rodio_capture(
    audio_tx: mpsc::Sender<Vec<f32>>,
    stop_rx: mpsc::Receiver<StopCapture>,
    input_device_name: Option<String>,
    ready_tx: &mut Option<mpsc::Sender<Result<(), String>>>,
    progress_tx: mpsc::Sender<PttProgress>,
) -> anyhow::Result<()> {
    let builder = MicrophoneBuilder::new();

    let builder = if let Some(input_device_name) = input_device_name {
        let inputs = available_inputs().map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let input_device_name_lower = input_device_name.to_lowercase();

        let input = inputs
            .into_iter()
            .find(|input| {
                input
                    .to_string()
                    .to_lowercase()
                    .contains(&input_device_name_lower)
            })
            .ok_or_else(|| {
                anyhow::anyhow!("no rodio input device matched {input_device_name:?}")
            })?;

        builder
            .device(input)
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
    } else {
        builder
            .default_device()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
    };

    let builder = builder
        .default_config()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?
        .prefer_channel_counts([
            1.try_into().expect("not zero"),
            2.try_into().expect("not zero"),
        ])
        .prefer_sample_rates([
            16_000.try_into().expect("not zero"),
            32_000.try_into().expect("not zero"),
            48_000.try_into().expect("not zero"),
        ])
        .prefer_buffer_sizes(512..);

    let mut mic = builder
        .open_stream()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    let channels = mic.channels().get() as usize;
    let input_rate = mic.sample_rate().get() as usize;

    if let Some(ready_tx) = ready_tx.take() {
        let _ = ready_tx.send(Ok(()));
    }

    let mut resampler = StreamingResampler::default();
    let mut interleaved = Vec::new();

    // ~20 ms of input frames, resampled to 16 kHz mono
    let chunk_input_samples = ((input_rate / 50).max(1)) * channels.max(1);

    let mut sent_samples: u32 = 0;
    let deadline = Instant::now() + MAX_DURATION;

    'capture: loop {
        if Instant::now() >= deadline
            || !matches!(stop_rx.try_recv(), Err(mpsc::TryRecvError::Empty))
        {
            break;
        }

        interleaved.clear();

        while interleaved.len() < chunk_input_samples {
            if !matches!(stop_rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                break 'capture;
            }

            let Some(sample) = mic.next() else {
                return Err(anyhow::anyhow!("microphone stream ended unexpectedly"));
            };

            interleaved.push(sample);
        }

        let resampled_vec = resampler.push_interleaved_mono_16k(&interleaved, channels, input_rate);

        if !resampled_vec.is_empty() {
            let mut loudest_sample: f32 = 0.0;
            for sample in &resampled_vec {
                loudest_sample = loudest_sample.max(*sample);
            }

            let _ = progress_tx.send(PttProgress::VuVolume(loudest_sample));
            sent_samples += resampled_vec.len() as u32;
            let _ = progress_tx.send(PttProgress::SentSamples(sent_samples));

            if audio_tx.send(resampled_vec).is_err() {
                break;
            }
        }
    }

    Ok(())
}

#[derive(Default)]
struct StreamingResampler {
    pending: Vec<f32>,
    position: f64,
    input_rate: usize,
}

impl StreamingResampler {
    fn push_interleaved_mono_16k(
        &mut self,
        samples: &[f32],
        channels: usize,
        input_rate: usize,
    ) -> Vec<f32> {
        if channels == 0 || input_rate == 0 {
            return Vec::new();
        }

        if self.input_rate != input_rate {
            self.pending.clear();
            self.position = 0.0;
            self.input_rate = input_rate;
        }

        let frames = samples.len() / channels;
        if frames == 0 {
            return Vec::new();
        }

        let mut mono = Vec::with_capacity(frames);

        for frame in 0..frames {
            let frame_start = frame * channels;
            let mut sum = 0.0f32;

            for ch in 0..channels {
                sum += samples[frame_start + ch];
            }

            mono.push(sum / channels as f32);
        }

        self.pending.extend_from_slice(&mono);

        let step = input_rate as f64 / SAMPLE_RATE as f64;
        let mut out = Vec::with_capacity(
            ((self.pending.len() as f64 - self.position) / step).max(0.0) as usize,
        );

        #[allow(clippy::while_float)]
        while self.position + 1.0 < self.pending.len() as f64 {
            let i = self.position.floor() as usize;
            let frac = (self.position - i as f64) as f32;

            let a = self.pending[i];
            let b = self.pending[i + 1];

            out.push(a + (b - a) * frac);

            self.position += step;
        }

        let drop_count = self.position.floor() as usize;
        if drop_count > 0 {
            self.pending.drain(..drop_count);
            self.position -= drop_count as f64;
        }

        out
    }
}

pub(super) const fn ms_to_samples(ms: u64) -> usize {
    ((ms as usize) * SAMPLE_RATE) / 1000
}

pub(super) fn normalize_transcript(text: String) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
