#if os(iOS)
import AVFoundation
import Foundation

enum CarPlayAudioEngineError: Error {
    case invalidFormat
    case converterCreationFailed
    case startFailed(Error)
}

/// Full-duplex AVFoundation audio manager for CarPlay Live Voice V2.
///
/// - Configures `AVAudioSession` with `.playAndRecord`, `.voiceChat`,
///   `[.allowBluetoothHFP, .allowBluetoothA2DP]` and deactivates with
///   `.notifyOthersOnDeactivation` on `stop()`.
/// - Enables hardware voice processing (AEC) on `inputNode` when supported and resamples
///   microphone capture to 16 kHz mono signed PCM16 LE chunks (~40 ms).
/// - Plays incoming 24 kHz mono signed PCM16 LE chunks via `AVAudioPlayerNode` with a bounded
///   pending buffer gate and instant `cutAssistantPlayback()` for barge-in.
/// - Serializes all engine mutations on `engineQueue` and observes interruptions and route
///   configuration changes.
final class CarPlayAudioEngine: @unchecked Sendable {
    private static let maxPendingBuffers = 120
    private static let maxPendingBytes = 4 * 1024 * 1024
    private static let captureChunkDurationMs = 40

    private let engineQueue = DispatchQueue(label: "com.ferryx.carplay.audio.engine", qos: .userInteractive)
    private let uplinkQueue = DispatchQueue(label: "com.ferryx.carplay.audio.uplink", qos: .userInitiated)
    private let queueKey = DispatchSpecificKey<UInt8>()
    private let queueKeyValue: UInt8 = 1

    private var engine: AVAudioEngine?
    private var playerNode: AVAudioPlayerNode?
    private var playbackFormat: AVAudioFormat?
    private var captureTargetFormat: AVAudioFormat?
    private var sampleRateInHz: Int = 16_000
    private var sampleRateOutHz: Int = 24_000
    private var captureChunkBytes: Int = 1_280

    private var isRunning = false
    private var isInterrupted = false
    private var playbackGeneration: UInt64 = 0
    private var pendingBufferCount = 0
    private var pendingBytes = 0

    private var onCapturedPcm16: (@Sendable (Data) -> Void)?
    private var onInterruption: (@Sendable (Bool) -> Void)?
    private var onRouteRestartFailure: (@Sendable (Error) -> Void)?

    private var interruptionObserver: NSObjectProtocol?
    private var routeChangeObserver: NSObjectProtocol?
    private var configChangeObserver: NSObjectProtocol?

    init() {
        engineQueue.setSpecific(key: queueKey, value: queueKeyValue)
    }

    deinit {
        stop()
    }

