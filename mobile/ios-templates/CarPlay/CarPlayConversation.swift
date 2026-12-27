import CarPlay
import Foundation

private final class LiveSessionIdGate: @unchecked Sendable {
    private let lock = NSLock()
    private var value: String?

    func get() -> String? {
        lock.lock()
        defer { lock.unlock() }
        return value
    }

    func set(_ sessionId: String?) {
        lock.lock()
        value = sessionId
        lock.unlock()
    }
}

private final class LiveActivityClock: @unchecked Sendable {
    private let lock = NSLock()
    private var lastActivity = Date()

    func touch() {
        lock.lock()
        lastActivity = Date()
        lock.unlock()
    }

    func elapsed() -> TimeInterval {
        lock.lock()
        defer { lock.unlock() }
        return Date().timeIntervalSince(lastActivity)
    }
}

@MainActor
final class CarPlayConversation {
    private enum State: String {
        case speaking
        case listening
        case thinking
        case waiting

        init(liveState: CarPlayLiveState) {
            switch liveState {
            case .speaking: self = .speaking
            case .listening: self = .listening
            case .thinking: self = .thinking
            case .waiting: self = .waiting
            }
        }
    }

    private enum ApprovalLoopOutcome {
        case finished(answeredAny: Bool, skippedAny: Bool)
        case stopSurface
    }

    private static let approvalListenTimeout: TimeInterval = 8
    private static let freeFormListenTimeout: TimeInterval = 12
    private static let wholeSurfaceDeadline: TimeInterval = 600
    private static let maxConsecutiveSilences = 2

    private let interfaceController: CPInterfaceController
    private let voice: CarPlayVoice
    private let transport: CarPlaySupervisorTransport
    private let localeIdentifier: String
    private let strings: CarPlayLocalizedStrings

    private var rootTemplate: CPListTemplate?
    private var voiceTemplate: CPVoiceControlTemplate?
    private var cachedHostLabel: String?
    private var cachedPendingCount: Int = 0
    private var cachedBlockedTitles: [String] = []
    private var running = false
    private var disconnected = false
    private var lastActivityAt = Date()

    private var activeAudioEngine: CarPlayAudioEngine?
    private var activeLiveSessionId: String?
    private var finishLiveStream: (() -> Void)?

    init(
        interfaceController: CPInterfaceController,
        voice: CarPlayVoice,
        transport: CarPlaySupervisorTransport = RustCarPlayTransport()
    ) {
        self.interfaceController = interfaceController
        self.voice = voice
        self.transport = transport
        self.localeIdentifier = voice.localeIdentifier
        self.strings = CarPlayLocalizedStrings.forIdentifier(voice.localeIdentifier)
    }

    func start() {
        installRoot()
        guard !running, !disconnected else { return }
        running = true
        lastActivityAt = Date()
        Task {
            await run()
            running = false
        }
    }

    func stop() {
        disconnected = true
        stopLiveSessionResources()
        voice.stop()
    }

    private func run() async {
        guard await presentVoice() else { return }
        await conversationFlow()
        setState(.waiting)
        stopLiveSessionResources()
        voice.stop()
        await dismissVoice()
    }

    private func conversationFlow() async {
        setState(.thinking)
        let status = await transport.status()
        guard !disconnected else { return }

        cachedHostLabel = status.hostLabel
        cachedPendingCount = status.pendingDecisionCount
        updateRootList()

        if let errorCode = status.errorCode {
            let err = CarPlayBridgeError.from(
                errorCode: errorCode,
                errorMessage: status.errorMessage
            )
            setState(.waiting)
            await speakStatusError(err, signedIn: status.signedIn, mode: status.mode)
            return
        }

        guard status.signedIn, status.mode != .none else {
            setState(.waiting)
            await voice.speak(strings.notSignedIn)
            return
        }

        if status.liveAvailable {
            let micGranted = await CarPlayAudioEngine.requestMicrophonePermission()
            guard !disconnected else { return }
            guard micGranted else {
                setState(.waiting)
                await voice.speak(strings.microphoneDenied)
                return
            }

            let shouldFallBack = await runLiveVoiceSession()
            if !shouldFallBack || disconnected {
                return
            }
        }

        await runTurnBasedFlow()
    }

