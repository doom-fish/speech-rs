import AVFoundation
import CoreMedia
import Foundation
import Speech

/// Receives one JSON-encoded analyzer session event. The pointer is only
/// valid for the duration of the call.
public typealias SPXAnalyzerEventCallback = @convention(c) (
  UnsafeMutableRawPointer?,  // user_info
  UnsafePointer<CChar>?  // event JSON (NUL-terminated, transient)
) -> Void

struct SPXAnalyzerSessionErrorPayload: Codable, Sendable {
  var status: Int32
  var message: String
}

struct SPXAnalyzerSessionEventPayload: Codable, Sendable {
  var event: String
  var moduleIndex: Int?
  var transcriberResult: SPXSpeechTranscriberResultPayload?
  var detectorResult: SPXSpeechDetectorResultPayload?
  var error: SPXAnalyzerSessionErrorPayload?

  static func finished(error: SPXAnalyzerSessionErrorPayload?) -> Self {
    Self(
      event: "finished", moduleIndex: nil, transcriberResult: nil, detectorResult: nil,
      error: error)
  }
}

/// Delivers session events to Rust and holds a reference on the Rust callback
/// context until the terminal `finished` event has been delivered.
final class SPXAnalyzerEventRelay: @unchecked Sendable {
  private let callback: SPXAnalyzerEventCallback
  private let ctxRetain: SPContextRefCallback
  private let ctxRelease: SPContextRefCallback
  private let lock = NSLock()
  private var userInfo: UnsafeMutableRawPointer?

  init(
    callback: @escaping SPXAnalyzerEventCallback,
    userInfo: UnsafeMutableRawPointer?,
    ctxRetain: @escaping SPContextRefCallback,
    ctxRelease: @escaping SPContextRefCallback
  ) {
    self.callback = callback
    self.ctxRetain = ctxRetain
    self.ctxRelease = ctxRelease
    self.userInfo = userInfo
    ctxRetain(userInfo)
  }

  deinit {
    if let userInfo {
      ctxRelease(userInfo)
    }
  }

  func deliver(_ payload: SPXAnalyzerSessionEventPayload) {
    let isTerminal = payload.event == "finished"
    lock.lock()
    guard let context = userInfo else {
      lock.unlock()
      return
    }
    if isTerminal {
      userInfo = nil
    } else {
      ctxRetain(context)
    }
    lock.unlock()
    if let json = try? spxEncodeJSON(payload) {
      json.withCString { callback(context, $0) }
    } else {
      callback(context, nil)
    }
    ctxRelease(context)
  }
}

func spxAnalyzerSessionErrorPayload(_ error: Error) -> SPXAnalyzerSessionErrorPayload {
  let bridgeError: SPXBridgeError
  if let error = error as? SPXBridgeError {
    bridgeError = error
  } else {
    bridgeError = .framework(error)
  }
  return SPXAnalyzerSessionErrorPayload(
    status: bridgeError.statusCode, message: spxErrorMessage(bridgeError))
}

#if SPEECH_HAS_MACOS26_SDK
@available(macOS 26.0, *)
private func spxForwardAnalyzerResults(
  modules: [any SpeechModule],
  relay: SPXAnalyzerEventRelay
) async {
  var failure: SPXAnalyzerSessionErrorPayload?
  do {
    try await withThrowingTaskGroup(of: Void.self) { group in
      for (index, module) in modules.enumerated() {
        if let transcriber = module as? SpeechTranscriber {
          group.addTask {
            for try await result in transcriber.results {
              relay.deliver(
                SPXAnalyzerSessionEventPayload(
                  event: "transcription", moduleIndex: index,
                  transcriberResult: spxEncodeSpeechTranscriberResult(result),
                  detectorResult: nil, error: nil))
            }
          }
        } else if let detector = module as? SpeechDetector {
          group.addTask {
            for try await result in detector.results {
              relay.deliver(
                SPXAnalyzerSessionEventPayload(
                  event: "detection", moduleIndex: index, transcriberResult: nil,
                  detectorResult: spxEncodeSpeechDetectorResult(result), error: nil))
            }
          }
        }
      }
      try await group.waitForAll()
    }
  } catch is CancellationError {
    failure = nil
  } catch {
    failure = spxAnalyzerSessionErrorPayload(error)
  }
  relay.deliver(.finished(error: failure))
}

