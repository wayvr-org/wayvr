use std::{array, collections::HashMap, io::Cursor, rc::Rc};

use wgui::{assets::AssetProvider, sound::WguiSoundType};

use anyhow::{Context, anyhow};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use std::io::Read;
use std::sync::Arc;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

pub use rodio;

pub const SAMPLE_RATE: usize = 48_000;
pub const NUM_CHANNELS: usize = 2;

#[derive(Debug, Clone)]
pub struct AudioSample {
	pub buffer: Arc<[f32]>,
}

#[derive(Default)]
pub struct SampleStore {
	samples: HashMap<String, AudioSample>,
}

pub trait IntoSampleKey<'a> {
	fn into_sample_key(self) -> &'a str;
}
impl<'a> IntoSampleKey<'a> for &'a str {
	fn into_sample_key(self) -> &'a str {
		self
	}
}
impl IntoSampleKey<'static> for WguiSoundType {
	fn into_sample_key(self) -> &'static str {
		match self {
			WguiSoundType::ButtonMouseEnter => "wgui_mouse_enter",
			WguiSoundType::ButtonPress => "wgui_button_press",
			WguiSoundType::ButtonRelease => "wgui_button_release",
			WguiSoundType::CheckboxCheck => "wgui_checkbox_check",
			WguiSoundType::CheckboxUncheck => "wgui_checkbox_uncheck",
		}
	}
}

impl SampleStore {
	pub fn register_sample<'a, K: IntoSampleKey<'a>>(
		&mut self,
		sample_name: K,
		sample: AudioSample,
	) -> anyhow::Result<()> {
		// load only once
		let sample_name = sample_name.into_sample_key();
		if self.samples.contains_key(sample_name) {
			log::debug!("Audio sample '{sample_name}' already exists.");
			return Ok(());
		}

		log::debug!("Registering audio sample '{sample_name}'");
		self.samples.insert(String::from(sample_name), sample);
		Ok(())
	}

	pub fn register_wgui_samples(&mut self, assets: &mut dyn AssetProvider) -> anyhow::Result<()> {
		let mut load = |sound: WguiSoundType| -> anyhow::Result<()> {
			let sample_name = sound.into_sample_key();
			let path = &format!("sound/{}.mp3", sample_name);

			// try loading a custom sound; if one doesn't exist (or it failed to load), use the built-in asset
			let sound_bytes = match AudioSample::try_bytes_from_config(path) {
				Ok(bytes) => bytes,
				Err(_) => assets.load_from_path(path)?.into(),
			};

			self.register_sample(sample_name, AudioSample::from_mp3(&sound_bytes)?)?;
			Ok(())
		};

		load(WguiSoundType::ButtonPress)?;
		load(WguiSoundType::ButtonRelease)?;
		load(WguiSoundType::ButtonMouseEnter)?;
		load(WguiSoundType::CheckboxCheck)?;
		load(WguiSoundType::CheckboxUncheck)?;
		Ok(())
	}

	pub fn get_sample<'a, K: IntoSampleKey<'a>>(&mut self, sample_name: K) -> anyhow::Result<&AudioSample> {
		let sample_name = sample_name.into_sample_key();
		let sample = self
			.samples
			.get(sample_name)
			.ok_or_else(|| anyhow!("No sample with name '{}'", sample_name))?;
		Ok(sample)
	}
}

pub trait AudioProvider {
	fn register_sample(&mut self, sample_name: &str, sample: AudioSample) -> anyhow::Result<()>;
	fn register_wgui_samples(&mut self, assets: &mut dyn AssetProvider) -> anyhow::Result<()>;
	fn play_sample(&mut self, sample_name: &str);
	fn play_raw_sample(&mut self, sample: &AudioSample);
	fn play_wgui_samples(&mut self, samples: Vec<WguiSoundType>);
}

pub struct DummyAudioProvider {}

impl DummyAudioProvider {
	pub fn new() -> Self {
		Self {}
	}
}

