//! Meeting capture on Windows (WASAPI) and macOS (Core Audio), through cpal.
//!
//! Neither platform has a `pw-record` to run as a child, so the daemon opens
//! the microphone itself. One thread per chunk owns the input stream: the
//! sound card's callback downmixes and resamples to 16 kHz mono (see
//! `logbook_core::pcm`) and hands the samples to that thread, which writes
//! the WAV. The stream is opened only by [`start`], which the daemon calls
//! only for a meeting someone started, and closed when the chunk stops; the
//! audio goes nowhere but the chunk file.
//!
//! The header's sizes are written when the chunk closes. A daemon that dies
//! mid-chunk leaves them at zero, which the WAV reader takes to mean "to the
//! end of the file"; the transcribe worker gives the transcriber a copy with
//! the sizes filled in, since other readers believe the zero.

use crate::capture::Recorder;
use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use logbook_core::{media, pcm};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

enum Msg {
    Samples(Vec<i16>),
    Failed(String),
    Stop,
}

struct Native {
    tx: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
    /// Why the chunk ended on its own.
    why: Arc<Mutex<Option<String>>>,
}

/// How long a device may take to open: a permission prompt, a slow driver.
const OPEN_WAIT: Duration = Duration::from_secs(10);

impl Native {
    /// Leaves a thread stuck opening a device to itself: waiting for it
    /// could take forever. If the device opens after all, the stop it was
    /// sent closes it.
    fn abandon(mut self) {
        let _ = self.tx.send(Msg::Stop);
        self.thread = None;
    }
}

impl Recorder for Native {
    fn pid(&self) -> Option<i32> {
        None
    }

