import AVFoundation
import Foundation
import Speech

enum CarPlayListenResult: Equatable {
    case heard(String)
    case silence
    case unavailable
}

@MainActor
protocol CarPlayVoice: AnyObject {
    func prepare() async -> Bool
    func speak(_ text: String) async
    func listen(timeout: TimeInterval) async -> CarPlayListenResult
    func stop()
}

@MainActor
final class SystemCarPlayVoice: NSObject, CarPlayVoice, AVSpeechSynthesizerDelegate {
    private let synthesizer = AVSpeechSynthesizer()
    private let recognizer: SFSpeechRecognizer?
    private let activeLocale: Locale
    private var engine: AVAudioEngine?
    private var task: SFSpeechRecognitionTask?
    private var request: SFSpeechAudioBufferRecognitionRequest?
    private var deadlineWorkItem: DispatchWorkItem?
    private var speakContinuation: CheckedContinuation<Void, Never>?
    private var listenContinuation: CheckedContinuation<CarPlayListenResult, Never>?
    private var heard = ""
    private var finished = false

    override init() {
        let fallback = Locale(identifier: "en-US")
        if let current = SFSpeechRecognizer(locale: Locale.current) {
            self.recognizer = current
            self.activeLocale = Locale.current
        } else {
            self.recognizer = SFSpeechRecognizer(locale: fallback)
            self.activeLocale = fallback
        }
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
        } else {
            return await withCheckedContinuation { continuation in
                AVAudioSession.sharedInstance().requestRecordPermission { continuation.resume(returning: $0) }
            }
        }
    }

    func speak(_ text: String) async {
        guard !text.isEmpty else { return }
        if synthesizer.isSpeaking {
            synthesizer.stopSpeaking(at: .immediate)
            resolveSpeech()
        }
        activateSession()
        let utterance = AVSpeechUtterance(string: text)
        utterance.voice = AVSpeechSynthesisVoice(language: activeLocale.identifier)
        await withCheckedContinuation { continuation in
            speakContinuation = continuation
            synthesizer.speak(utterance)
        }
    }

    func listen(timeout: TimeInterval) async -> CarPlayListenResult {
        synthesizer.stopSpeaking(at: .immediate)
        resolveSpeech()

        guard SFSpeechRecognizer.authorizationStatus() == .authorized else {
            return .unavailable
        }
        if #available(iOS 17.0, *) {
            guard AVAudioApplication.shared.recordPermission == .granted else {
                return .unavailable
            }
        } else {
            guard AVAudioSession.sharedInstance().recordPermission == .granted else {
                return .unavailable
            }
        }
        guard let recognizer, recognizer.isAvailable else {
            return .unavailable
        }

        activateSession()
        let engine = AVAudioEngine()
        self.engine = engine
        heard = ""
        finished = false

        let recognitionRequest = SFSpeechAudioBufferRecognitionRequest()
        recognitionRequest.shouldReportPartialResults = true
        if recognizer.supportsOnDeviceRecognition {
            recognitionRequest.requiresOnDeviceRecognition = true
        }
        self.request = recognitionRequest

        let input = engine.inputNode
        let format = input.outputFormat(forBus: 0)
        input.installTap(onBus: 0, bufferSize: 1024, format: format) { buffer, _ in
            recognitionRequest.append(buffer)
        }
        engine.prepare()
        do {
            try engine.start()
        } catch {
            teardown()
            return .unavailable
        }

        task = recognizer.recognitionTask(with: recognitionRequest) { [weak self] result, error in
            let text = result?.bestTranscription.formattedString
            let isFinal = result?.isFinal ?? false
            let hasError = error != nil
            Task { @MainActor [weak self] in
                guard let self else { return }
                if let text {
                    self.heard = text
                    if isFinal {
                        self.finishListening(unavailableOnEmpty: false)
                    }
                }
                if hasError {
                    let unavailable = !(self.recognizer?.isAvailable ?? false)
                    self.finishListening(unavailableOnEmpty: unavailable)
                }
            }
        }

        let deadline = DispatchWorkItem { [weak self] in
            Task { @MainActor [weak self] in
                self?.finishListening(unavailableOnEmpty: false)
            }
        }
        deadlineWorkItem = deadline
        DispatchQueue.main.asyncAfter(deadline: .now() + timeout, execute: deadline)

        return await withCheckedContinuation { continuation in
            listenContinuation = continuation
        }
    }

    func stop() {
        synthesizer.stopSpeaking(at: .immediate)
        finishListening(unavailableOnEmpty: false)
        resolveSpeech()
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
    }

    private func activateSession() {
        let session = AVAudioSession.sharedInstance()
        try? session.setCategory(.playAndRecord, mode: .voiceChat, options: [.allowBluetoothHFP, .duckOthers])
        try? session.setActive(true, options: [])
    }

    private func finishListening(unavailableOnEmpty: Bool) {
        guard !finished else { return }
        finished = true
        let text = heard.trimmingCharacters(in: .whitespacesAndNewlines)
        teardown()
        let result: CarPlayListenResult
        if !text.isEmpty {
            result = .heard(text)
        } else if unavailableOnEmpty {
            result = .unavailable
        } else {
            result = .silence
        }
        listenContinuation?.resume(returning: result)
        listenContinuation = nil
    }

    private func teardown() {
        deadlineWorkItem?.cancel()
        deadlineWorkItem = nil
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

    nonisolated func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didFinish utterance: AVSpeechUtterance) {
        Task { @MainActor [weak self] in self?.resolveSpeech() }
    }

    nonisolated func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didCancel utterance: AVSpeechUtterance) {
        Task { @MainActor [weak self] in self?.resolveSpeech() }
    }
}