/// A `SpeechAnalyzer` that reads from an `AnalyzerInput` stream fed by the
/// caller. Appended audio is converted to the analyzer's audio format.
@available(macOS 26.0, *)
final class SPXAnalyzerSession: @unchecked Sendable {
  let analyzer: SpeechAnalyzer
  let format: AVAudioFormat
  private let input: AsyncStream<AnalyzerInput>.Continuation
  private let resultTask: Task<Void, Never>
  private let lock = NSLock()
  private var converter: AVAudioConverter?
  private var inputFinished = false
  // End of the audio yielded so far, on the analyzer's timeline.
  private var audioEnd = CMTime.zero
  // Start time of converted audio that the converter has not output yet.
  private var pendingStartTime: CMTime?

  private init(
    analyzer: SpeechAnalyzer,
    format: AVAudioFormat,
    input: AsyncStream<AnalyzerInput>.Continuation,
    resultTask: Task<Void, Never>
  ) {
    self.analyzer = analyzer
    self.format = format
    self.input = input
    self.resultTask = resultTask
  }

  static func start(
    payload: SPXSpeechAnalyzerPayload,
    relay: SPXAnalyzerEventRelay
  ) async throws -> SPXAnalyzerSession {
    try spxEnsureAuthorized()
    guard !payload.modules.isEmpty else {
      throw SPXBridgeError.invalidArgument("speech analyzer requires at least one module")
    }

    let modules = try payload.modules.map(spxMakeSpeechModule)
    let analyzer = SpeechAnalyzer(
      modules: modules, options: try spxMakeAnalyzerOptions(from: payload.options))
    try await analyzer.setContext(spxMakeAnalysisContext(from: payload.context))
    guard let format = await SpeechAnalyzer.bestAvailableAudioFormat(compatibleWith: modules)
    else {
      throw SPXBridgeError.recognizerUnavailable(
        "no audio format is compatible with the speech analyzer modules")
    }
    try await analyzer.prepareToAnalyze(in: format)

    let (stream, input) = AsyncStream<AnalyzerInput>.makeStream()
    let resultTask = Task { await spxForwardAnalyzerResults(modules: modules, relay: relay) }
    do {
      try await analyzer.start(inputSequence: stream)
    } catch {
      input.finish()
      await analyzer.cancelAndFinishNow()
      await resultTask.value
      throw error
    }
    return SPXAnalyzerSession(
      analyzer: analyzer, format: format, input: input, resultTask: resultTask)
  }

  func append(_ buffer: AVAudioPCMBuffer, startSeconds: Double?) throws {
    lock.lock()
    defer { lock.unlock() }
    guard !inputFinished else {
      throw SPXBridgeError.invalidArgument("the speech analyzer session no longer accepts audio")
    }
    guard buffer.frameLength > 0 else { return }

    let startTime = startSeconds.map {
      CMTime(seconds: $0, preferredTimescale: CMTimeScale(format.sampleRate))
    }
    if buffer.format == format {
      try flushConverterLocked()
      yieldLocked(buffer, startTime: startTime)
      return
    }

    // A start time marks a discontinuity, so the resampler must not carry
    // audio from the previous buffer into this one.
    if startTime != nil || converter?.inputFormat != buffer.format {
      try flushConverterLocked()
    }
    if let startTime {
      pendingStartTime = startTime
    }
    if converter == nil {
      guard let newConverter = AVAudioConverter(from: buffer.format, to: format) else {
        throw SPXBridgeError.invalidArgument(
          "cannot convert \(buffer.format) to the speech analyzer format \(format)")
      }
      converter = newConverter
    }
    if let converted = try convertLocked(buffer, endOfStream: false) {
      yieldLocked(converted, startTime: nil)
    }
  }

  /// Requests final results through `throughSeconds`, or through the audio
  /// appended so far. Does not wait: the analyzer finalizes only after it has
  /// read audio past that time, so waiting here could block the thread that
  /// appends the audio. Failures also end the result streams, so they reach
  /// the caller through the `finished` event.
  func requestFinalization(throughSeconds: Double?) {
    let time: CMTime
    if let throughSeconds {
      time = CMTime(seconds: throughSeconds, preferredTimescale: CMTimeScale(format.sampleRate))
    } else {
      // `finalize(through: nil)` waits for the end of the input instead.
      lock.lock()
      time = audioEnd
      lock.unlock()
    }
    let analyzer = self.analyzer
    Task { try? await analyzer.finalize(through: time) }
  }

  func finish() async throws {
    try endInput()
    try await analyzer.finalizeAndFinishThroughEndOfInput()
    await resultTask.value
  }

  func cancel() async {
    closeInput()
    await analyzer.cancelAndFinishNow()
    await resultTask.value
  }

  /// Stops the session without waiting. Used when the Rust handle is dropped.
  func abandon() {
    if closeInput() {
      let analyzer = self.analyzer
      Task { await analyzer.cancelAndFinishNow() }
    }
  }

