//! Live audio input for [`SpeechAnalyzer`] (macOS 26+).
//!
//! [`SpeechAnalyzer::analyze_in_path`] reads a complete audio file. A
//! [`SpeechAnalyzerSession`] instead reads audio that you append while the
//! analysis runs, for example from a microphone or a system audio tap, and
//! delivers each module result to a callback as soon as the analyzer produces
//! it.
//!
//! ```no_run
//! use speech::prelude::*;
//!
//! # fn main() -> Result<(), SpeechError> {
//! let transcriber = SpeechTranscriber::new("en-US", SpeechTranscriberPreset::ProgressiveTranscription);
//! let analyzer = SpeechAnalyzer::new([transcriber]);
//! let session = analyzer.start_session(|event| match event {
//!     SpeechAnalyzerEvent::Transcription { result, .. } => {
//!         println!("{} (final: {})", result.transcript(), result.is_final());
//!     }
//!     SpeechAnalyzerEvent::Finished(outcome) => println!("finished: {outcome:?}"),
//!     _ => {}
//! })?;
//!
//! let samples = vec![0.0_f32; 16_000];
//! session.append_interleaved_f32(16_000.0, 1, &samples)?;
//! session.finish()?;
//! # Ok(())
//! # }
//! ```

use core::ffi::{c_char, c_void};
use core::ptr;

use doom_fish_utils::callback_context::CallbackContext;
use serde::Deserialize;

use crate::analyzer::{
    SpeechAnalyzer, SpeechAnalyzerPayload, SpeechDetectionResult, SpeechTranscriptionResult,
};
use crate::error::SpeechError;
use crate::ffi;
use crate::private::{
    error_from_status, error_from_status_and_message, error_from_status_or_json, json_cstring,
    parse_json_ptr,
};
use crate::request::{AudioFormat, AudioFormatPayload};

/// One event from a running [`SpeechAnalyzerSession`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SpeechAnalyzerEvent {
    /// A result from the [`crate::SpeechTranscriber`] at `module_index` in
    /// [`SpeechAnalyzer::modules`]. Results that are not final can be replaced
    /// by later results for the same audio.
    Transcription {
        module_index: usize,
        result: SpeechTranscriptionResult,
    },
    /// A result from the [`crate::SpeechDetector`] at `module_index` in
    /// [`SpeechAnalyzer::modules`].
    Detection {
        module_index: usize,
        result: SpeechDetectionResult,
    },
    /// The analysis has stopped and no more events follow. Contains the error
    /// if a module stopped because of a failure.
    Finished(Result<(), SpeechError>),
}

type Callback = Box<dyn Fn(SpeechAnalyzerEvent) + Send + Sync + 'static>;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventPayload {
    event: String,
    module_index: Option<usize>,
    transcriber_result: Option<SpeechTranscriptionResult>,
    detector_result: Option<SpeechDetectionResult>,
    error: Option<EventErrorPayload>,
}

#[derive(Debug, Deserialize)]
struct EventErrorPayload {
    status: i32,
    message: String,
}

fn parse_event(json: &str) -> Option<SpeechAnalyzerEvent> {
    let payload = serde_json::from_str::<EventPayload>(json).ok()?;
    match payload.event.as_str() {
        "transcription" => Some(SpeechAnalyzerEvent::Transcription {
            module_index: payload.module_index?,
            result: payload.transcriber_result?,
        }),
        "detection" => Some(SpeechAnalyzerEvent::Detection {
            module_index: payload.module_index?,
            result: payload.detector_result?,
        }),
        "finished" => Some(SpeechAnalyzerEvent::Finished(
            payload.error.map_or(Ok(()), |error| {
                Err(error_from_status_and_message(error.status, error.message))
            }),
        )),
        _ => None,
    }
}

/// # Safety
///
/// `user_info` must be `null` or a `CallbackContext<Callback>` pointer that
/// stays retained for the duration of the call.
/// `event_json` must be a valid NUL-terminated C string or `null`.
unsafe extern "C" fn trampoline(user_info: *mut c_void, event_json: *const c_char) {
    if event_json.is_null() {
        return;
    }
    // SAFETY: Caller guarantees event_json is a valid NUL-terminated C string.
    let json = unsafe { core::ffi::CStr::from_ptr(event_json) }.to_string_lossy();
    let Some(event) = parse_event(&json) else {
        return;
    };
    unsafe {
        CallbackContext::<Callback>::with(
            user_info,
            "speech::analyzer_session::trampoline",
            |callback| callback(event),
        );
    };
}

