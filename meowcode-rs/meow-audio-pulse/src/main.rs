//! Windows WASAPI loopback -> 24-band spectrum levels for the chat navigator pulse.
//!
//! Why this exists: Chromium's `getDisplayMedia({ audio: "loopback" })` refuses to
//! start audio on some USB headset drivers (`NotReadableError: Could not start audio
//! source`). The native WASAPI path used by Discord/Teams works on those devices, so
//! the desktop spawns this helper and feeds the renderer 24 raw levels at ~60 fps.
//!
//! Protocol (one JSON object per stdout line):
//!   {"type":"ready","sampleRate":48000,"channels":8}
//!   {"type":"bands","bands":[0.0, ... 24 values ...]}
//!   {"type":"error","message":"..."} (then exit)
//!
//! The helper is a passive pipe: Electron kills it on stop; stdin EOF also exits.

use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

const BANDS: usize = 24;
const FFT_SIZE: usize = 1024;
const TICK: Duration = Duration::from_millis(16);
const MAX_SAMPLES: usize = FFT_SIZE * 4;

fn main() {
    #[cfg(windows)]
    {
        if let Err(message) = run() {
            emit(json!({ "type": "error", "message": message }));
            std::process::exit(1);
        }
    }
    #[cfg(not(windows))]
    {
        emit(json!({
            "type": "error",
            "message": "meow-audio-pulse is only available on Windows",
        }));
        std::process::exit(1);
    }
}

fn emit(value: serde_json::Value) -> bool {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{value}")
        .and_then(|_| stdout.flush())
        .is_ok()
}

#[cfg(windows)]
fn run() -> Result<(), String> {
    use wasapi::{DeviceEnumerator, Direction, initialize_mta};

    initialize_mta()
        .ok()
        .map_err(|error| format!("COM initialization failed: {error}"))?;
    let enumerator = DeviceEnumerator::new()
        .map_err(|error| format!("audio device enumerator failed: {error}"))?;
    let device = enumerator
        .get_default_device(Direction::Render)
        .map_err(|error| format!("no default playback device: {error}"))?;
    let mut client = device
        .get_iaudioclient()
        .map_err(|error| format!("audio client activation failed: {error}"))?;
    let format = client
        .get_mixformat()
        .map_err(|error| format!("mix format unavailable: {error}"))?;
    let (default_period, _min_period) = client
        .get_device_period()
        .map_err(|error| format!("device period unavailable: {error}"))?;
    let mode = wasapi::StreamMode::EventsShared {
        autoconvert: false,
        buffer_duration_hns: default_period,
    };
    client
        .initialize_client(&format, Direction::Capture, mode, None)
        .map_err(|error| format!("loopback initialization failed: {error}"))?;

    let channels = format.get_nchannels().max(1) as usize;
    let sample_rate = format.get_samplespersec();
    let bits = format.get_bitspersample();
    let block_align = format.get_blockalign() as usize;
    let sample_type = format
        .get_subformat()
        .map_err(|error| format!("unsupported mix format: {error}"))?;
    let buffer_frames = client
        .get_buffer_size()
        .map_err(|error| format!("capture buffer size unavailable: {error}"))?
        .max(128) as usize;
    let capture = client
        .get_audiocaptureclient()
        .map_err(|error| format!("capture client unavailable: {error}"))?;
    let capture_event = client
        .set_get_eventhandle()
        .map_err(|error| format!("capture event unavailable: {error}"))?;
    client
        .start_stream()
        .map_err(|error| format!("loopback start failed: {error}"))?;

    emit(json!({
        "type": "ready",
        "sampleRate": sample_rate,
        "channels": channels,
        "bits": bits,
    }));

    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            let stdin = io::stdin();
            let mut line = String::new();
            while stdin.lock().read_line(&mut line).unwrap_or(0) > 0 {
                if line.trim() == "stop" {
                    stop.store(true, Ordering::SeqCst);
                    return;
                }
                line.clear();
            }
            stop.store(true, Ordering::SeqCst);
        });
    }

    let mut samples: Vec<f32> = Vec::with_capacity(MAX_SAMPLES);
    let mut bytes = vec![0u8; buffer_frames * block_align.max(1)];
    let mut planner = rustfft::FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(FFT_SIZE);
    let hann: Vec<f32> = (0..FFT_SIZE)
        .map(|index| {
            let x = std::f32::consts::PI * 2.0 * index as f32 / FFT_SIZE as f32;
            0.5 - 0.5 * x.cos()
        })
        .collect();
    let mut spectrum = vec![rustfft::num_complex::Complex::new(0.0f32, 0.0f32); FFT_SIZE];
    let band_edges = band_edges(FFT_SIZE / 2, BANDS);
    let mut next_tick = Instant::now();
    let debug = std::env::var_os("MEOW_AUDIO_DEBUG").is_some();
    let mut total_frames: u64 = 0;
    let mut max_abs: f32 = 0.0;
    let mut last_debug = Instant::now();

    let mut loop_index: u64 = 0;
    while !stop.load(Ordering::SeqCst) {
        loop_index += 1;
        if debug && loop_index <= 5 {
            eprintln!("loop {loop_index}: wait");
        }
        let signalled = capture_event.wait_for_event(10).is_ok();
        if debug && loop_index <= 5 {
            eprintln!("loop {loop_index}: signalled={signalled}");
        }
        if signalled {
            if debug && loop_index <= 5 {
                eprintln!("loop {loop_index}: read");
            }
            match capture.read_from_device(&mut bytes) {
                Ok((frames, _info)) => {
                    total_frames += u64::from(frames);
                    for frame in 0..frames as usize {
                        let start = frame * block_align;
                        let channel_bytes = block_align / channels;
                        let mut sum = 0.0f32;
                        for channel in 0..channels {
                            let offset = start + channel * channel_bytes;
                            sum += read_sample(&bytes, offset, bits, &sample_type);
                        }
                        let mono = sum / channels as f32;
                        max_abs = max_abs.max(mono.abs());
                        samples.push(mono);
                    }
                    if samples.len() > MAX_SAMPLES {
                        let excess = samples.len() - FFT_SIZE * 2;
                        samples.drain(..excess);
                    }
                    if debug && loop_index <= 5 {
                        eprintln!("loop {loop_index}: read frames={frames}");
                    }
                }
                Err(error) => {
                    return Err(format!("loopback read failed: {error}"));
                }
            }
        }

        if debug && last_debug.elapsed() >= Duration::from_secs(1) {
            last_debug = Instant::now();
            eprintln!(
                "frames={} samples={} max={:.6} rate={} ch={} bits={}",
                total_frames,
                samples.len(),
                max_abs,
                sample_rate,
                channels,
                bits
            );
            max_abs = 0.0;
        }
        if Instant::now() >= next_tick {
            next_tick += TICK;
            let bands = if samples.len() >= FFT_SIZE {
                let tail = &samples[samples.len() - FFT_SIZE..];
                for (index, value) in tail.iter().enumerate() {
                    spectrum[index] = rustfft::num_complex::Complex::new(*value * hann[index], 0.0);
                }
                fft.process(&mut spectrum);
                bands_from_spectrum(&spectrum, &band_edges)
            } else {
                vec![0.0f32; BANDS]
            };
            if !emit(json!({ "type": "bands", "bands": bands })) {
                return Ok(());
            }
            if samples.len() > FFT_SIZE {
                samples.drain(..samples.len() - FFT_SIZE);
            }
        }
        thread::sleep(Duration::from_millis(4));
    }
    let _ = client.stop_stream();
    Ok(())
}

