import ExpoModulesCore
import NaturalLanguage
import SwiftUI
import Translation

struct Translated: Record {
  @Field var segments: [String] = []
  /// The language it was written in.
  @Field var from = ""
}

/// The translator of the system. It works on the phone; the system itself asks before it loads a language.
@MainActor
enum Translator {
  nonisolated static var exists: Bool {
    if #available(iOS 18.0, *) { return true }
    return false
  }

  /// `from` counts when the text does not say its language clearly.
  static func translate(_ segments: [String], from: String, to: String, over controller: UIViewController?) async throws -> Translated {
    guard #available(iOS 18.0, *), let controller else { throw TranslationFailed("UNAVAILABLE") }
    let source = language(of: segments.joined(separator: " ")) ?? from
    // Nothing to do, which the caller sees from the language.
    if source.prefix(2) == to.prefix(2) { return Translated(segments: segments, from: to) }
    let pair = (Locale.Language(identifier: source), Locale.Language(identifier: to))
    guard await LanguageAvailability().status(from: pair.0, to: pair.1) != .unsupported else { throw TranslationFailed("UNAVAILABLE") }
    let answer = try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<[String], Error>) in
      let work = TranslationWork(configuration: .init(source: pair.0, target: pair.1), segments: segments, continuation: continuation)
      let host = UIHostingController(rootView: work)
      host.view.frame = CGRect(x: 0, y: 0, width: 1, height: 1)
      host.view.backgroundColor = .clear
      host.view.isUserInteractionEnabled = false
      host.view.accessibilityElementsHidden = true
      work.finished.action = {
        host.willMove(toParent: nil)
        host.view.removeFromSuperview()
        host.removeFromParent()
      }
      controller.addChild(host)
      controller.view.addSubview(host.view)
      host.didMove(toParent: controller)
    }
    return Translated(segments: answer, from: source)
  }

  private static func language(of text: String) -> String? {
    let recognizer = NLLanguageRecognizer()
    recognizer.processString(String(text.prefix(2000)))
    guard let (language, confidence) = recognizer.languageHypotheses(withMaximum: 1).first, confidence >= 0.5 else { return nil }
    return language.rawValue
  }
}

extension Translated {
  init(segments: [String], from: String) {
    self.init()
    self.segments = segments
    self.from = from
  }
}

/// The system gives a translation session only to a SwiftUI view on screen.
@available(iOS 18.0, *)
private struct TranslationWork: View {
  final class Finished {
    var action: () -> Void = {}
  }

  let configuration: TranslationSession.Configuration
  let segments: [String]
  let continuation: CheckedContinuation<[String], Error>
  let finished = Finished()

  var body: some View {
    Color.clear.translationTask(configuration) { session in
      do {
        let requests = segments.enumerated().map { TranslationSession.Request(sourceText: $1, clientIdentifier: String($0)) }
        var answers = segments
        for response in try await session.translations(from: requests) {
          if let index = response.clientIdentifier.flatMap(Int.init) { answers[index] = response.targetText }
        }
        end(.success(answers))
      } catch is CancellationError {
        end(.failure(TranslationFailed("CANCELLED")))
      } catch {
        end(.failure(TranslationFailed("FAILED")))
      }
    }
  }

  @MainActor
  private func end(_ result: Result<[String], Error>) {
    continuation.resume(with: result)
    finished.action()
  }
}

final class TranslationFailed: GenericException<String> {
  override var code: String { "TRANSLATION_\(param)" }
  override var reason: String { "the system did not translate the message" }
}