    // MARK: - Primary Path: Full-Duplex Live Voice V2

    /// Returns `true` only when live voice could not start due to a non-auth/non-network error
    /// and the conversation should seamlessly fall back to turn-based voice.
    private func runLiveVoiceSession() async -> Bool {
        setState(.thinking)

        let audioEngine = CarPlayAudioEngine()
        activeAudioEngine = audioEngine

        let sessionGate = LiveSessionIdGate()
        let activityClock = LiveActivityClock()
        let transport = self.transport

        var streamContinuation: AsyncStream<CarPlayLiveEvent>.Continuation?
        let stream = AsyncStream<CarPlayLiveEvent> { continuation in
            streamContinuation = continuation
        }
        guard let continuation = streamContinuation else {
            stopLiveSessionResources()
            return true
        }
        finishLiveStream = { continuation.finish() }

        do {
            try audioEngine.start(
                sampleRateInHz: CarPlayBridgeCodec.defaultSampleRateInHz,
                sampleRateOutHz: CarPlayBridgeCodec.defaultSampleRateOutHz,
                onCapturedPcm16: { chunk in
                    guard let sessionId = sessionGate.get() else { return }
                    _ = transport.pushLivePcm(sessionId: sessionId, pcm: chunk)
                },
                onInterruption: { [weak self] began in
                    Task { @MainActor [weak self] in
                        guard let self, !self.disconnected else { return }
                        self.setState(began ? .waiting : .listening)
                    }
                },
                onRouteRestartFailure: { _ in
                    continuation.finish()
                }
            )
        } catch {
            NSLog("Ferryx CarPlay: live audio engine start failed: %@", String(describing: error))
            stopLiveSessionResources()
            return true
        }

        let sessionInfo: CarPlayLiveSessionInfo
        do {
            sessionInfo = try await transport.startLive(
                provider: "auto",
                locale: localeIdentifier,
                threadTitle: CarPlayBridgeCodec.defaultThreadTitle,
                includePendingDecisions: true,
                onEvent: { event in
                    activityClock.touch()
                    if case .bargeInAck = event {
                        audioEngine.cutAssistantPlayback()
                    }
                    continuation.yield(event)
                    if case .closed = event {
                        continuation.finish()
                    }
                },
                onPcm: { pcm in
                    activityClock.touch()
                    audioEngine.enqueueAssistantPcm16(pcm)
                }
            )
        } catch let bridgeError as CarPlayBridgeError {
            stopLiveSessionResources()
            switch bridgeError {
            case .notSignedIn, .notPermitted, .machineKeyChanged, .unreachable:
                setState(.waiting)
                await speakBridgeError(bridgeError)
                return false
            default:
                NSLog("Ferryx CarPlay: live voice start refused (%@), falling back", String(describing: bridgeError))
                return true
            }
        } catch {
            NSLog("Ferryx CarPlay: live voice start failed (%@), falling back", String(describing: error))
            stopLiveSessionResources()
            return true
        }

        guard !disconnected else {
            transport.stopLive(sessionId: sessionInfo.sessionId)
            stopLiveSessionResources()
            return false
        }

        activeLiveSessionId = sessionInfo.sessionId
        cachedPendingCount = sessionInfo.pendingDecisionCount
        updateRootList()

        if sessionInfo.sampleRateInHz != CarPlayBridgeCodec.defaultSampleRateInHz
            || sessionInfo.sampleRateOutHz != CarPlayBridgeCodec.defaultSampleRateOutHz
        {
            do {
                try audioEngine.start(
                    sampleRateInHz: sessionInfo.sampleRateInHz,
                    sampleRateOutHz: sessionInfo.sampleRateOutHz,
                    onCapturedPcm16: { chunk in
                        guard let sessionId = sessionGate.get() else { return }
                        _ = transport.pushLivePcm(sessionId: sessionId, pcm: chunk)
                    },
                    onInterruption: { [weak self] began in
                        Task { @MainActor [weak self] in
                            guard let self, !self.disconnected else { return }
                            self.setState(began ? .waiting : .listening)
                        }
                    },
                    onRouteRestartFailure: { _ in
                        continuation.finish()
                    }
                )
            } catch {
                NSLog("Ferryx CarPlay: live audio reconfigure failed: %@", String(describing: error))
                stopLiveSessionResources()
                return true
            }
        }

        sessionGate.set(sessionInfo.sessionId)
        activityClock.touch()
        setState(.listening)

        var timedOut = false
        var terminalBridgeError: CarPlayBridgeError?

        let watchdogTask = Task {
            while !Task.isCancelled {
                let remaining = Self.wholeSurfaceDeadline - activityClock.elapsed()
                if remaining <= 0 {
                    timedOut = true
                    continuation.finish()
                    return
                }
                let sleepSeconds = max(1.0, remaining)
                try? await Task.sleep(nanoseconds: UInt64(sleepSeconds * 1_000_000_000))
            }
        }

        for await event in stream {
            if disconnected { break }
            activityClock.touch()
            lastActivityAt = Date()

            switch event {
            case .ready(_, _, _, _, let pendingCount):
                cachedPendingCount = pendingCount
                updateRootList()
                setState(.listening)

            case .stateChanged(let liveState):
                setState(State(liveState: liveState))

            case .bargeInAck:
                setState(.listening)

            case .decisionResolved:
                cachedPendingCount = max(0, cachedPendingCount - 1)
                updateRootList()

            case .captionDelta, .captionDone, .toolStatus:
                break

            case .error(let code, let message):
                NSLog("Ferryx CarPlay live voice error [%@]: %@", code, message)
                let mapped = CarPlayBridgeError.from(errorCode: code, errorMessage: message)
                switch mapped {
                case .notSignedIn, .notPermitted, .machineKeyChanged, .unreachable:
                    terminalBridgeError = mapped
                    continuation.finish()
                default:
                    break
                }

            case .closed:
                break
            }
        }

        watchdogTask.cancel()
        sessionGate.set(nil)
        stopLiveSessionResources()

        if !disconnected {
            if let terminalBridgeError {
                setState(.waiting)
                await speakBridgeError(terminalBridgeError)
            } else if timedOut {
                setState(.waiting)
                await voice.speak(strings.sessionTimedOut)
            }
        }

        return false
    }

