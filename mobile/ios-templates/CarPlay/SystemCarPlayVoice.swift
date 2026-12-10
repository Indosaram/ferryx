import AVFoundation
import Foundation
import Speech

/// Speaking and listening for the car surface, behind one seam so the conversation can be tested
/// without audio hardware.
@MainActor
protocol CarPlayVoice: AnyObject {
    /// Asks for microphone and speech permission. False means the car surface can only read.
    func prepare() async -> Bool
    /// Reads `text` and returns when it has finished.
    func speak(_ text: String) async
    /// Records one utterance and returns what was heard, or nil when nothing was.
    func listen(timeout: TimeInterval) async -> String?
    /// Cancels speech and recording and releases the audio session.
    func stop()
}

/// `AVSpeechSynthesizer` out, `SFSpeechRecognizer` + `AVAudioEngine` in.
///
/// Car audio is a duplex route: the session must be `playAndRecord` with `allowBluetoothHFP`, or
/// the recognizer gets silence while the car's own audio keeps the route busy.
@MainActor
final class SystemCarPlayVoice: NSObject, CarPlayVoice, AVSpeechSynthesizerDelegate {
    private let synthesizer = AVSpeechSynthesizer()
    private let recognizer = SFSpeechRecognizer(locale: Locale(identifier: "en-US"))
    private var engine: AVAudioEngine?
    private var task: SFSpeechRecognitionTask?
    private var request: SFSpeechAudioBufferRecognitionRequest?
    private var speakContinuation: CheckedContinuation<Void, Never>?
    private var listenContinuation: CheckedContinuation<String?, Never>?
    private var heard = ""
    private var finished = false

    override init() {
        super.init()
        synthesizer.delegate = self
    }

    func prepare() async -> Bool {
        let speech = await withCheckedContinuation { continuation in
            SFSpeechRecognizer.requestAuthorization { continuation.resume(returning: $0 == .authorized) }
        }
        guard speech else { return false }
        if #available(iOS 17.0, *) {
            return await withCheckedContinuation { continuation in
                AVAudioApplication.requestRecordPermission { continuation.resume(returning: $0) }
            }
        }
        return await withCheckedContinuation { continuation in
            AVAudioSession.sharedInstance().requestRecordPermission { continuation.resume(returning: $0) }
        }
    }

    func speak(_ text: String) async {
        guard !text.isEmpty else { return }
        activateSession()
        let utterance = AVSpeechUtterance(string: text)
        utterance.voice = AVSpeechSynthesisVoice(language: Locale.current.identifier)
        await withCheckedContinuation { continuation in
            speakContinuation = continuation
            synthesizer.speak(utterance)
        }
    }

    func listen(timeout: TimeInterval) async -> String? {
        guard let recognizer, recognizer.isAvailable else { return nil }
        activateSession()
        let engine = AVAudioEngine()
        self.engine = engine
        heard = ""
        finished = false

        let request = SFSpeechAudioBufferRecognitionRequest()
        request.shouldReportPartialResults = true
        // On-device recognition keeps a spoken question in the car; it is only required when the
        // recognizer actually supports it, or the request fails outright on some locales.
        if recognizer.supportsOnDeviceRecognition { request.requiresOnDeviceRecognition = true }
        self.request = request

        let input = engine.inputNode
        let format = input.outputFormat(forBus: 0)
        input.installTap(onBus: 0, bufferSize: 1024, format: format) { buffer, _ in
            request.append(buffer)
        }
        engine.prepare()
        do {
            try engine.start()
        } catch {
            teardown()
            return nil
        }

        task = recognizer.recognitionTask(with: request) { [weak self] result, error in
            guard let self else { return }
            if let result {
                self.heard = result.bestTranscription.formattedString
                if result.isFinal { self.finishListening() }
            }
            if error != nil { self.finishListening() }
        }

        let deadline = DispatchWorkItem { [weak self] in self?.finishListening() }
        DispatchQueue.main.asyncAfter(deadline: .now() + timeout, execute: deadline)

        return await withCheckedContinuation { continuation in
            listenContinuation = continuation
        }
    }

    func stop() {
        synthesizer.stopSpeaking(at: .immediate)
        finishListening()
        resolveSpeech()
        // CarPlay voice apps may hold the audio session only while voice is in use; deactivating
        // hands the route back to whatever the car was playing.
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }

    private func activateSession() {
        let session = AVAudioSession.sharedInstance()
        try? session.setCategory(.playAndRecord, mode: .voiceChat, options: [.allowBluetoothHFP, .duckOthers])
        try? session.setActive(true, options: [])
    }

    private func finishListening() {
        guard !finished else { return }
        finished = true
        let text = heard.trimmingCharacters(in: .whitespacesAndNewlines)
        teardown()
        listenContinuation?.resume(returning: text.isEmpty ? nil : text)
        listenContinuation = nil
    }

    private func teardown() {
        if let engine {
            engine.inputNode.removeTap(onBus: 0)
            engine.stop()
        }
        engine = nil
        task?.cancel()
        task = nil
        request?.endAudio()
        request = nil
    }

    private func resolveSpeech() {
        speakContinuation?.resume()
        speakContinuation = nil
    }

    // The synthesizer calls these off the actor; hop back before touching the continuation.
    nonisolated func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didFinish utterance: AVSpeechUtterance) {
        Task { @MainActor [weak self] in self?.resolveSpeech() }
    }

    nonisolated func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didCancel utterance: AVSpeechUtterance) {
        Task { @MainActor [weak self] in self?.resolveSpeech() }
    }
}
