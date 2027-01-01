//! Stream audio into a `SpeechAnalyzer` session in small chunks, as a live
//! source such as a microphone would, and print each result as it arrives.
//!
//! The audio is 22.05 kHz speech from `/usr/bin/say`, so the session converts
//! it to the analyzer's format. The same speech is then appended a second time
//! after two seconds of silence.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use speech::prelude::*;

const TEXT: &str = "the quick brown fox jumps over the lazy dog";

fn main() -> Result<(), Box<dyn Error>> {
    let status = SpeechRecognizer::authorization_status();
    println!("authorization status: {status:?}");
    if !status.is_authorized() {
        let new_status = SpeechRecognizer::request_authorization()?;
        println!("after request: {new_status:?}");
        if !new_status.is_authorized() {
            eprintln!("\nSKIP: speech recognition not authorized for the analyzer session.");
            return Ok(());
        }
    }

    if !SpeechTranscriber::is_available() {
        eprintln!("\nSKIP: SpeechTranscriber unavailable on this macOS/SDK combination.");
        return Ok(());
    }
    let Some(locale) = SpeechTranscriber::supported_locale_equivalent_to("en-US")? else {
        eprintln!("\nSKIP: SpeechTranscriber does not support en-US.");
        return Ok(());
    };
    if !SpeechTranscriber::installed_locales()?.contains(&locale) {
        eprintln!("\nSKIP: no SpeechTranscriber model is installed for {locale}.");
        return Ok(());
    }

    let audio_path: PathBuf = std::env::current_dir()?.join("target/analyzer_session_live.wav");
    let _ = std::fs::remove_file(&audio_path);
    let status = Command::new("/usr/bin/say")
        .args(["--file-format=WAVE", "--data-format=LEI16@22050", "-o"])
        .arg(&audio_path)
        .arg(TEXT)
        .status()?;
    if !status.success() {
        return Err(format!("`say` failed with status {status}").into());
    }
    let (sample_rate, channels, samples) = read_wav_i16(&audio_path)?;
    let frames = u32::try_from(samples.len() / channels)?;
    let duration = f64::from(frames) / f64::from(sample_rate);
    println!("input: {sample_rate} Hz, {channels} channel(s), {duration:.2} s");

    let transcriber =
        SpeechTranscriber::new(locale, SpeechTranscriberPreset::ProgressiveTranscription);
    let analyzer = SpeechAnalyzer::new([transcriber]);
    let session = analyzer.start_session(|event| match event {
        SpeechAnalyzerEvent::Transcription { result, .. } => {
            let range = result.audio_time_range();
            println!(
                "[{:>6.2}–{:>6.2} s] {} {}",
                range.start_seconds,
                range.start_seconds + range.duration_seconds,
                if result.is_final() {
                    "final   "
                } else {
                    "volatile"
                },
                result.transcript().trim()
            );
        }
        SpeechAnalyzerEvent::Finished(outcome) => println!("finished: {outcome:?}"),
        other => println!("{other:?}"),
    })?;
    println!("analyzer format: {:?}", session.audio_format()?);

    let chunk_len = (sample_rate as usize / 10) * channels;
    for chunk in samples.chunks(chunk_len) {
        session.append_interleaved_i16(f64::from(sample_rate), channels, chunk)?;
        thread::sleep(Duration::from_millis(100));
    }
    let silence = vec![0_i16; sample_rate as usize * 2 * channels];
    session.append_interleaved_i16(f64::from(sample_rate), channels, &silence)?;
    session.append_interleaved_i16(f64::from(sample_rate), channels, &samples)?;
    session.finish()?;
    Ok(())
}

/// Read a PCM WAV file with 16-bit samples.
fn read_wav_i16(path: &Path) -> Result<(u32, usize, Vec<i16>), Box<dyn Error>> {
    let bytes = std::fs::read(path)?;
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a WAV file".into());
    }
    let mut format = None;
    let mut offset = 12;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into()?) as usize;
        let body = bytes
            .get(offset + 8..offset + 8 + size)
            .ok_or("truncated WAV chunk")?;
        match id {
            b"fmt " => {
                let channels = u16::from_le_bytes(body[2..4].try_into()?);
                let sample_rate = u32::from_le_bytes(body[4..8].try_into()?);
                let bits = u16::from_le_bytes(body[14..16].try_into()?);
                if bits != 16 {
                    return Err(format!("expected 16-bit samples, got {bits}").into());
                }
                format = Some((sample_rate, usize::from(channels)));
            }
            b"data" => {
                let (sample_rate, channels) = format.ok_or("WAV data before format")?;
                let samples = body
                    .chunks_exact(2)
                    .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
                    .collect();
                return Ok((sample_rate, channels, samples));
            }
            _ => {}
        }
        offset += 8 + size + (size & 1);
    }
    Err("WAV file has no data chunk".into())
}