impl Default for DummyAudioProvider {
	fn default() -> Self {
		Self::new()
	}
}

impl AudioProvider for DummyAudioProvider {
	fn register_sample(&mut self, _sample_name: &str, _sample: AudioSample) -> anyhow::Result<()> {
		Ok(())
	}

	fn register_wgui_samples(&mut self, _assets: &mut dyn AssetProvider) -> anyhow::Result<()> {
		Ok(())
	}

	fn play_sample(&mut self, _sample_name: &str) {}

	fn play_raw_sample(&mut self, _sample: &AudioSample) {}

	fn play_wgui_samples(&mut self, _samples: Vec<WguiSoundType>) {}
}

impl AudioSample {
	pub fn from_mp3(encoded_bin: &[u8]) -> anyhow::Result<Self> {
		let cursor = Cursor::new(encoded_bin);
		let mss = MediaSourceStream::new(Box::new(cursor), Default::default());

		let mut hint = Hint::new();
		hint.with_extension("mp3");

		let mut format =
			symphonia::default::get_probe().probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())?;
		let track = format
			.default_track(TrackType::Audio)
			.context("No default audio track in format")?;
		let codec_params = track
			.codec_params
			.as_ref()
			.context("No codec parameters")?
			.audio()
			.context("No audio codec parameters")?;
		let mut decoder =
			symphonia::default::get_codecs().make_audio_decoder(codec_params, &AudioDecoderOptions::default())?;

		let channels = codec_params
			.channels
			.as_ref()
			.context("Missing channel information")?
			.count();
		let rate = codec_params.sample_rate.context("Missing sample rate")? as usize;
		let track_id = track.id;

		let mut out = Vec::new();
		let mut chunk: Vec<f32> = Vec::new();
		while let Some(packet) = format.next_packet()? {
			if packet.track_id != track_id {
				continue;
			}

			let decoded = decoder.decode(&packet)?;
			chunk.resize(decoded.samples_interleaved(), 0.);
			decoded.copy_to_vec_interleaved(&mut chunk);
			out.extend_from_slice(&chunk);
		}

		// Resampling
		out = if channels < NUM_CHANNELS {
			out
				.chunks_exact(channels)
				.flat_map(|s| array::from_fn::<_, NUM_CHANNELS, _>(|i| s[i.clamp(0, channels - 1)]))
				.collect()
		} else if channels > NUM_CHANNELS {
			out
				.chunks_exact(channels)
				.flat_map::<[f32; NUM_CHANNELS], _>(|f| f[0..NUM_CHANNELS].try_into().unwrap())
				.collect()
		} else {
			out
		};

		if rate != SAMPLE_RATE {
			let frames = out.len() / NUM_CHANNELS;
			let mut resampler = Fft::new(rate, SAMPLE_RATE, 1024, NUM_CHANNELS, FixedSync::Input)?;
			let input = InterleavedSlice::new(&out, NUM_CHANNELS, frames)?;
			out = resampler.process_all(&input, frames, None)?.take_data();
		}

		Ok(Self { buffer: out.into() })
	}

	pub fn try_bytes_from_config(path: &str) -> anyhow::Result<Rc<[u8]>> {
		let real_path = crate::config_io::get_config_root().join(path);

		let mut file = std::fs::File::open(&real_path)
			.inspect_err(|e| log::debug!("Could not open file '{}': {e:?}", real_path.display()))?;
		let mut file_buffer = vec![];
		file
			.read_to_end(&mut file_buffer)
			.inspect_err(|e| log::debug!("Could not read file '{}': {e:?}", real_path.display()))?;
		Ok(file_buffer.into())
	}

	pub fn bytes_from_config_or_default(path: &str, default: &'static [u8]) -> Rc<[u8]> {
		match AudioSample::try_bytes_from_config(path) {
			Ok(value) => value,
			Err(_) => {
				log::trace!("File '{}' not found, using default.", path);
				default.into()
			}
		}
	}
}
