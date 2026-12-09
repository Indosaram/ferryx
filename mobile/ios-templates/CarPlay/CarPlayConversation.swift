import CarPlay
import Foundation

/// The car surface: a spoken conversation with the supervisor, and nothing else.
///
/// A driver cannot read a card and cannot tap one, so this surface has no decision queue and no
/// options to choose; its only list is the one-row root CarPlay requires, which starts the
/// conversation again. It listens, hands the words to the supervisor, and reads the reply back.
/// Everything else the phone app can do stays on the phone.
///
/// Three rules hold for the same reason:
/// - silence is never a message: a listen that hears nothing loops back instead of sending "";
/// - a turn that fails is spoken, never silent, so a driver is never left waiting on a screen
///   they cannot see;
/// - the surface ends itself on a stop word or after the idle deadline, because a car screen that
///   sits listening forever keeps the audio route and the microphone open.
///
/// Every CarPlay template API is main-actor isolated, so the whole state machine lives there: the
/// loop suspends on speech, network, and recognition instead of blocking the main thread.
@MainActor
final class CarPlayConversation {
    private enum State: String {
        case listening
        case thinking
        case speaking
        case waiting
    }

    /// How long one listen may take before it counts as silence.
    private static let listenTimeout: TimeInterval = 8
    /// How long the surface may stay open without a turn before it ends. Ten minutes: a parked
    /// driver may think for a while, but an idle car screen should not hold the route.
    private static let idleDeadline: TimeInterval = 600

    private let interfaceController: CPInterfaceController
    private let voice: CarPlayVoice
    private let client: CarPlayPanelClient?

    /// CarPlay requires a root template at connect, and `CPVoiceControlTemplate` can only be
    /// presented modally, so the root is a one-row list that also restarts a finished conversation.
    private var rootTemplate: CPListTemplate?
    private var voiceTemplate: CPVoiceControlTemplate?
    private var running = false
    private var disconnected = false
    private var lastTurnAt = Date()

    init(
        interfaceController: CPInterfaceController,
        voice: CarPlayVoice,
        client: CarPlayPanelClient? = CarPlayCredentials.load().map { HTTPCarPlayPanelClient(credentials: $0) }
    ) {
        self.interfaceController = interfaceController
        self.voice = voice
        self.client = client
    }

    // MARK: - Lifetime

    func start() {
        installRoot()
        guard !running, !disconnected else { return }
        running = true
        lastTurnAt = Date()
        Task {
            await run()
            running = false
        }
    }

    /// The car went away: end the loop and release the microphone and the audio route.
    func stop() {
        disconnected = true
        voice.stop()
    }

    // MARK: - Loop

    private func run() async {
        // Voice is the primary modality, so every outcome, including the ones that end the
        // conversation at once, is spoken over the voice control screen.
        guard await presentVoice() else { return }
        await converse()
        setState(.waiting)
        // Only hold the audio session while voice is in use.
        voice.stop()
        await dismissVoice()
    }

    private func converse() async {
        guard let client else {
            setState(.speaking)
            await voice.speak("Sign in to Ferryx on your phone to use this screen.")
            return
        }

        let mayListen = await voice.prepare()
        guard mayListen else {
            setState(.speaking)
            await voice.speak("Microphone access is off. Turn it on in Settings to talk to Ferryx.")
            return
        }

        while !disconnected, Date().timeIntervalSince(lastTurnAt) < Self.idleDeadline {
            setState(.listening)
            guard let heard = await voice.listen(timeout: Self.listenTimeout) else {
                // Silence is not a message. Keep listening until the deadline.
                continue
            }

            let text = heard.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !text.isEmpty else { continue }
            if Self.isStopWord(text) { return }

            setState(.thinking)
            do {
                let reply = try await client.converse(text: text)
                lastTurnAt = Date()
                setState(.speaking)
                await voice.speak(reply.isEmpty ? "The supervisor had nothing to say." : reply)
            } catch CarPlayPanelError.notPermitted {
                setState(.speaking)
                await voice.speak("This phone can no longer act on Ferryx. Open the app to sign in again.")
                return
            } catch {
                // A failed turn is spoken so the driver knows to try again, and the surface stays
                // open: the host being briefly unreachable is not a reason to end the drive.
                setState(.speaking)
                await voice.speak("Ferryx is not reachable right now.")
                lastTurnAt = Date()
            }
        }
    }

    /// Words that end the surface instead of being sent. Matched on the whole utterance so an
    /// ordinary sentence that happens to contain "stop" still reaches the supervisor.
    private static func isStopWord(_ text: String) -> Bool {
        let normalized = text.lowercased()
            .components(separatedBy: CharacterSet.alphanumerics.union(.whitespaces).inverted)
            .joined()
            .trimmingCharacters(in: .whitespacesAndNewlines)
        return ["stop", "goodbye", "bye", "exit", "quit", "that's all", "thats all"].contains(normalized)
    }

    // MARK: - Templates

    private var states: [CPVoiceControlState] {
        [
            CPVoiceControlState(identifier: State.listening.rawValue, titleVariants: ["Listening", "Go ahead"], image: nil, repeats: true),
            CPVoiceControlState(identifier: State.thinking.rawValue, titleVariants: ["Working on it"], image: nil, repeats: true),
            CPVoiceControlState(identifier: State.speaking.rawValue, titleVariants: ["Reading the reply"], image: nil, repeats: true),
            CPVoiceControlState(identifier: State.waiting.rawValue, titleVariants: ["Nothing to say"], image: nil, repeats: false),
        ]
    }

    private func installRoot() {
        guard rootTemplate == nil else { return }
        let talk = CPListItem(text: "Talk to the supervisor", detailText: nil)
        talk.handler = { [weak self] _, completion in
            Task { @MainActor in self?.start() }
            completion()
        }
        let root = CPListTemplate(title: "Ferryx", sections: [CPListSection(items: [talk])])
        rootTemplate = root
        interfaceController.setRootTemplate(root, animated: false) { _, error in
            if let error { NSLog("Ferryx CarPlay: root template rejected: %@", String(describing: error)) }
        }
    }

    /// Presents the voice control screen and reports whether CarPlay accepted it. State changes
    /// sent before the presentation completes are dropped by the system, so callers activate a
    /// state only after this returns true.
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
        // A disconnected interface controller never completes the dismissal.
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
