import ExpoModulesCore

public class FerryxMailWebviewModule: Module {
  private var offline: OfflinePage?

  public func definition() -> ModuleDefinition {
    Name("FerryxMailWebview")

    Constant("translates") { Translator.exists }

    AsyncFunction("run") { @MainActor (input: String, timeoutMs: Int) async throws -> String in
      let page = self.offline ?? OfflinePage()
      self.offline = page
      return try await page.run(input, timeoutMs: timeoutMs)
    }

    AsyncFunction("print") { @MainActor (html: String, title: String) async throws in
      try await PrintedPage.print(html, title: title, over: self.appContext?.utilities?.currentViewController()?.view)
    }

    AsyncFunction("translate") { @MainActor (segments: [String], from: String, to: String) async throws -> Translated in
      try await Translator.translate(segments, from: from, to: to, over: self.appContext?.utilities?.currentViewController())
    }

    View(MessageView.self) {
      Events("onHeight", "onLink", "onFailed")
      Prop("page") { (view: MessageView, page: MessagePage) in view.show(page) }
    }
  }
}