    static func requestMicrophonePermission() async -> Bool {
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

    func start(
        sampleRateInHz: Int = 16_000,
        sampleRateOutHz: Int = 24_000,
        onCapturedPcm16: @escaping @Sendable (Data) -> Void,
        onInterruption: (@Sendable (Bool) -> Void)? = nil,
        onRouteRestartFailure: (@Sendable (Error) -> Void)? = nil
    ) throws {
        try runOnEngineQueueSync {
            self.teardownLocked(deactivateSession: false)

            self.sampleRateInHz = sampleRateInHz > 0 ? sampleRateInHz : 16_000
            self.sampleRateOutHz = sampleRateOutHz > 0 ? sampleRateOutHz : 24_000
            let framesPerChunk = max(160, (self.sampleRateInHz * Self.captureChunkDurationMs) / 1000)
            self.captureChunkBytes = framesPerChunk * MemoryLayout<Int16>.size

            self.onCapturedPcm16 = onCapturedPcm16
            self.onInterruption = onInterruption
            self.onRouteRestartFailure = onRouteRestartFailure

            guard let captureFormat = AVAudioFormat(
                commonFormat: .pcmFormatInt16,
                sampleRate: Double(self.sampleRateInHz),
                channels: 1,
                interleaved: true
            ),
            let outFormat = AVAudioFormat(
                commonFormat: .pcmFormatFloat32,
                sampleRate: Double(self.sampleRateOutHz),
                channels: 1,
                interleaved: false
            ) else {
                throw CarPlayAudioEngineError.invalidFormat
            }
            self.captureTargetFormat = captureFormat
            self.playbackFormat = outFormat

            try self.configureAudioSessionLocked()
            try self.buildAndStartEngineLocked()
            self.installObserversLocked()
            self.isRunning = true
            self.isInterrupted = false
        }
    }

    func enqueueAssistantPcm16(_ data: Data) {
        guard data.count >= MemoryLayout<Int16>.size else { return }
        engineQueue.async { [weak self] in
            guard let self,
                  self.isRunning,
                  !self.isInterrupted,
                  let engine = self.engine,
                  engine.isRunning,
                  let playerNode = self.playerNode,
                  let playbackFormat = self.playbackFormat
            else {
                return
            }

            let sampleCount = data.count / MemoryLayout<Int16>.size
            guard sampleCount > 0 else { return }
            let byteCount = sampleCount * MemoryLayout<Int16>.size

            guard self.pendingBufferCount < Self.maxPendingBuffers,
                  self.pendingBytes + byteCount <= Self.maxPendingBytes
            else {
                return
            }

            guard let buffer = AVAudioPCMBuffer(
                pcmFormat: playbackFormat,
                frameCapacity: AVAudioFrameCount(sampleCount)
            ),
            let channelData = buffer.floatChannelData?[0]
            else {
                return
            }

            buffer.frameLength = AVAudioFrameCount(sampleCount)
            data.withUnsafeBytes { raw in
                guard let base = raw.baseAddress else { return }
                let src = base.assumingMemoryBound(to: UInt8.self)
                let scale: Float = 1.0 / 32768.0
                for i in 0..<sampleCount {
                    let lo = UInt16(src[i * 2])
                    let hi = UInt16(src[i * 2 + 1]) << 8
                    let sample = Int16(bitPattern: lo | hi)
                    channelData[i] = Float(sample) * scale
                }
            }

            let generation = self.playbackGeneration
            self.pendingBufferCount += 1
            self.pendingBytes += byteCount

            playerNode.scheduleBuffer(buffer, completionCallbackType: .dataPlayedBack) { [weak self] _ in
                guard let self else { return }
                self.engineQueue.async {
                    guard self.playbackGeneration == generation else { return }
                    self.pendingBufferCount = max(0, self.pendingBufferCount - 1)
                    self.pendingBytes = max(0, self.pendingBytes - byteCount)
                }
            }

            if !playerNode.isPlaying {
                playerNode.play()
            }
        }
    }

    /// Immediately cuts assistant playback on barge-in without interrupting microphone capture.
    func cutAssistantPlayback() {
        engineQueue.async { [weak self] in
            guard let self else { return }
            self.playbackGeneration &+= 1
            self.pendingBufferCount = 0
            self.pendingBytes = 0
            guard let playerNode = self.playerNode else { return }
            playerNode.stop()
            playerNode.reset()
            if self.isRunning, !self.isInterrupted, self.engine?.isRunning == true {
                playerNode.play()
            }
        }
    }

    func stop() {
        runOnEngineQueueSync {
            self.teardownLocked(deactivateSession: true)
        }
    }

    // MARK: - Engine Lifecycle (engineQueue only)

    private func configureAudioSessionLocked() throws {
        let session = AVAudioSession.sharedInstance()
        do {
            try session.setCategory(
                .playAndRecord,
                mode: .voiceChat,
                options: [.allowBluetoothHFP, .allowBluetoothA2DP]
            )
            try? session.setPreferredSampleRate(Double(sampleRateInHz))
            try? session.setPreferredIOBufferDuration(0.02)
            try session.setActive(true, options: [])
        } catch {
            throw CarPlayAudioEngineError.startFailed(error)
        }
    }

    private func buildAndStartEngineLocked() throws {
        guard let captureTargetFormat, let playbackFormat else {
            throw CarPlayAudioEngineError.invalidFormat
        }

        let engine = AVAudioEngine()
        let player = AVAudioPlayerNode()
        engine.attach(player)

        let inputNode = engine.inputNode
        do {
            try inputNode.setVoiceProcessingEnabled(true)
        } catch {
            NSLog("Ferryx CarPlay audio: hardware voice processing unavailable: %@", String(describing: error))
        }

        engine.connect(player, to: engine.mainMixerNode, format: playbackFormat)

        let tapFormat = inputNode.outputFormat(forBus: 0)
        guard tapFormat.sampleRate > 0, tapFormat.channelCount > 0 else {
            throw CarPlayAudioEngineError.invalidFormat
        }
        guard let converter = AVAudioConverter(from: tapFormat, to: captureTargetFormat) else {
            throw CarPlayAudioEngineError.converterCreationFailed
        }

        let targetSampleRate = captureTargetFormat.sampleRate
        let sourceSampleRate = tapFormat.sampleRate
        let chunkBytes = captureChunkBytes
        let uplinkQueue = self.uplinkQueue
        let captureHandler = self.onCapturedPcm16
        var accumulator = Data()
        accumulator.reserveCapacity(chunkBytes * 2)

        inputNode.installTap(onBus: 0, bufferSize: 1024, format: tapFormat) { buffer, _ in
            guard buffer.frameLength > 0 else { return }
            let ratio = targetSampleRate / sourceSampleRate
            let estimatedFrames = AVAudioFrameCount(ceil(Double(buffer.frameLength) * ratio)) + 64
            guard let converted = AVAudioPCMBuffer(
                pcmFormat: captureTargetFormat,
                frameCapacity: max(1, estimatedFrames)
            ) else {
                return
            }

            var conversionError: NSError?
            var providedInput = false
            let status = converter.convert(to: converted, error: &conversionError) { _, outStatus in
                if providedInput {
                    outStatus.pointee = .noDataNow
                    return nil
                }
                providedInput = true
                outStatus.pointee = .haveData
                return buffer
            }

            guard status != .error,
                  conversionError == nil,
                  converted.frameLength > 0,
                  let int16Data = converted.int16ChannelData?[0]
            else {
                return
            }

            let byteCount = Int(converted.frameLength) * MemoryLayout<Int16>.size
            let rawBytes = UnsafeRawPointer(int16Data).assumingMemoryBound(to: UInt8.self)
            accumulator.append(rawBytes, count: byteCount)

            while accumulator.count >= chunkBytes {
                let chunk = Data(accumulator.prefix(chunkBytes))
                accumulator.removeFirst(chunkBytes)
                if let captureHandler {
                    uplinkQueue.async {
                        captureHandler(chunk)
                    }
                }
            }
        }

        engine.prepare()
        do {
            try engine.start()
        } catch {
            inputNode.removeTap(onBus: 0)
            throw CarPlayAudioEngineError.startFailed(error)
        }

        player.play()
        self.engine = engine
        self.playerNode = player
        self.playbackGeneration &+= 1
        self.pendingBufferCount = 0
        self.pendingBytes = 0
    }

    private func installObserversLocked() {
        removeObserversLocked()
        let center = NotificationCenter.default
        let session = AVAudioSession.sharedInstance()

        interruptionObserver = center.addObserver(
            forName: AVAudioSession.interruptionNotification,
            object: session,
            queue: nil
        ) { [weak self] notification in
            let typeRaw = notification.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt
            let optionsRaw = notification.userInfo?[AVAudioSessionInterruptionOptionKey] as? UInt
            self?.handleInterruption(typeRaw: typeRaw, optionsRaw: optionsRaw)
        }

        routeChangeObserver = center.addObserver(
            forName: AVAudioSession.routeChangeNotification,
            object: session,
            queue: nil
        ) { [weak self] notification in
            let reasonRaw = notification.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt
            self?.handleRouteChange(reasonRaw: reasonRaw)
        }

        if let engine {
            configChangeObserver = center.addObserver(
                forName: .AVAudioEngineConfigurationChange,
                object: engine,
                queue: nil
            ) { [weak self] _ in
                self?.handleConfigurationChange()
            }
        }
    }

    private func removeObserversLocked() {
        let center = NotificationCenter.default
        if let interruptionObserver {
            center.removeObserver(interruptionObserver)
            self.interruptionObserver = nil
        }
        if let routeChangeObserver {
            center.removeObserver(routeChangeObserver)
            self.routeChangeObserver = nil
        }
        if let configChangeObserver {
            center.removeObserver(configChangeObserver)
            self.configChangeObserver = nil
        }
    }

    private func handleInterruption(typeRaw: UInt?, optionsRaw: UInt?) {
        guard let typeRaw, let type = AVAudioSession.InterruptionType(rawValue: typeRaw) else { return }
        engineQueue.async { [weak self] in
            guard let self, self.isRunning else { return }
            switch type {
            case .began:
                self.isInterrupted = true
                self.playbackGeneration &+= 1
                self.pendingBufferCount = 0
                self.pendingBytes = 0
                self.playerNode?.stop()
                self.playerNode?.reset()
                self.engine?.pause()
                self.onInterruption?(true)

            case .ended:
                self.isInterrupted = false
                let options = AVAudioSession.InterruptionOptions(rawValue: optionsRaw ?? 0)
                if options.contains(.shouldResume) {
                    self.restartAfterRouteOrInterruptionLocked()
                }
                self.onInterruption?(false)

            @unknown default:
                break
            }
        }
    }

    private func handleRouteChange(reasonRaw: UInt?) {
        guard let reasonRaw, let reason = AVAudioSession.RouteChangeReason(rawValue: reasonRaw) else { return }
        switch reason {
        case .newDeviceAvailable, .oldDeviceUnavailable, .override, .routeConfigurationChange:
            engineQueue.async { [weak self] in
                guard let self, self.isRunning, !self.isInterrupted else { return }
                self.restartAfterRouteOrInterruptionLocked()
            }
        default:
            break
        }
    }

    private func handleConfigurationChange() {
        engineQueue.async { [weak self] in
            guard let self, self.isRunning, !self.isInterrupted else { return }
            self.restartAfterRouteOrInterruptionLocked()
        }
    }

    private func restartAfterRouteOrInterruptionLocked() {
        removeObserversLocked()
        stopEngineOnlyLocked()
        do {
            try configureAudioSessionLocked()
            try buildAndStartEngineLocked()
            installObserversLocked()
        } catch {
            NSLog("Ferryx CarPlay audio: failed to restart after route/interruption: %@", String(describing: error))
            let failureHandler = onRouteRestartFailure
            teardownLocked(deactivateSession: true)
            failureHandler?(error)
        }
    }

    private func stopEngineOnlyLocked() {
        if let configChangeObserver {
            NotificationCenter.default.removeObserver(configChangeObserver)
            self.configChangeObserver = nil
        }
        playbackGeneration &+= 1
        pendingBufferCount = 0
        pendingBytes = 0
        playerNode?.stop()
        playerNode?.reset()
        if let engine {
            engine.inputNode.removeTap(onBus: 0)
            engine.stop()
            engine.reset()
        }
        playerNode = nil
        engine = nil
    }

    private func teardownLocked(deactivateSession: Bool) {
        isRunning = false
        isInterrupted = false
        removeObserversLocked()
        stopEngineOnlyLocked()
        onCapturedPcm16 = nil
        onInterruption = nil
        onRouteRestartFailure = nil
        if deactivateSession {
            try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        }
    }

    private func runOnEngineQueueSync<T>(_ work: () throws -> T) rethrows -> T {
        if DispatchQueue.getSpecific(key: queueKey) == queueKeyValue {
            return try work()
        }
        return try engineQueue.sync(execute: work)
    }
}
#endif