    private func stopLiveSessionResources() {
        let finish = finishLiveStream
        finishLiveStream = nil
        finish?()

        if let sessionId = activeLiveSessionId {
            activeLiveSessionId = nil
            transport.stopLive(sessionId: sessionId)
        }
        if let audioEngine = activeAudioEngine {
            activeAudioEngine = nil
            audioEngine.stop()
        }
    }

    // MARK: - Fallback Path: Pending Decisions + Continuous Free-Form Voice Loop

    private func runTurnBasedFlow() async {
        let mayListen = await voice.prepare()
        guard !disconnected else { return }
        guard mayListen else {
            setState(.waiting)
            await voice.speak(strings.microphoneDenied)
            return
        }

        let initialDecisions: [CarPlayDecision]
        do {
            setState(.thinking)
            let fetched = try await transport.listDecisions()
            initialDecisions = UtteranceGrammar.sortDecisions(fetched)
            cachedPendingCount = initialDecisions.count
            updateCachedBlockedTitles(initialDecisions.map(\.title))
        } catch let bridgeError as CarPlayBridgeError {
            updateRootList()
            setState(.waiting)
            await speakBridgeError(bridgeError)
            return
        } catch {
            updateRootList()
            setState(.waiting)
            await voice.speak(strings.unreachable)
            return
        }

        var answeredAny = false
        var skippedAny = false

        if !initialDecisions.isEmpty {
            let outcome = await runApprovalLoop(initialDecisions: initialDecisions)
            switch outcome {
            case .stopSurface:
                return
            case .finished(let answered, let skipped):
                answeredAny = answered
                skippedAny = skipped
            }
        }

        guard !disconnected else { return }
        await runFreeFormConversationLoop(answeredAny: answeredAny, skippedAny: skippedAny)
    }

