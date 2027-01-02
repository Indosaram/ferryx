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
    let pair = (Locale.Language(identifier: source), Locale.Language(identifier: to))
    // Nothing to do, which the caller sees from the language. Chinese has two scripts, which are translated.
    if written(pair.0) == written(pair.1) { return Translated(segments: segments, from: to) }
    guard await LanguageAvailability().status(from: pair.0, to: pair.1) != .unsupported else { throw TranslationFailed("UNAVAILABLE") }
    let answer = try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<[String], Error>) in
      let end = TranslationEnd(continuation)
      let work = TranslationWork(configuration: .init(source: pair.0, target: pair.1), segments: segments, end: end)
      let host = UIHostingController(rootView: work)
      host.view.frame = CGRect(x: 0, y: 0, width: 1, height: 1)
      host.view.backgroundColor = .clear
      host.view.isUserInteractionEnabled = false
      host.view.accessibilityElementsHidden = true
      end.cleanUp = {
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

  private static func written(_ language: Locale.Language) -> String {
    let full = Locale.Language(identifier: language.maximalIdentifier)
    return "\(full.languageCode?.identifier ?? "")-\(full.script?.identifier ?? "")"
  }

  private static func language(of text: String) -> String? {
    let recognizer = NLLanguageRecognizer()
    recognizer.processString(String(text.prefix(2000)))
    guard let (language, confidence) = recognizer.languageHypotheses(withMaximum: 1).first, confidence >= 0.5 else { return nil }
    return language.rawValue
  }
}

/// Answers once, however often SwiftUI starts the work again.
@MainActor
private final class TranslationEnd {
  var cleanUp: () -> Void = {}
  private var continuation: CheckedContinuation<[String], Error>?

  init(_ continuation: CheckedContinuation<[String], Error>) { self.continuation = continuation }

  func callAsFunction(_ result: Result<[String], Error>) {
    guard let continuation else { return }
    self.continuation = nil
    continuation.resume(with: result)
    cleanUp()
  }
}

/// The system gives a translation session only to a SwiftUI view on screen.
@available(iOS 18.0, *)
private struct TranslationWork: View {
  let configuration: TranslationSession.Configuration
  let segments: [String]
  let end: TranslationEnd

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
    // The screen went away before the system gave its session.
    .onDisappear { end(.failure(TranslationFailed("CANCELLED"))) }
  }
}

final class TranslationFailed: GenericException<String> {
  override var code: String { "TRANSLATION_\(param)" }
  override var reason: String { "the system did not translate the message" }
}
