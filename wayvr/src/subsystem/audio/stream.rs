use crate::subsystem::audio::pod::serialize_object;
use pipewire::core::CoreRc;
use pipewire::properties::properties;
use pipewire::spa::param::audio::{AudioFormat, AudioInfoRaw, MAX_CHANNELS};
use pipewire::spa::pod::{Object, Pod};
use pipewire::spa::sys::{
    SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR, SPA_PARAM_EnumFormat, SPA_TYPE_OBJECT_Format,
};
use pipewire::spa::utils::Direction;
use pipewire::stream::{StreamFlags, StreamListener, StreamRc};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use wlx_common::audio::{AudioSample, NUM_CHANNELS, SAMPLE_RATE};

struct ActivePlayback {
    audio: Arc<[f32]>,
    gain: f32,
    pos: usize,
}
impl ActivePlayback {
    fn remaining(&self) -> usize {
        self.audio.len().saturating_sub(self.pos)
    }
}

#[derive(Default, Clone)]
struct StreamData(Rc<RefCell<Vec<ActivePlayback>>>);
impl StreamData {
    fn play(&self, audio: Arc<[f32]>, gain: f32) {
        self.0.borrow_mut().push(ActivePlayback {
            audio,
            gain,
            pos: 0,
        });
    }

    fn process(&self, out: &mut [f32]) {
        let mut voices = self.0.borrow_mut();
        for voice in &mut *voices {
            let n = voice.remaining().min(out.len());
            for i in 0..n {
                out[i] += voice.audio[voice.pos + i] * voice.gain;
            }
            voice.pos += n;
        }
        voices.retain(|v| v.remaining() > 0);
    }
}

pub struct PWStream {
    data: StreamData,
    _stream_listener: StreamListener<StreamData>,
    _stream: StreamRc,
}

impl PWStream {
    pub fn create(core_rc: &CoreRc) -> anyhow::Result<Self> {
        let stream = StreamRc::new(
            core_rc.clone(),
            "WayVR",
            properties! {
                *pipewire::keys::MEDIA_TYPE => "Audio",
                *pipewire::keys::MEDIA_CATEGORY => "Playback",
                *pipewire::keys::NODE_LATENCY => format!("512/{SAMPLE_RATE}"),
            },
        )?;

        let data = StreamData::default();
        let l = stream
            .add_local_listener_with_user_data(data.clone())
            .state_changed(|_, _, old, new| println!("state {old:?} -> {new:?}"))
            .process(move |stream, stream_data| {
                let Some(mut buf) = stream.dequeue_buffer() else {
                    return;
                };
                let requested = buf.requested() as usize;
                let Some(data) = buf.datas_mut().get_mut(0) else {
                    return;
                };
                let Some(data_buf) = data.data() else {
                    return;
                };
                let stride = size_of::<f32>() * NUM_CHANNELS;
                let n_frames = (data_buf.len() / stride).min(requested);
                let mut out = vec![0.; n_frames * NUM_CHANNELS];
                stream_data.process(&mut out);
                for (dst, sample) in data_buf
                    .as_chunks_mut::<{ size_of::<f32>() }>()
                    .0
                    .iter_mut()
                    .zip(out)
                {
                    dst.copy_from_slice(&sample.clamp(0.0, 1.0).to_le_bytes());
                }

                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = stride as i32;
                *chunk.size_mut() = (n_frames * stride) as u32;
            })
            .register()?;

        let mut info = AudioInfoRaw::new();
        info.set_format(AudioFormat::F32LE);
        info.set_rate(SAMPLE_RATE as u32);
        info.set_channels(NUM_CHANNELS as u32);
        let mut pos = [0; MAX_CHANNELS];
        pos[0] = SPA_AUDIO_CHANNEL_FL;
        pos[1] = SPA_AUDIO_CHANNEL_FR;
        info.set_position(pos);
        let bytes = serialize_object(Object {
            type_: SPA_TYPE_OBJECT_Format,
            id: SPA_PARAM_EnumFormat,
            properties: info.into(),
        })?;
        let pod = Pod::from_bytes(&bytes).unwrap();
        stream.connect(
            Direction::Output,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut [pod],
        )?;

        Ok(Self {
            data,
            _stream_listener: l,
            _stream: stream,
        })
    }

    pub fn play(&mut self, sample: AudioSample) {
        self.data.play(sample.buffer, 1.0);
    }
}