#[cfg(windows)]
fn read_sample(bytes: &[u8], offset: usize, bits: u16, sample_type: &wasapi::SampleType) -> f32 {
    use wasapi::SampleType;
    match sample_type {
        SampleType::Float if bits == 32 => {
            let mut raw = [0u8; 4];
            raw.copy_from_slice(&bytes[offset..offset + 4]);
            f32::from_le_bytes(raw)
        }
        SampleType::Int if bits == 16 => {
            let mut raw = [0u8; 2];
            raw.copy_from_slice(&bytes[offset..offset + 2]);
            i16::from_le_bytes(raw) as f32 / 32768.0
        }
        SampleType::Int if bits == 24 => {
            let raw = &bytes[offset..offset + 3];
            let value = i32::from_le_bytes([0, raw[0], raw[1], raw[2]]) >> 8;
            value as f32 / 8_388_608.0
        }
        SampleType::Int if bits == 32 => {
            let mut raw = [0u8; 4];
            raw.copy_from_slice(&bytes[offset..offset + 4]);
            i32::from_le_bytes(raw) as f32 / 2_147_483_648.0
        }
        _ => 0.0,
    }
}

#[cfg(windows)]
fn band_edges(bin_count: usize, bands: usize) -> Vec<(usize, usize)> {
    let max_bin = ((bin_count as f32 * 0.8) as usize).max(bands + 1);
    let mut edges = Vec::with_capacity(bands);
    let mut prev = 1usize;
    for index in 0..bands {
        let hi = ((max_bin as f32).powf((index + 1) as f32 / bands as f32) as usize)
            .max(prev + 1)
            .min(max_bin);
        edges.push((prev, hi));
        prev = hi;
    }
    edges
}

#[cfg(windows)]
fn bands_from_spectrum(
    spectrum: &[rustfft::num_complex::Complex<f32>],
    edges: &[(usize, usize)],
) -> Vec<f32> {
    let last = edges.len().saturating_sub(1).max(1);
    let scale = 2.0 / FFT_SIZE as f32;
    edges
        .iter()
        .enumerate()
        .map(|(index, (lo, hi))| {
            let mut sum = 0.0f32;
            let mut count = 0usize;
            for bin in *lo..*hi {
                if let Some(value) = spectrum.get(bin) {
                    sum += value.norm();
                    count += 1;
                }
            }
            let average = sum / count.max(1) as f32;
            let tilt = 1.0 + 1.2 * (index as f32 / last as f32);
            (average * scale * tilt).clamp(0.0, 1.0)
        })
        .collect()
}