    private func runApprovalLoop(initialDecisions: [CarPlayDecision]) async -> ApprovalLoopOutcome {
        var queue = initialDecisions
        var index = 0
        var skippedPromptIds = Set<String>()
        var answeredAny = false
        var refetchedAfterEmpty = false

        while !disconnected {
            if Date().timeIntervalSince(lastActivityAt) >= Self.wholeSurfaceDeadline {
                setState(.waiting)
                await voice.speak(strings.timeIsUpWithOpenRequests)
                return .stopSurface
            }

            if index >= queue.count {
                if !refetchedAfterEmpty {
                    refetchedAfterEmpty = true
                    do {
                        setState(.thinking)
                        let ordered = UtteranceGrammar.sortDecisions(try await transport.listDecisions())
                        cachedPendingCount = ordered.count
                        updateCachedBlockedTitles(ordered.map(\.title))
                        let fresh = ordered.filter { !skippedPromptIds.contains($0.promptId) }
                        if !fresh.isEmpty {
                            queue = fresh
                            index = 0
                            continue
                        }
                    } catch let bridgeError as CarPlayBridgeError {
                        updateRootList()
                        setState(.waiting)
                        await speakBridgeError(bridgeError)
                        return .stopSurface
                    } catch {
                        updateRootList()
                        setState(.waiting)
                        await voice.speak(strings.unreachable)
                        return .stopSurface
                    }
                }
                return .finished(answeredAny: answeredAny, skippedAny: !skippedPromptIds.isEmpty)
            }

            let decision = queue[index]
            let promptSpeech = UtteranceGrammar.formatPromptSpeech(
                title: decision.title,
                question: decision.question,
                command: decision.command,
                locale: localeIdentifier
            )
            setState(.speaking)
            await voice.speak(promptSpeech)

            var finishedCard = false
            while !disconnected && !finishedCard {
                if Date().timeIntervalSince(lastActivityAt) >= Self.wholeSurfaceDeadline {
                    setState(.waiting)
                    await voice.speak(strings.timeIsUpWithOpenRequests)
                    return .stopSurface
                }

                setState(.listening)
                let listenResult = await voice.listen(timeout: Self.approvalListenTimeout)
                if disconnected { return .stopSurface }

                switch listenResult {
                case .unavailable:
                    setState(.waiting)
                    await voice.speak(strings.microphoneDenied)
                    return .stopSurface

                case .silence:
                    skippedPromptIds.insert(decision.promptId)
                    setState(.speaking)
                    await voice.speak(strings.noAnswerHeard)
                    index += 1
                    finishedCard = true

                case .heard(let raw):
                    lastActivityAt = Date()
                    switch UtteranceGrammar.resolve(raw, options: decision.options) {
                    case .control(.repeatPrompt):
                        setState(.speaking)
                        await voice.speak(promptSpeech)

                    case .control(.skip):
                        skippedPromptIds.insert(decision.promptId)
                        setState(.speaking)
                        await voice.speak(strings.skipped)
                        index += 1
                        finishedCard = true

                    case .control(.stop):
                        setState(.waiting)
                        await voice.speak(strings.stopping)
                        return .stopSurface

                    case .option(let optionIndex):
                        guard optionIndex >= 0 && optionIndex < decision.options.count else {
                            setState(.speaking)
                            await voice.speak(strings.notOneOfOptions)
                            continue
                        }
                        setState(.thinking)
                        do {
                            try await transport.answerDecision(
                                sessionRef: decision.sessionRef,
                                promptId: decision.promptId,
                                screenRevision: decision.screenRevision,
                                optionIndex: optionIndex
                            )
                            answeredAny = true
                            cachedPendingCount = max(0, cachedPendingCount - 1)
                            updateRootList()
                            setState(.speaking)
                            await voice.speak(strings.done)
                            index += 1
                            finishedCard = true
                        } catch CarPlayBridgeError.stale {
                            setState(.speaking)
                            await voice.speak(strings.staleQuestion)
                            index += 1
                            finishedCard = true
                        } catch CarPlayBridgeError.invalidOption {
                            setState(.speaking)
                            await voice.speak(strings.notOneOfOptions)
                        } catch let bridgeError as CarPlayBridgeError {
                            updateRootList()
                            setState(.waiting)
                            await speakBridgeError(bridgeError)
                            return .stopSurface
                        } catch {
                            updateRootList()
                            setState(.waiting)
                            await voice.speak(strings.unreachable)
                            return .stopSurface
                        }

                    case .converse(let text):
                        let cleaned = text.trimmingCharacters(in: .whitespacesAndNewlines)
                        guard !cleaned.isEmpty else {
                            skippedPromptIds.insert(decision.promptId)
                            index += 1
                            finishedCard = true
                            continue
                        }
                        setState(.thinking)
                        do {
                            let outcome = try await transport.sendTurn(
                                prompt: cleaned,
                                requestId: UUID().uuidString.lowercased(),
                                threadTitle: CarPlayBridgeCodec.defaultThreadTitle,
                                locale: localeIdentifier,
                                mentions: [decision.sessionRef]
                            )
                            lastActivityAt = Date()
                            setState(.speaking)
                            await voice.speak(CarPlayChat.speech(for: outcome, locale: localeIdentifier))
                        } catch CarPlayBridgeError.standby(let holderLabel) {
                            setState(.speaking)
                            await voice.speak(
                                CarPlayChat.standbySpeech(holderLabel: holderLabel, locale: localeIdentifier)
                            )
                        } catch let bridgeError as CarPlayBridgeError {
                            updateRootList()
                            setState(.waiting)
                            await speakBridgeError(bridgeError)
                            return .stopSurface
                        } catch {
                            updateRootList()
                            setState(.waiting)
                            await voice.speak(strings.unreachable)
                            return .stopSurface
                        }
                    }
                }
            }
        }

        return .stopSurface
    }

