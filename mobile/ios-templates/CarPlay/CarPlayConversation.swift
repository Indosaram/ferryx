import CarPlay
import Foundation

@MainActor
final class CarPlayConversation {
    private enum State: String {
        case speaking
        case listening
        case thinking
        case waiting
    }

    private static let listenTimeout: TimeInterval = 8
    private static let wholeSurfaceDeadline: TimeInterval = 600

    private let interfaceController: CPInterfaceController
    private let voice: CarPlayVoice
    private let clientProvider: () -> CarPlayPanelClient?

    private var rootTemplate: CPListTemplate?
    private var voiceTemplate: CPVoiceControlTemplate?
    private var cachedBlockedTitles: [String] = []
    private var running = false
    private var disconnected = false
    private var startedAt = Date()

    init(
        interfaceController: CPInterfaceController,
        voice: CarPlayVoice,
        client: CarPlayPanelClient? = nil
    ) {
        self.interfaceController = interfaceController
        self.voice = voice
        if let client {
            self.clientProvider = { client }
        } else {
            self.clientProvider = {
                CarPlayCredentials.load().map { HTTPCarPlayPanelClient(credentials: $0) }
            }
        }
    }

    func start() {
        installRoot()
        guard !running, !disconnected else { return }
        running = true
        startedAt = Date()
        Task {
            await run()
            running = false
        }
    }

    func stop() {
        disconnected = true
        voice.stop()
    }

    private func run() async {
        guard await presentVoice() else { return }
        await approvalLoop()
        setState(.waiting)
        voice.stop()
        await dismissVoice()
    }

