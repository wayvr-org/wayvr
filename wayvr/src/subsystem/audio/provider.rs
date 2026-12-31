use crate::subsystem::audio::Command;
use wgui::assets::AssetProvider;
use wgui::sound::WguiSoundType;
use wlx_common::audio::{AudioProvider, AudioSample, SampleStore};
use wlx_common::audio_devices::AudioTask;

pub struct RealAudioProvider {
    sender: pipewire::channel::Sender<Command>,
    store: SampleStore,
}

impl RealAudioProvider {
    pub fn new(sender: pipewire::channel::Sender<Command>) -> Self {
        Self {
            sender,
            store: Default::default(),
        }
    }
}

impl AudioProvider for RealAudioProvider {
    fn register_sample(&mut self, sample_name: &str, sample: AudioSample) -> anyhow::Result<()> {
        self.store.register_sample(sample_name, sample)
    }

    fn register_wgui_samples(&mut self, assets: &mut dyn AssetProvider) -> anyhow::Result<()> {
        self.store.register_wgui_samples(assets)
    }

    fn play_sample(&mut self, sample_name: &str) {
        if let Err(e) = (move || {
            let sample = self.store.get_sample(sample_name)?;
            self.sender
                .send(Command::Task(AudioTask::PlaySample(sample.clone())))
                .ok();
            anyhow::Ok(())
        })() {
            log::error!("Failed to play sample: {e}");
        }
    }

    fn play_raw_sample(&mut self, sample: &AudioSample) {
        self.sender
            .send(Command::Task(AudioTask::PlaySample(sample.clone())))
            .ok();
    }

    fn play_wgui_samples(&mut self, samples: Vec<WguiSoundType>) {
        if let Err(e) = (move || {
            for sample in samples {
                let sample = self.store.get_sample(sample)?;
                self.sender
                    .send(Command::Task(AudioTask::PlaySample(sample.clone())))
                    .ok();
            }
            anyhow::Ok(())
        })() {
            log::error!("Failed to play sample: {e}");
        }
    }
}