  /// Ends the input without flushing buffered audio. Returns whether the
  /// input was still open.
  @discardableResult
  private func closeInput() -> Bool {
    lock.lock()
    defer { lock.unlock() }
    let wasOpen = !inputFinished
    inputFinished = true
    converter = nil
    input.finish()
    return wasOpen
  }

  private func endInput() throws {
    lock.lock()
    defer { lock.unlock() }
    guard !inputFinished else { return }
    defer {
      inputFinished = true
      input.finish()
    }
    try flushConverterLocked()
  }

  private func yieldLocked(_ buffer: AVAudioPCMBuffer, startTime: CMTime?) {
    let start = startTime ?? pendingStartTime
    pendingStartTime = nil
    let duration = CMTime(
      value: CMTimeValue(buffer.frameLength), timescale: CMTimeScale(format.sampleRate))
    audioEnd = CMTimeAdd(start ?? audioEnd, duration)
    input.yield(AnalyzerInput(buffer: buffer, bufferStartTime: start))
  }

  private func flushConverterLocked() throws {
    guard let converter else { return }
    defer {
      converter.reset()
      self.converter = nil
    }
    if let tail = try convertLocked(nil, endOfStream: true) {
      yieldLocked(tail, startTime: nil)
    }
  }

  private func convertLocked(_ buffer: AVAudioPCMBuffer?, endOfStream: Bool) throws
    -> AVAudioPCMBuffer?
  {
    guard let converter else { return buffer }
    let inputFrames = Double(buffer?.frameLength ?? 0)
    let ratio = format.sampleRate / converter.inputFormat.sampleRate
    let capacity = AVAudioFrameCount((inputFrames * ratio).rounded(.up)) + 4096
    guard let output = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: capacity) else {
      throw SPXBridgeError.invalidArgument("unable to allocate the converted audio buffer")
    }

    var supplied = buffer == nil
    var conversionError: NSError?
    let status = converter.convert(to: output, error: &conversionError) { _, outStatus in
      if !supplied {
        supplied = true
        outStatus.pointee = .haveData
        return buffer
      }
      outStatus.pointee = endOfStream ? .endOfStream : .noDataNow
      return nil
    }
    if status == .error {
      throw SPXBridgeError.audioLoadFailed(
        "audio conversion failed: \(conversionError?.localizedDescription ?? "unknown error")")
    }
    return output.frameLength > 0 ? output : nil
  }
}

@available(macOS 26.0, *)
private func spxAnalyzerSession(_ token: UnsafeMutableRawPointer?) throws -> SPXAnalyzerSession {
  guard let token else {
    throw SPXBridgeError.invalidArgument("missing speech analyzer session token")
  }
  return spxUnretained(token)
}

@available(macOS 26.0, *)
private func spxAppendToAnalyzerSession(
  _ token: UnsafeMutableRawPointer?,
  sampleRate: Double,
  hasStartTime: Bool,
  startSeconds: Double,
  makeBuffer: () throws -> AVAudioPCMBuffer
) throws {
  let session = try spxAnalyzerSession(token)
  guard sampleRate.isFinite, sampleRate > 0 else {
    throw SPXBridgeError.invalidArgument("sample rate must be a finite, positive number")
  }
  if hasStartTime, !(startSeconds.isFinite && startSeconds >= 0) {
    throw SPXBridgeError.invalidArgument("start time must be a finite, non-negative number")
  }
  try session.append(try makeBuffer(), startSeconds: hasStartTime ? startSeconds : nil)
}
#endif

private func spxAnalyzerSessionStatus(
  _ outErrorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?,
  _ body: () throws -> Void
) -> Int32 {
  do {
    try body()
    return SPX_OK
  } catch let error as SPXBridgeError {
    spxWriteError(error, to: outErrorMessage)
    return error.statusCode
  } catch {
    outErrorMessage?.pointee = spxCString(error.localizedDescription)
    return SPX_UNKNOWN
  }
}