    private func approvalLoop() async {
        guard let client = clientProvider() else {
            setState(.waiting)
            await voice.speak("Sign in to Ferryx on your phone to use this screen.")
            return
        }

        let initialDecisions: [CarPlayDecision]
        do {
            setState(.thinking)
            let snapshot = try await client.fetchPanel()
            initialDecisions = UtteranceGrammar.sortDecisions(snapshot.decisions)
            updateCachedBlockedTitles(initialDecisions.map(\.title))
        } catch CarPlayPanelError.notPermitted {
            setState(.waiting)
            await voice.speak("This phone can no longer act on Ferryx. Open the app to sign in again.")
            return
        } catch {
            updateRootList()
            setState(.waiting)
            await voice.speak("Ferryx is not reachable right now.")
            return
        }

        guard !initialDecisions.isEmpty else {
            setState(.waiting)
            await voice.speak("Nothing needs you right now.")
            return
        }

        let mayListen = await voice.prepare()
        guard mayListen else {
            setState(.waiting)
            await voice.speak("Microphone access is off. Turn it on in Settings to answer from the car.")
            return
        }

        var queue = initialDecisions
        var index = 0
        var skippedPromptIds = Set<String>()
        var answeredAny = false
        var refetchedAfterEmpty = false

        while !disconnected {
            if Date().timeIntervalSince(startedAt) >= Self.wholeSurfaceDeadline {
                setState(.waiting)
                await voice.speak("Time is up. Open requests are still on your phone.")
                return
            }

            if index >= queue.count {
                if !refetchedAfterEmpty {
                    refetchedAfterEmpty = true
                    do {
                        setState(.thinking)
                        let snapshot = try await client.fetchPanel()
                        let ordered = UtteranceGrammar.sortDecisions(snapshot.decisions)
                        updateCachedBlockedTitles(ordered.map(\.title))
                        let fresh = ordered.filter { !skippedPromptIds.contains($0.promptId) }
                        if !fresh.isEmpty {
                            queue = fresh
                            index = 0
                            continue
                        }
                    } catch CarPlayPanelError.notPermitted {
                        setState(.waiting)
                        await voice.speak("This phone can no longer act on Ferryx. Open the app to sign in again.")
                        return
                    } catch {
                        updateRootList()
                        setState(.waiting)
                        await voice.speak("Ferryx is not reachable right now.")
                        return
                    }
                }
                setState(.waiting)
                if skippedPromptIds.isEmpty {
                    await voice.speak(answeredAny ? "All caught up." : "Nothing needs you right now.")
                } else {
                    await voice.speak("Open requests are still on your phone.")
                }
                return
            }

            let decision = queue[index]
            let promptSpeech = UtteranceGrammar.formatPromptSpeech(
                title: decision.title,
                question: decision.question,
                command: decision.command
            )
            setState(.speaking)
            await voice.speak(promptSpeech)

            var finishedCard = false
            while !disconnected && !finishedCard {
                if Date().timeIntervalSince(startedAt) >= Self.wholeSurfaceDeadline {
                    setState(.waiting)
                    await voice.speak("Time is up. Open requests are still on your phone.")
                    return
                }

                setState(.listening)
                let listenResult = await voice.listen(timeout: Self.listenTimeout)
                if disconnected { return }
                switch listenResult {
                case .unavailable:
                    setState(.waiting)
                    await voice.speak("Microphone access is off. Turn it on in Settings to answer from the car.")
                    return

                case .silence:
                    skippedPromptIds.insert(decision.promptId)
                    setState(.speaking)
                    await voice.speak("No answer heard. Leaving that open on your phone.")
                    index += 1
                    finishedCard = true

                case .heard(let raw):
                    switch UtteranceGrammar.resolve(raw, options: decision.options) {
                    case .control(.repeatPrompt):
                        setState(.speaking)
                        await voice.speak(promptSpeech)

                    case .control(.skip):
                        skippedPromptIds.insert(decision.promptId)
                        setState(.speaking)
                        await voice.speak("Skipped.")
                        index += 1
                        finishedCard = true

                    case .control(.stop):
                        setState(.waiting)
                        await voice.speak("Okay, stopping.")
                        return

                    case .option(let optionIndex):
                        guard optionIndex >= 0 && optionIndex < decision.options.count else {
                            setState(.speaking)
                            await voice.speak("That is not one of the options.")
                            setState(.listening)
                            continue
                        }
                        setState(.thinking)
                        do {
                            try await client.answer(
                                sessionRef: decision.sessionRef,
                                promptId: decision.promptId,
                                screenRevision: decision.screenRevision,
                                optionIndex: optionIndex
                            )
                            answeredAny = true
                            setState(.speaking)
                            await voice.speak("Done.")
                            index += 1
                            finishedCard = true
                        } catch CarPlayPanelError.stale {
                            setState(.speaking)
                            await voice.speak("That question already changed.")
                            index += 1
                            finishedCard = true
                        } catch CarPlayPanelError.notPermitted {
                            setState(.waiting)
                            await voice.speak("This phone can no longer act on Ferryx. Open the app to sign in again.")
                            return
                        } catch CarPlayPanelError.badReply(let code) where code == 400 || code == 422 {
                            setState(.speaking)
                            await voice.speak("That is not one of the options.")
                            setState(.listening)
                        } catch {
                            updateRootList()
                            setState(.waiting)
                            await voice.speak("Ferryx is not reachable right now.")
                            return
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
                            let outcome = try await client.converse(
                                text: cleaned,
                                mentions: [decision.sessionRef]
                            )
                            setState(.speaking)
                            await voice.speak(CarPlayChat.speech(for: outcome))
                        } catch CarPlayPanelError.notPermitted {
                            setState(.waiting)
                            await voice.speak("This phone can no longer act on Ferryx. Open the app to sign in again.")
                            return
                        } catch CarPlayPanelError.standby(let holderLabel) {
                            setState(.speaking)
                            await voice.speak(CarPlayChat.standbySpeech(holderLabel: holderLabel))
                        } catch {
                            updateRootList()
                            setState(.waiting)
                            await voice.speak("Ferryx is not reachable right now.")
                            return
                        }
                    }
                }
            }
        }
    }

    private var states: [CPVoiceControlState] {
        [
            CPVoiceControlState(identifier: State.speaking.rawValue, titleVariants: ["Reading the request"], image: nil, repeats: true),
            CPVoiceControlState(identifier: State.listening.rawValue, titleVariants: ["Listening", "Go ahead"], image: nil, repeats: true),
            CPVoiceControlState(identifier: State.thinking.rawValue, titleVariants: ["Working on it"], image: nil, repeats: true),
            CPVoiceControlState(identifier: State.waiting.rawValue, titleVariants: ["Nothing needs you"], image: nil, repeats: false),
        ]
    }

    private func buildRootSection() -> CPListSection {
        let titles = cachedBlockedTitles.isEmpty ? ["Nothing needs you"] : cachedBlockedTitles
        let items = titles.map { title -> CPListItem in
            let item = CPListItem(text: title, detailText: nil)
            item.handler = { [weak self] _, completion in
                Task { @MainActor in self?.start() }
                completion()
            }
            return item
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
        let root = CPListTemplate(title: "Ferryx", sections: [buildRootSection()])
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