/// A running [`SpeechAnalyzer`] that reads audio you append.
///
/// Create it with [`SpeechAnalyzer::start_session`]. Dropping the session
/// cancels the analysis if it is still running, and the callback is not
/// called after the drop.
///
/// [`Self::finish`] and [`Self::cancel`] wait for the analyzer. Do not call
/// them from the event callback.
pub struct SpeechAnalyzerSession {
    token: *mut c_void,
    context: CallbackContext<Callback>,
}

// SAFETY: The Swift session serializes access to its input and converter with
// a lock, and `SpeechAnalyzer` is an actor.
unsafe impl Send for SpeechAnalyzerSession {}
unsafe impl Sync for SpeechAnalyzerSession {}

impl Drop for SpeechAnalyzerSession {
    fn drop(&mut self) {
        self.context.deactivate();
        if !self.token.is_null() {
            unsafe { ffi::sp_speech_analyzer_session_release(self.token) };
            self.token = ptr::null_mut();
        }
    }
}

impl SpeechAnalyzer {
    /// Start an analysis that reads audio appended to the returned
    /// [`SpeechAnalyzerSession`].
    ///
    /// This loads the models for the analyzer's modules before it returns.
    /// `callback` receives each module result as the analyzer produces it,
    /// then one [`SpeechAnalyzerEvent::Finished`] event. Events can arrive on
    /// different threads.
    ///
    /// Requires `SFSpeechRecognizer` authorization and, for
    /// [`crate::SpeechTranscriber`], an installed model for its locale (see
    /// [`crate::AssetInventory`]).
    ///
    /// # Errors
    ///
    /// Returns [`SpeechError::InvalidArgument`] if the analyzer has no modules,
    /// [`SpeechError::NotAuthorized`] if speech recognition is not authorized,
    /// or [`SpeechError::RecognizerUnavailable`] if the analyzer cannot run on
    /// this Mac or its modules have no compatible audio format.
    pub fn start_session<F>(&self, callback: F) -> Result<SpeechAnalyzerSession, SpeechError>
    where
        F: Fn(SpeechAnalyzerEvent) + Send + Sync + 'static,
    {
        if self.modules().is_empty() {
            return Err(SpeechError::InvalidArgument(
                "speech analyzer requires at least one module".into(),
            ));
        }
        let analyzer_json = json_cstring(
            &SpeechAnalyzerPayload::from(self),
            "speech analyzer configuration",
        )?;
        let callback: Callback = Box::new(callback);
        let context = CallbackContext::new(callback);
        let mut status = ffi::status::RECOGNIZER_UNAVAILABLE;
        let mut err_msg: *mut c_char = ptr::null_mut();
        let token = unsafe {
            ffi::sp_speech_analyzer_session_start(
                analyzer_json.as_ptr(),
                trampoline,
                context.as_ptr(),
                CallbackContext::<Callback>::RETAIN,
                CallbackContext::<Callback>::RELEASE,
                &raw mut status,
                &raw mut err_msg,
            )
        };
        if token.is_null() {
            return Err(unsafe { error_from_status_or_json(status, err_msg) });
        }
        Ok(SpeechAnalyzerSession { token, context })
    }
}

impl SpeechAnalyzerSession {
    /// The audio format that the analyzer reads. Audio appended in another
    /// sample rate or channel count is converted to this format.
    ///
    /// # Errors
    ///
    /// Returns an error if the Swift bridge cannot encode the format.
    pub fn audio_format(&self) -> Result<AudioFormat, SpeechError> {
        let mut json = ptr::null_mut();
        let mut err_msg = ptr::null_mut();
        let status = unsafe {
            ffi::sp_speech_analyzer_session_audio_format_json(
                self.token,
                &raw mut json,
                &raw mut err_msg,
            )
        };
        if status != ffi::status::OK {
            return Err(unsafe { error_from_status(status, err_msg) });
        }
        unsafe {
            parse_json_ptr::<AudioFormatPayload>(json, "speech analyzer session audio format")
        }
        .map(AudioFormat::from)
    }

    /// Append interleaved `f32` samples that continue directly after the
    /// previously appended audio.
    ///
    /// # Errors
    ///
    /// Returns [`SpeechError::InvalidArgument`] if `samples.len()` is not a
    /// multiple of `channels` or the session no longer accepts audio, or
    /// [`SpeechError::AudioLoadFailed`] if the audio cannot be converted.
    pub fn append_interleaved_f32(
        &self,
        sample_rate: f64,
        channels: usize,
        samples: &[f32],
    ) -> Result<(), SpeechError> {
        self.append_f32(sample_rate, channels, samples, None)
    }

