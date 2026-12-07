//! The real [`AudioSource`]: cpal's default input device, any sample format converted to `f32`.

use crate::session::{AudioChunk, AudioSink, AudioSource};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream};
use pancracio_voice_core::protocol::ErrorCode;
use std::sync::Arc;

type Fail = (ErrorCode, String);

fn no_device(what: impl std::fmt::Display) -> Fail {
    (ErrorCode::NoDevice, what.to_string())
}

#[derive(Default)]
pub struct CpalSource {
    /// Held so the device keeps capturing; dropped by `stop`. A cpal `Stream` is `!Send`, which
    /// is why `AudioSource` is not `Send` either.
    stream: Option<Stream>,
}

impl CpalSource {
    pub fn new() -> Self {
        Self::default()
    }
}

fn build<T>(
    dev: &cpal::Device,
    cfg: &cpal::StreamConfig,
    sink: &Arc<AudioSink>,
) -> Result<Stream, cpal::BuildStreamError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let (rate, channels) = (cfg.sample_rate.0, cfg.channels);
    let (data, err) = (sink.clone(), sink.clone());
    dev.build_input_stream(
        cfg,
        move |d: &[T], _| {
            let samples = d.iter().map(|s| s.to_sample::<f32>()).collect();
            data(Ok(AudioChunk {
                samples,
                rate,
                channels,
            }));
        },
        move |e| err(Err(no_device(e))),
        None,
    )
}

impl AudioSource for CpalSource {
    fn start(&mut self, sink: AudioSink) -> Result<(), Fail> {
        #[cfg(target_os = "macos")]
        crate::permission::ensure_microphone()?;
        let dev = cpal::default_host()
            .default_input_device()
            .ok_or_else(|| no_device("no input device"))?;
        let supported = dev.default_input_config().map_err(no_device)?;
        let (format, cfg) = (supported.sample_format(), supported.config());
        let sink = Arc::new(sink);
        let stream = match format {
            SampleFormat::F32 => build::<f32>(&dev, &cfg, &sink),
            SampleFormat::F64 => build::<f64>(&dev, &cfg, &sink),
            SampleFormat::I8 => build::<i8>(&dev, &cfg, &sink),
            SampleFormat::I16 => build::<i16>(&dev, &cfg, &sink),
            SampleFormat::I32 => build::<i32>(&dev, &cfg, &sink),
            SampleFormat::I64 => build::<i64>(&dev, &cfg, &sink),
            SampleFormat::U8 => build::<u8>(&dev, &cfg, &sink),
            SampleFormat::U16 => build::<u16>(&dev, &cfg, &sink),
            SampleFormat::U32 => build::<u32>(&dev, &cfg, &sink),
            SampleFormat::U64 => build::<u64>(&dev, &cfg, &sink),
            other => {
                return Err((
                    ErrorCode::Audio,
                    format!("unsupported sample format {other:?}"),
                ))
            }
        }
        .map_err(no_device)?;
        stream.play().map_err(no_device)?;
        self.stream = Some(stream);
        Ok(())
    }

    fn stop(&mut self) {
        self.stream = None;
    }
}

#[cfg(test)]
mod tests {
    use cpal::Sample;

    #[test]
    fn integer_samples_scale_to_unit_range() {
        assert!((i16::MAX.to_sample::<f32>() - 1.0).abs() < 1e-3);
        assert!((0u16.to_sample::<f32>() + 1.0).abs() < 1e-3);
        assert_eq!(0i32.to_sample::<f32>(), 0.0);
    }
}