    private func runFreeFormConversationLoop(answeredAny: Bool, skippedAny: Bool) async {
        let readyCue: String
        if skippedAny {
            readyCue = strings.openRequestsRemainNowListening
        } else if answeredAny {
            readyCue = strings.allCaughtUpNowListening
        } else {
            readyCue = strings.readyToTalk
        }

        setState(.speaking)
        await voice.speak(readyCue)

        var consecutiveSilences = 0

        while !disconnected {
            if Date().timeIntervalSince(lastActivityAt) >= Self.wholeSurfaceDeadline {
                setState(.waiting)
                await voice.speak(strings.sessionTimedOut)
                return
            }

            setState(.listening)
            let listenResult = await voice.listen(timeout: Self.freeFormListenTimeout)
            if disconnected { return }

            switch listenResult {
            case .unavailable:
                setState(.waiting)
                await voice.speak(strings.microphoneDenied)
                return

            case .silence:
                consecutiveSilences += 1
                if consecutiveSilences >= Self.maxConsecutiveSilences {
                    return
                }

            case .heard(let raw):
                consecutiveSilences = 0
                lastActivityAt = Date()
                if UtteranceGrammar.isStopCommand(raw) {
                    setState(.waiting)
                    await voice.speak(strings.stopping)
                    return
                }

                let cleaned = raw.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !cleaned.isEmpty else { continue }

                setState(.thinking)
                do {
                    let outcome = try await transport.sendTurn(
                        prompt: cleaned,
                        requestId: UUID().uuidString.lowercased(),
                        threadTitle: CarPlayBridgeCodec.defaultThreadTitle,
                        locale: localeIdentifier,
                        mentions: []
                    )
                    lastActivityAt = Date()
                    setState(.speaking)
                    await voice.speak(CarPlayChat.speech(for: outcome, locale: localeIdentifier))
                } catch CarPlayBridgeError.standby(let holderLabel) {
                    setState(.speaking)
                    await voice.speak(
                        CarPlayChat.standbySpeech(holderLabel: holderLabel, locale: localeIdentifier)
                    )
                } catch let bridgeError as CarPlayBridgeError {
                    updateRootList()
                    setState(.waiting)
                    await speakBridgeError(bridgeError)
                    return
                } catch {
                    updateRootList()
                    setState(.waiting)
                    await voice.speak(strings.unreachable)
                    return
                }
            }
        }
    }

    // MARK: - Error Speech

