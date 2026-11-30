use std::{sync::mpsc, time::Duration};

use serde::Deserialize;
use wlx_common::http_client;

use super::stt::{PttProgress, SAMPLE_RATE, SttProvider, ms_to_samples};

pub struct WebApiStt {
    url: String,
    api_key: Option<String>,
    model: String,
}

#[derive(Deserialize)]
struct TranscriptionResponse {
    text: String,
}

impl WebApiStt {
    pub fn new(url: &str, api_key: Option<&str>, model: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            url.starts_with("http://") || url.starts_with("https://"),
            "STT endpoint must use HTTP or HTTPS"
        );
        anyhow::ensure!(!model.is_empty(), "STT model must not be empty");

        Ok(Self {
            url: url.to_owned(),
            api_key: api_key.filter(|key| !key.is_empty()).map(str::to_owned),
            model: model.to_owned(),
        })
    }

    fn transcribe(&self, language: Option<&str>, audio: &[f32]) -> anyhow::Result<String> {
        let boundary = format!("wayvr-{}", uuid::Uuid::new_v4());
        let body = multipart_body(&boundary, &self.model, language, audio);
        let response: TranscriptionResponse = http_client::post(
            &self.url,
            &format!("multipart/form-data; boundary={boundary}"),
            self.api_key.as_deref(),
            &body,
            Duration::from_secs(90),
        )?
        .into_json()?;
        Ok(response.text)
    }
}

impl SttProvider for WebApiStt {
    fn recognize(
        &self,
        language: Option<&str>,
        audio_rx: mpsc::Receiver<Vec<f32>>,
        progress_tx: &mpsc::Sender<PttProgress>,
    ) -> anyhow::Result<String> {
        let mut audio = Vec::new();
        while let Ok(chunk) = audio_rx.recv() {
            audio.extend_from_slice(&chunk);
        }

        if audio.len() < ms_to_samples(250) {
            return Ok(String::new());
        }

        let text = self.transcribe(language, &audio)?;
        let _ = progress_tx.send(PttProgress::ProcessedSamples(audio.len() as u32));
        Ok(text)
    }
}

fn multipart_body(boundary: &str, model: &str, language: Option<&str>, audio: &[f32]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in [("model", model), ("response_format", "json")]
        .into_iter()
        .chain(
            language
                .filter(|lang| !lang.is_empty())
                .map(|lang| ("language", lang)),
        )
    {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n")
            .as_bytes(),
    );
    append_wav(&mut body, audio);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

fn append_wav(body: &mut Vec<u8>, audio: &[f32]) {
    let data_len = (audio.len() * 2) as u32;
    let sample_rate = SAMPLE_RATE as u32;

    body.extend_from_slice(b"RIFF");
    body.extend_from_slice(&(36 + data_len).to_le_bytes());
    body.extend_from_slice(b"WAVEfmt ");
    body.extend_from_slice(&16_u32.to_le_bytes());
    body.extend_from_slice(&1_u16.to_le_bytes());
    body.extend_from_slice(&1_u16.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    body.extend_from_slice(&2_u16.to_le_bytes());
    body.extend_from_slice(&16_u16.to_le_bytes());
    body.extend_from_slice(b"data");
    body.extend_from_slice(&data_len.to_le_bytes());

    for sample in audio {
        let pcm = (sample.clamp(-1.0, 1.0) * 32768.0).round() as i16;
        body.extend_from_slice(&pcm.to_le_bytes());
    }
}
