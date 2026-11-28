import CarPlay
import Foundation

/// The car surface: a spoken conversation with the supervisor, and nothing else.
///
/// A driver cannot read a card and cannot tap one, so this surface has no list, no decision
/// queue, and no options to choose. It listens, hands the words to the supervisor, and reads the
/// reply back. Everything else the phone app can do stays on the phone.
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

    private var voiceTemplate: CPVoiceControlTemplate?
    private var running = false
    private var stopped = false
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
        guard !running else { return }
        running = true
        lastTurnAt = Date()
        Task { await run() }
    }

    func stop() {
        stopped = true
        voice.stop()
    }

    // MARK: - Loop

    private func run() async {
        guard let client else {
            await setState(.waiting)
            await voice.speak("Sign in to Ferryx on your phone to use this screen.")
            return
        }

        let mayListen = await voice.prepare()
        guard mayListen else {
            await setState(.waiting)
            await voice.speak("Microphone access is off. Turn it on in Settings to talk to Ferryx.")
            return
        }

        await presentVoice()
        defer { Task { await dismissVoice() } }

        while !stopped, Date().timeIntervalSince(lastTurnAt) < Self.idleDeadline {
            await setState(.listening)
            guard let heard = await voice.listen(timeout: Self.listenTimeout) else {
                // Silence is not a message. Keep listening until the deadline.
                continue
            }

            let text = heard.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !text.isEmpty else { continue }
            if Self.isStopWord(text) {
                stopped = true
                break
            }

            await setState(.thinking)
            do {
                let reply = try await client.converse(text: text)
                lastTurnAt = Date()
                await setState(.speaking)
                await voice.speak(reply.isEmpty ? "The supervisor had nothing to say." : reply)
            } catch CarPlayPanelError.notPermitted {
                await setState(.waiting)
                await voice.speak("This phone can no longer act on Ferryx. Open the app to sign in again.")
                return
            } catch {
                // A failed turn is spoken so the driver knows to try again, and the surface stays
                // open: the host being briefly unreachable is not a reason to end the drive.
                await setState(.waiting)
                await voice.speak("Ferryx is not reachable right now.")
                lastTurnAt = Date()
            }
        }

        await setState(.waiting)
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

    private func presentVoice() async {
        guard voiceTemplate == nil else { return }
        let template = CPVoiceControlTemplate(voiceControlStates: states)
        voiceTemplate = template
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            interfaceController.setRootTemplate(template, animated: false) { _, _ in continuation.resume() }
        }
        // Activation before the template is presented is dropped by the system; it must follow
        // the presentation completion.
        await setState(.listening)
    }

    private func dismissVoice() async {
        guard voiceTemplate != nil else { return }
        voiceTemplate = nil
    }

    private func setState(_ state: State) async {
        voiceTemplate?.activateVoiceControlState(withIdentifier: state.rawValue)
    }
}