    /// Append interleaved `f32` samples that start `start_seconds` after the
    /// start of the session's audio timeline.
    ///
    /// Use this after a gap in the input, for example when silence was not
    /// appended, so that result time ranges stay correct.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::append_interleaved_f32`], and
    /// [`SpeechError::InvalidArgument`] if `start_seconds` is negative or not
    /// finite.
    pub fn append_interleaved_f32_at(
        &self,
        sample_rate: f64,
        channels: usize,
        samples: &[f32],
        start_seconds: f64,
    ) -> Result<(), SpeechError> {
        self.append_f32(sample_rate, channels, samples, Some(start_seconds))
    }

    /// Append interleaved `i16` samples that continue directly after the
    /// previously appended audio.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::append_interleaved_f32`].
    pub fn append_interleaved_i16(
        &self,
        sample_rate: f64,
        channels: usize,
        samples: &[i16],
    ) -> Result<(), SpeechError> {
        self.append_i16(sample_rate, channels, samples, None)
    }

    /// Append interleaved `i16` samples that start `start_seconds` after the
    /// start of the session's audio timeline.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::append_interleaved_f32_at`].
    pub fn append_interleaved_i16_at(
        &self,
        sample_rate: f64,
        channels: usize,
        samples: &[i16],
        start_seconds: f64,
    ) -> Result<(), SpeechError> {
        self.append_i16(sample_rate, channels, samples, Some(start_seconds))
    }

    /// Request final results for all audio appended so far, for example at
    /// a pause in the speech. The session continues to accept audio.
    ///
    /// This method does not wait. The analyzer makes the results final after
    /// it has read some audio past the end of the current audio, so continue
    /// to append audio or call [`Self::finish`]. The final results arrive
    /// through the callback.
    ///
    /// # Errors
    ///
    /// Returns an error if the Swift bridge cannot reach the session.
    pub fn finalize(&self) -> Result<(), SpeechError> {
        self.finalize_raw(None)
    }

    /// Request final results for the audio up to `seconds` on the session's
    /// audio timeline. Like [`Self::finalize`], this method does not wait.
    ///
    /// # Errors
    ///
    /// Returns [`SpeechError::InvalidArgument`] if `seconds` is negative or
    /// not finite.
    pub fn finalize_through(&self, seconds: f64) -> Result<(), SpeechError> {
        self.finalize_raw(Some(seconds))
    }

    /// Stop accepting audio, make all results final and wait until the
    /// callback has received them and the [`SpeechAnalyzerEvent::Finished`]
    /// event.
    ///
    /// # Errors
    ///
    /// Returns an error if the analyzer fails.
    pub fn finish(&self) -> Result<(), SpeechError> {
        let mut err_msg: *mut c_char = ptr::null_mut();
        let status =
            unsafe { ffi::sp_speech_analyzer_session_finish(self.token, &raw mut err_msg) };
        status_result(status, err_msg)
    }

    /// Stop the analysis now. Results that are not final are discarded.
    /// Blocks until the callback has received the
    /// [`SpeechAnalyzerEvent::Finished`] event.
    ///
    /// # Errors
    ///
    /// Returns an error if the Swift bridge cannot reach the session.
    pub fn cancel(&self) -> Result<(), SpeechError> {
        let mut err_msg: *mut c_char = ptr::null_mut();
        let status =
            unsafe { ffi::sp_speech_analyzer_session_cancel(self.token, &raw mut err_msg) };
        status_result(status, err_msg)
    }

    fn append_f32(
        &self,
        sample_rate: f64,
        channels: usize,
        samples: &[f32],
        start_seconds: Option<f64>,
    ) -> Result<(), SpeechError> {
        let channels = channel_count(channels)?;
        let mut err_msg: *mut c_char = ptr::null_mut();
        let status = unsafe {
            ffi::sp_speech_analyzer_session_append_f32(
                self.token,
                samples.as_ptr(),
                samples.len(),
                sample_rate,
                channels,
                true,
                start_seconds.is_some(),
                start_seconds.unwrap_or_default(),
                &raw mut err_msg,
            )
        };
        status_result(status, err_msg)
    }

    fn append_i16(
        &self,
        sample_rate: f64,
        channels: usize,
        samples: &[i16],
        start_seconds: Option<f64>,
    ) -> Result<(), SpeechError> {
        let channels = channel_count(channels)?;
        let mut err_msg: *mut c_char = ptr::null_mut();
        let status = unsafe {
            ffi::sp_speech_analyzer_session_append_i16(
                self.token,
                samples.as_ptr(),
                samples.len(),
                sample_rate,
                channels,
                true,
                start_seconds.is_some(),
                start_seconds.unwrap_or_default(),
                &raw mut err_msg,
            )
        };
        status_result(status, err_msg)
    }

    fn finalize_raw(&self, through_seconds: Option<f64>) -> Result<(), SpeechError> {
        let mut err_msg: *mut c_char = ptr::null_mut();
        let status = unsafe {
            ffi::sp_speech_analyzer_session_finalize(
                self.token,
                through_seconds.is_some(),
                through_seconds.unwrap_or_default(),
                &raw mut err_msg,
            )
        };
        status_result(status, err_msg)
    }
}