    fn ended(&mut self) -> Option<String> {
        if self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
            return None;
        }
        Some(
            self.why
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_else(|| "the input stream closed".into()),
        )
    }

    fn stop(&mut self) {
        let _ = self.tx.send(Msg::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    fn name(&self) -> &'static str {
        "the microphone"
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Opens the configured input (`meeting.source` names a device, empty is
/// the default one) and starts writing `path`.
pub fn start(source: &str, path: &Path) -> Result<Box<dyn Recorder>> {
    let source = source.trim().to_string();
    let path = path.to_path_buf();
    let (tx, rx) = channel::<Msg>();
    let (ready_tx, ready_rx) = channel::<Result<()>>();
    let why = Arc::new(Mutex::new(None));
    let thread = {
        let tx = tx.clone();
        let why = why.clone();
        std::thread::Builder::new()
            .name("logbook-capture".into())
            .spawn(move || record(&source, &path, tx, rx, ready_tx, why))?
    };
    let rec = Native {
        tx,
        thread: Some(thread),
        why,
    };
    match ready_rx.recv_timeout(OPEN_WAIT) {
        Ok(Ok(())) => Ok(Box::new(rec)),
        Ok(Err(e)) => Err(e),
        Err(_) => {
            rec.abandon();
            Err(anyhow!("the microphone did not open"))
        }
    }
}

/// The chunk's thread: opens the stream, writes what arrives, closes the
/// file.
fn record(
    source: &str,
    path: &Path,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    ready: Sender<Result<()>>,
    why: Arc<Mutex<Option<String>>>,
) {
    let opened = open(source, path, tx);
    let (stream, mut file) = match opened {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let mut written: u64 = 0;
    let mut failed = None;
    for msg in &rx {
        match msg {
            Msg::Samples(s) => {
                if let Err(e) = file.write_all(&pcm::le_bytes(&s)) {
                    failed = Some(format!("writing {}: {e}", path.display()));
                    break;
                }
                written += s.len() as u64 * 2;
            }
            Msg::Failed(e) => {
                failed = Some(e);
                break;
            }
            Msg::Stop => break,
        }
    }
    drop(stream);
    // What the callback sent before the stream closed.
    for msg in rx.try_iter() {
        if let Msg::Samples(s) = msg {
            if file.write_all(&pcm::le_bytes(&s)).is_ok() {
                written += s.len() as u64 * 2;
            }
        }
    }
    let closed = finish(&mut file, written);
    if let Err(e) = closed {
        failed.get_or_insert_with(|| format!("closing {}: {e}", path.display()));
    }
    *why.lock().unwrap_or_else(|e| e.into_inner()) = failed;
}

/// Writes the sizes into the header and closes the file.
fn finish(file: &mut std::io::BufWriter<std::fs::File>, written: u64) -> std::io::Result<()> {
    file.flush()?;
    let data = u32::try_from(written).unwrap_or(0);
    let f = file.get_mut();
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&media::wav_header(pcm::RATE, 1, 16, data))?;
    f.sync_all()
}

type Opened = (cpal::Stream, std::io::BufWriter<std::fs::File>);

/// A chunk file whose header says "to the end of the file" until
/// [`finish`] writes the sizes.
fn create(path: &Path) -> Result<std::io::BufWriter<std::fs::File>> {
    let mut file = std::io::BufWriter::new(
        std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?,
    );
    file.write_all(&media::wav_header(pcm::RATE, 1, 16, 0))?;
    Ok(file)
}

fn open(source: &str, path: &Path, tx: Sender<Msg>) -> Result<Opened> {
    let host = cpal::default_host();
    let device = if source.is_empty() {
        host.default_input_device()
            .ok_or_else(|| anyhow!("there is no microphone"))?
    } else {
        host.input_devices()
            .map_err(|e| anyhow!("cannot list microphones: {e}"))?
            .find(|d| {
                d.description()
                    .is_ok_and(|n| n.name().eq_ignore_ascii_case(source))
            })
            .ok_or_else(|| anyhow!("no microphone is called {source}"))?
    };
    let supported = device
        .default_input_config()
        .map_err(|e| anyhow!("the microphone has no input format: {e}"))?;
    let config = supported.config();
    let file = create(path)?;
    let rate = config.sample_rate;
    let channels = config.channels;
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, config, tx),
        SampleFormat::F64 => build::<f64>(&device, config, tx),
        SampleFormat::I16 => build::<i16>(&device, config, tx),
        SampleFormat::I32 => build::<i32>(&device, config, tx),
        SampleFormat::U16 => build::<u16>(&device, config, tx),
        SampleFormat::U8 => build::<u8>(&device, config, tx),
        other => {
            return Err(anyhow!(
                "the microphone sends {other}, which Logbook cannot read"
            ))
        }
    }
    .map_err(|e| anyhow!("cannot open the microphone: {e}"))?;
    stream
        .play()
        .map_err(|e| anyhow!("cannot start the microphone: {e}"))?;
    log!("recording {rate} Hz x{channels} into {}", path.display());
    Ok((stream, file))
}

/// Whether an error means no more audio comes. A default input that moved
/// to another device keeps going, and an overrun lost a moment under load:
/// closing the chunk for it would lose more.
fn ends_the_stream(kind: cpal::ErrorKind) -> bool {
    use cpal::ErrorKind::{DeviceChanged, RealtimeDenied, Xrun};
    !matches!(kind, DeviceChanged | RealtimeDenied | Xrun)
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    tx: Sender<Msg>,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let mut mono = pcm::Mono16k::new(config.sample_rate, config.channels);
    let mut floats: Vec<f32> = vec![];
    let data_tx = tx.clone();
    device.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], _| {
            floats.clear();
            floats.extend(data.iter().map(|s| f32::from_sample_(*s)));
            let mut out = Vec::with_capacity(floats.len() / 2);
            mono.push(&floats, &mut out);
            if !out.is_empty() {
                let _ = data_tx.send(Msg::Samples(out));
            }
        },
        move |e| {
            if ends_the_stream(e.kind()) {
                let _ = tx.send(Msg::Failed(format!("the microphone stopped: {e}")));
            }
        },
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_glitch_does_not_end_a_chunk() {
        use cpal::ErrorKind::*;
        assert!(!ends_the_stream(Xrun));
        assert!(!ends_the_stream(DeviceChanged));
        assert!(ends_the_stream(DeviceNotAvailable));
        assert!(ends_the_stream(StreamInvalidated));
    }

    /// The file side of a chunk, with made-up samples: no device opens.
    #[test]
    fn a_chunk_reads_back_with_and_without_its_sizes() {
        let dir = std::env::temp_dir().join(format!("logbook-native-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("chunk-001-100200.wav");
        let mut f = create(&path).unwrap();
        let mut m = pcm::Mono16k::new(48_000, 2);
        let mut out = vec![];
        m.push(&vec![0.1f32; 48_000 * 2 * 2], &mut out);
        f.write_all(&pcm::le_bytes(&out)).unwrap();
        f.flush().unwrap();
        // A daemon that died here leaves zero sizes: still two seconds.
        let crashed = media::read_wav(&path).unwrap();
        assert!((crashed.secs() - 2.0).abs() < 0.01, "{}", crashed.secs());
        finish(&mut f, out.len() as u64 * 2).unwrap();
        drop(f);
        let w = media::read_wav(&path).unwrap();
        assert_eq!((w.rate, w.channels, w.bits), (16_000, 1, 16));
        assert!((w.secs() - 2.0).abs() < 0.01, "{}", w.secs());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