/// Start a `SpeechAnalyzer` that reads audio appended with
/// `sp_speech_analyzer_session_append_*`. Returns an opaque token, or NULL with
/// `outStatus` and `outErrorMessage` set. Release the token with
/// `sp_speech_analyzer_session_release`.
@_cdecl("sp_speech_analyzer_session_start")
public func sp_speech_analyzer_session_start(
  _ analyzerJson: UnsafePointer<CChar>?,
  _ callback: @escaping SPXAnalyzerEventCallback,
  _ userInfo: UnsafeMutableRawPointer?,
  _ ctxRetain: @escaping SPContextRefCallback,
  _ ctxRelease: @escaping SPContextRefCallback,
  _ outStatus: UnsafeMutablePointer<Int32>?,
  _ outErrorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> UnsafeMutableRawPointer? {
  do {
    #if SPEECH_HAS_MACOS26_SDK
    if #available(macOS 26.0, *) {
      let payload = try spxDecodeJSON(analyzerJson, as: SPXSpeechAnalyzerPayload.self)
      let relay = SPXAnalyzerEventRelay(
        callback: callback, userInfo: userInfo, ctxRetain: ctxRetain, ctxRelease: ctxRelease)
      let session = try spxRunAsyncBridgeBlocking { () async throws -> SPXAnalyzerSession in
        try await SPXAnalyzerSession.start(payload: payload, relay: relay)
      }
      return spxRetain(session)
    }
    #endif
    throw SPXBridgeError.recognizerUnavailable(spxSpeechAnalyzerUnavailableMessage())
  } catch let error as SPXBridgeError {
    outStatus?.pointee = error.statusCode
    spxWriteError(error, to: outErrorMessage)
    return nil
  } catch {
    outStatus?.pointee = SPX_UNKNOWN
    outErrorMessage?.pointee = spxCString(error.localizedDescription)
    return nil
  }
}

/// JSON-encoded audio format that the session's analyzer reads. Appended
/// audio in another format is converted to it.
@_cdecl("sp_speech_analyzer_session_audio_format_json")
public func sp_speech_analyzer_session_audio_format_json(
  _ token: UnsafeMutableRawPointer?,
  _ outJson: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>,
  _ outErrorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Int32 {
  spxAnalyzerSessionStatus(outErrorMessage) {
    #if SPEECH_HAS_MACOS26_SDK
    if #available(macOS 26.0, *) {
      let session = try spxAnalyzerSession(token)
      outJson.pointee = spxCString(try spxEncodeJSON(spxAnalyzerAudioFormatPayload(session.format)))
      return
    }
    #endif
    throw SPXBridgeError.recognizerUnavailable(spxSpeechAnalyzerUnavailableMessage())
  }
}

@_cdecl("sp_speech_analyzer_session_append_f32")
public func sp_speech_analyzer_session_append_f32(
  _ token: UnsafeMutableRawPointer?,
  _ samples: UnsafePointer<Float>?,
  _ sampleCount: Int,
  _ sampleRate: Double,
  _ channels: Int32,
  _ interleaved: Bool,
  _ hasStartTime: Bool,
  _ startSeconds: Double,
  _ outErrorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Int32 {
  spxAnalyzerSessionStatus(outErrorMessage) {
    #if SPEECH_HAS_MACOS26_SDK
    if #available(macOS 26.0, *) {
      try spxAppendToAnalyzerSession(
        token, sampleRate: sampleRate, hasStartTime: hasStartTime, startSeconds: startSeconds
      ) {
        guard let samples else {
          throw SPXBridgeError.invalidArgument("missing Float32 samples pointer")
        }
        return try spxMakeFloatBuffer(
          samples: samples, sampleCount: sampleCount, sampleRate: sampleRate,
          channels: Int(channels), interleaved: interleaved)
      }
      return
    }
    #endif
    throw SPXBridgeError.recognizerUnavailable(spxSpeechAnalyzerUnavailableMessage())
  }
}

@_cdecl("sp_speech_analyzer_session_append_i16")
public func sp_speech_analyzer_session_append_i16(
  _ token: UnsafeMutableRawPointer?,
  _ samples: UnsafePointer<Int16>?,
  _ sampleCount: Int,
  _ sampleRate: Double,
  _ channels: Int32,
  _ interleaved: Bool,
  _ hasStartTime: Bool,
  _ startSeconds: Double,
  _ outErrorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Int32 {
  spxAnalyzerSessionStatus(outErrorMessage) {
    #if SPEECH_HAS_MACOS26_SDK
    if #available(macOS 26.0, *) {
      try spxAppendToAnalyzerSession(
        token, sampleRate: sampleRate, hasStartTime: hasStartTime, startSeconds: startSeconds
      ) {
        guard let samples else {
          throw SPXBridgeError.invalidArgument("missing Int16 samples pointer")
        }
        return try spxMakeInt16Buffer(
          samples: samples, sampleCount: sampleCount, sampleRate: sampleRate,
          channels: Int(channels), interleaved: interleaved)
      }
      return
    }
    #endif
    throw SPXBridgeError.recognizerUnavailable(spxSpeechAnalyzerUnavailableMessage())
  }
}