fn channel_count(channels: usize) -> Result<i32, SpeechError> {
    i32::try_from(channels)
        .map_err(|_| SpeechError::InvalidArgument("channel count does not fit into i32".into()))
}

fn status_result(status: i32, err_msg: *mut c_char) -> Result<(), SpeechError> {
    if status == ffi::status::OK {
        Ok(())
    } else {
        Err(unsafe { error_from_status_or_json(status, err_msg) })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use doom_fish_utils::callback_context::CallbackContext;

    use super::{parse_event, trampoline, Callback, SpeechAnalyzerEvent};
    use crate::analyzer::SpeechModuleResult;
    use crate::error::SpeechError;
    use crate::ffi;

    type Events = Arc<Mutex<Vec<SpeechAnalyzerEvent>>>;

    fn recording_context() -> (CallbackContext<Callback>, Events) {
        let events = Events::default();
        let sink = Arc::clone(&events);
        let callback: Callback = Box::new(move |event| {
            sink.lock().unwrap().push(event);
        });
        (CallbackContext::new(callback), events)
    }

    fn exercise_relay(context: *mut core::ffi::c_void, detection_count: usize, finish: bool) {
        unsafe {
            ffi::sp_analyzer_event_relay_exercise(
                trampoline,
                context,
                CallbackContext::<Callback>::RETAIN,
                CallbackContext::<Callback>::RELEASE,
                detection_count,
                finish,
            );
        }
    }

    #[test]
    fn transcription_events_decode_with_their_module_index() {
        let event = parse_event(
            r#"{"event":"transcription","moduleIndex":1,"transcriberResult":{
                "range":{"startSeconds":1.5,"durationSeconds":2.0},
                "resultsFinalizationTimeSeconds":3.5,
                "text":{"text":"hello world","spans":[]},
                "alternatives":[],"isFinal":false}}"#,
        )
        .unwrap();
        let SpeechAnalyzerEvent::Transcription {
            module_index,
            result,
        } = event
        else {
            panic!("expected a transcription event, got {event:?}");
        };
        assert_eq!(module_index, 1);
        assert_eq!(result.transcript(), "hello world");
        assert!(!result.is_final());
        assert!((result.audio_time_range().start_seconds - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn finished_events_carry_the_failure() {
        assert_eq!(
            parse_event(r#"{"event":"finished"}"#),
            Some(SpeechAnalyzerEvent::Finished(Ok(())))
        );
        let Some(SpeechAnalyzerEvent::Finished(Err(error))) = parse_event(
            r#"{"event":"finished","error":{"status":-4,"message":"audio conversion failed"}}"#,
        ) else {
            panic!("expected a failed finished event");
        };
        assert!(
            matches!(error, SpeechError::AudioLoadFailed(message) if message == "audio conversion failed")
        );
    }

    #[test]
    fn malformed_events_are_ignored() {
        assert_eq!(
            parse_event(r#"{"event":"transcription","moduleIndex":0}"#),
            None
        );
        assert_eq!(parse_event(r#"{"event":"volatileRange"}"#), None);
        assert_eq!(parse_event("not json"), None);
    }

    #[test]
    fn the_relay_stops_delivering_after_the_finished_event() {
        let (context, events) = recording_context();
        exercise_relay(context.as_ptr(), 2, true);
        let events_seen = events.lock().unwrap().clone();
        assert_eq!(events_seen.len(), 3);
        assert!(matches!(
            events_seen[0],
            SpeechAnalyzerEvent::Detection {
                module_index: 0,
                ..
            }
        ));
        assert_eq!(events_seen[2], SpeechAnalyzerEvent::Finished(Ok(())));
        drop(context);
        assert_eq!(Arc::strong_count(&events), 1);
    }

    #[test]
    fn the_relay_releases_its_reference_without_a_finished_event() {
        let (context, events) = recording_context();
        exercise_relay(context.as_ptr(), 2, false);
        assert_eq!(events.lock().unwrap().len(), 2);
        drop(context);
        assert_eq!(Arc::strong_count(&events), 1);
    }

    #[test]
    fn events_after_the_handle_is_dropped_never_reach_the_callback() {
        let (context, events) = recording_context();
        let session_reference = context.retained_ptr();
        drop(context);

        exercise_relay(session_reference, 2, true);
        assert!(events.lock().unwrap().is_empty());
        assert_eq!(Arc::strong_count(&events), 2);

        unsafe { (CallbackContext::<Callback>::RELEASE)(session_reference) };
        assert_eq!(Arc::strong_count(&events), 1);
    }
}