    private func speakStatusError(
        _ error: CarPlayBridgeError,
        signedIn: Bool,
        mode: CarPlayConnectionMode
    ) async {
        switch error {
        case .notSignedIn, .notPermitted, .machineKeyChanged, .unreachable:
            await speakBridgeError(error)
        default:
            if !signedIn || mode == .none {
                await voice.speak(strings.notSignedIn)
            } else {
                await voice.speak(strings.unreachable)
            }
        }
    }

    private func speakBridgeError(_ error: CarPlayBridgeError) async {
        switch error {
        case .notSignedIn:
            await voice.speak(strings.notSignedIn)
        case .notPermitted:
            await voice.speak(strings.notPermitted)
        case .machineKeyChanged:
            await voice.speak(strings.machineKeyChanged)
        case .standby(let holderLabel):
            await voice.speak(CarPlayChat.standbySpeech(holderLabel: holderLabel, locale: localeIdentifier))
        case .stale:
            await voice.speak(strings.staleQuestion)
        case .invalidOption:
            await voice.speak(strings.notOneOfOptions)
        case .unreachable, .bridgeFailure:
            await voice.speak(strings.unreachable)
        }
    }

    // MARK: - CarPlay Templates

    private var states: [CPVoiceControlState] {
        [
            CPVoiceControlState(
                identifier: State.speaking.rawValue,
                titleVariants: strings.speakingTitleVariants,
                image: nil,
                repeats: true
            ),
            CPVoiceControlState(
                identifier: State.listening.rawValue,
                titleVariants: strings.listeningTitleVariants,
                image: nil,
                repeats: true
            ),
            CPVoiceControlState(
                identifier: State.thinking.rawValue,
                titleVariants: strings.thinkingTitleVariants,
                image: nil,
                repeats: true
            ),
            CPVoiceControlState(
                identifier: State.waiting.rawValue,
                titleVariants: strings.waitingTitleVariants,
                image: nil,
                repeats: false
            ),
        ]
    }

    private func buildRootSection() -> CPListSection {
        let subtitle = strings.rootSubtitle(
            hostLabel: cachedHostLabel,
            pendingCount: cachedPendingCount
        )
        let primary = CPListItem(text: strings.talkToSupervisorTitle, detailText: subtitle)
        primary.handler = { [weak self] _, completion in
            Task { @MainActor in self?.start() }
            completion()
        }

        var items: [CPListItem] = [primary]
        for title in cachedBlockedTitles {
            let item = CPListItem(text: title, detailText: nil)
            item.handler = { [weak self] _, completion in
                Task { @MainActor in self?.start() }
                completion()
            }
            items.append(item)
        }
        return CPListSection(items: items)
    }

    private func updateCachedBlockedTitles(_ titles: [String]) {
        cachedBlockedTitles = titles
        updateRootList()
    }

    private func updateRootList() {
        rootTemplate?.updateSections([buildRootSection()])
    }

    private func installRoot() {
        guard rootTemplate == nil else { return }
        let root = CPListTemplate(title: strings.rootTitle, sections: [buildRootSection()])
        rootTemplate = root
        interfaceController.setRootTemplate(root, animated: false) { _, error in
            if let error { NSLog("Ferryx CarPlay: root template rejected: %@", String(describing: error)) }
        }
    }

    private func presentVoice() async -> Bool {
        if voiceTemplate != nil { return true }
        let template = CPVoiceControlTemplate(voiceControlStates: states)
        let presented = await withCheckedContinuation { (continuation: CheckedContinuation<Bool, Never>) in
            interfaceController.presentTemplate(template, animated: true) { presented, error in
                if let error { NSLog("Ferryx CarPlay: voice template rejected: %@", String(describing: error)) }
                continuation.resume(returning: presented)
            }
        }
        if presented { voiceTemplate = template }
        return presented
    }

    private func dismissVoice() async {
        guard voiceTemplate != nil else { return }
        voiceTemplate = nil
        guard !disconnected else { return }
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            interfaceController.dismissTemplate(animated: true) { _, error in
                if let error { NSLog("Ferryx CarPlay: voice template not dismissed: %@", String(describing: error)) }
                continuation.resume()
            }
        }
    }

    private func setState(_ state: State) {
        voiceTemplate?.activateVoiceControlState(withIdentifier: state.rawValue)
    }
}