/// Request final results through `throughSeconds`, or through the end of the
/// audio appended so far when `hasThroughTime` is false. Does not block; the
/// final results arrive through the event callback.
@_cdecl("sp_speech_analyzer_session_finalize")
public func sp_speech_analyzer_session_finalize(
  _ token: UnsafeMutableRawPointer?,
  _ hasThroughTime: Bool,
  _ throughSeconds: Double,
  _ outErrorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Int32 {
  spxAnalyzerSessionStatus(outErrorMessage) {
    #if SPEECH_HAS_MACOS26_SDK
    if #available(macOS 26.0, *) {
      let session = try spxAnalyzerSession(token)
      if hasThroughTime, !(throughSeconds.isFinite && throughSeconds >= 0) {
        throw SPXBridgeError.invalidArgument("finalize time must be a finite, non-negative number")
      }
      session.requestFinalization(throughSeconds: hasThroughTime ? throughSeconds : nil)
      return
    }
    #endif
    throw SPXBridgeError.recognizerUnavailable(spxSpeechAnalyzerUnavailableMessage())
  }
}

/// End the input, finalize all results and wait until every result has been
/// delivered. Blocks until done.
@_cdecl("sp_speech_analyzer_session_finish")
public func sp_speech_analyzer_session_finish(
  _ token: UnsafeMutableRawPointer?,
  _ outErrorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Int32 {
  spxAnalyzerSessionStatus(outErrorMessage) {
    #if SPEECH_HAS_MACOS26_SDK
    if #available(macOS 26.0, *) {
      let session = try spxAnalyzerSession(token)
      _ = try spxRunAsyncBridgeBlocking(timeoutSeconds: nil) { () async throws -> Bool in
        try await session.finish()
        return true
      }
      return
    }
    #endif
    throw SPXBridgeError.recognizerUnavailable(spxSpeechAnalyzerUnavailableMessage())
  }
}

/// Stop the analysis now and discard results that are not final. Blocks
/// until the session has stopped.
@_cdecl("sp_speech_analyzer_session_cancel")
public func sp_speech_analyzer_session_cancel(
  _ token: UnsafeMutableRawPointer?,
  _ outErrorMessage: UnsafeMutablePointer<UnsafeMutablePointer<CChar>?>?
) -> Int32 {
  spxAnalyzerSessionStatus(outErrorMessage) {
    #if SPEECH_HAS_MACOS26_SDK
    if #available(macOS 26.0, *) {
      let session = try spxAnalyzerSession(token)
      _ = try spxRunAsyncBridgeBlocking(timeoutSeconds: nil) { () async throws -> Bool in
        await session.cancel()
        return true
      }
      return
    }
    #endif
    throw SPXBridgeError.recognizerUnavailable(spxSpeechAnalyzerUnavailableMessage())
  }
}

/// Stop the session if it is still running and release the token. Does not
/// block. Safe to call with NULL.
@_cdecl("sp_speech_analyzer_session_release")
public func sp_speech_analyzer_session_release(_ token: UnsafeMutableRawPointer?) {
  guard let token else { return }
  #if SPEECH_HAS_MACOS26_SDK
  if #available(macOS 26.0, *) {
    let session: SPXAnalyzerSession = spxUnretained(token)
    session.abandon()
  }
  #endif
  spxRelease(token)
}

@_cdecl("sp_analyzer_event_relay_exercise")
public func sp_analyzer_event_relay_exercise(
  _ callback: @escaping SPXAnalyzerEventCallback,
  _ userInfo: UnsafeMutableRawPointer?,
  _ ctxRetain: @escaping SPContextRefCallback,
  _ ctxRelease: @escaping SPContextRefCallback,
  _ detectionCount: Int,
  _ finish: Bool
) {
  let relay = SPXAnalyzerEventRelay(
    callback: callback, userInfo: userInfo, ctxRetain: ctxRetain, ctxRelease: ctxRelease)
  for index in 0..<max(detectionCount, 0) {
    relay.deliver(
      SPXAnalyzerSessionEventPayload(
        event: "detection", moduleIndex: 0, transcriberResult: nil,
        detectorResult: SPXSpeechDetectorResultPayload(
          range: SPXAnalyzerTimeRangePayload(startSeconds: Double(index), durationSeconds: 1),
          resultsFinalizationTimeSeconds: Double(index + 1),
          speechDetected: true,
          isFinal: true),
        error: nil))
  }
  if finish {
    relay.deliver(.finished(error: nil))
    relay.deliver(
      SPXAnalyzerSessionEventPayload(
        event: "detection", moduleIndex: 0, transcriberResult: nil, detectorResult: nil,
        error: nil))
  }
}
