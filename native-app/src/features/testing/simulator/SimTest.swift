import XCTest

/// Opens every screen of files, preview and browser in the app, acts on it and keeps pictures.
final class T: XCTestCase {
  let env = ProcessInfo.processInfo.environment
  lazy var app = XCUIApplication(bundleIdentifier: env["APP"]!)
  var mode = "light"

  func id(_ name: String) -> XCUIElement { app.descendants(matching: .any).matching(identifier: name).firstMatch }
  func label(_ text: String) -> XCUIElement { app.descendants(matching: .any).matching(NSPredicate(format: "label CONTAINS %@", text)).firstMatch }
  func shot(_ name: String) {
    try! XCUIScreen.main.screenshot().pngRepresentation.write(to: URL(fileURLWithPath: "\(env["SHOTS"]!)/\(mode)-\(name).png"))
  }
  func say(_ line: String) { print("FX \(mode) \(line)") }
  func order(_ body: [String: Any]) {
    var request = URLRequest(url: URL(string: env["STAGE"]! + "/stage")!); request.httpMethod = "POST"
    request.httpBody = try! JSONSerialization.data(withJSONObject: body)
    let done = expectation(description: "order"); URLSession.shared.dataTask(with: request) { _, _, _ in done.fulfill() }.resume(); wait(for: [done], timeout: 15)
  }
  func see(_ element: XCUIElement, _ what: String, _ seconds: TimeInterval = 25) {
    let found = element.waitForExistence(timeout: seconds); say("\(what): \(found)")
    if !found { shot("missing-" + what.replacingOccurrences(of: " ", with: "-")) }
    XCTAssertTrue(found, what)
  }
  func file(_ path: String, _ sign: String, _ name: String) {
    order(["screen": "FileViewer", "params": ["place": ["sessionId": "s1"], "path": path]])
    see(label(sign), name); sleepUntilDrawn(); shot(name)
  }
  override func setUp() { continueAfterFailure = true }

  func testLight() {
    mode = "light"; app.launch()
    file("notes.md", "Release notes", "markdown")
    app.buttons["Find in file"].firstMatch.tap(); id("find-input").typeText("the"); see(id("find-count"), "find count"); sleepUntilDrawn(); shot("find")
    file("main.rs", "Main of the tool", "code")
    file("table.csv", "Seoul 1", "csv")
    label("Sort by size").tap(); sleepUntilDrawn(); shot("csv-sorted")
    file("page.html", "A report", "html"); see(label("script ran; app bridge: undefined, origin: null"), "html sandboxed"); sleepUntilDrawn(); shot("html")
    file("work.ipynb", "Analysis", "notebook")
    file("paper.pdf", "Chapter 1", "pdf")
    order(["screen": "FileViewer", "params": ["place": ["sessionId": "s1"], "path": "photo.png"]]); see(id("rotate"), "image"); sleepUntilDrawn(); shot("image")
    order(["screen": "FileViewer", "params": ["place": ["sessionId": "s1"], "path": "sound.wav"]]); see(id("viewer-page"), "audio"); sleepUntilDrawn(); shot("audio")
  }
  func testFilm() { mode = "light"; app.launch(); film() }
  func testPreview() { mode = "light"; app.launch(); preview() }
  func testBrowser() { mode = "light"; app.launch(); browser() }
  func testDark() { mode = "dark"; app.launch(); tour() }
  func testLarge() { mode = "large"; app.launch(); tour(); handoff() }

  func tour() {
    file("notes.md", "Release notes", "markdown"); file("main.rs", "Main of the tool", "code"); file("table.csv", "Seoul 1", "csv"); file("paper.pdf", "Chapter 1", "pdf")
    order(["screen": "FileViewer", "params": ["place": ["sessionId": "s1"], "path": "gone.md"]]); see(id("file-error"), "missing file"); shot("missing")
    order(["screen": "DevPreview", "params": [:]]); see(id("preview-start"), "preview form"); shot("preview-form")
    order(["screen": "Browser", "params": [:]]); see(label("Page: "), "browser page"); sleepUntilDrawn(); shot("browser")
  }

  /// Two pictures of the screen that are equal: nothing moves any more.
  func sleepUntilDrawn() {
    // What a web view shows can lag behind the text that it tells.
    _ = XCTWaiter.wait(for: [XCTestExpectation()], timeout: 1.5)
    var last = Data()
    for _ in 0..<12 {
      let now = XCUIScreen.main.screenshot().pngRepresentation
      if now == last { return }
      last = now
      _ = XCTWaiter.wait(for: [XCTestExpectation()], timeout: 0.7)
    }
  }

  func film() {
    order(["screen": "FileViewer", "params": ["place": ["sessionId": "s1"], "path": "film.mp4"]])
    see(id("viewer-page"), "film"); sleepUntilDrawn(); shot("film")
    let page = id("viewer-page")
    guard page.exists else { return }
    let play = app.buttons["Play"].firstMatch
    if play.waitForExistence(timeout: 10) { play.tap() } else { page.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap() }
    _ = XCTWaiter.wait(for: [XCTestExpectation()], timeout: 3); shot("film-playing")
    page.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()
    say("sliders \(app.sliders.allElementsBoundByIndex.map { "\($0.label)=\($0.value ?? "")" })")
    let slider = app.sliders.firstMatch
    if slider.waitForExistence(timeout: 5) { slider.coordinate(withNormalizedOffset: CGVector(dx: 0.02, dy: 0.5)).press(forDuration: 0.2, thenDragTo: slider.coordinate(withNormalizedOffset: CGVector(dx: 0.8, dy: 0.5))) }
    _ = XCTWaiter.wait(for: [XCTestExpectation()], timeout: 5); shot("film-seeked")
    strangers("while the film is open")
    say("sliders \(app.sliders.allElementsBoundByIndex.map { "\($0.label)=\($0.value ?? "")" })")
  }

  func preview() {
    order(["screen": "DevPreview", "params": ["port": Int(env["SITEPORT"]!)!]])
    see(id("preview-start"), "preview form"); shot("preview-form"); id("preview-start").tap()
    see(label("Dev site, version 1"), "dev site"); shot("preview")
    say("bridge \(label("undefined").exists)")
    // The secret is in the address of the frame, never on the screen.
    let source = try! String(contentsOfFile: env["SITE"]!, encoding: .utf8)
    try! source.replacingOccurrences(of: "version 1", with: "version 2").write(toFile: env["SITE"]!, atomically: false, encoding: .utf8)
    see(label("Dev site, version 2"), "hot reload"); shot("preview-reloaded")
    strangers("while the preview runs")
    order(["screen": "DevPreview", "params": ["port": Int(env["SITEPORT6"]!)!]])
    see(id("preview-start"), "second form"); id("preview-start").tap()
    see(label("Site on the v6 loopback"), "a site on ::1 only"); shot("preview-v6")
    order(["screen": "DevPreview", "params": ["port": Int(env["SILENTPORT"]!)!]])
    see(id("preview-start"), "third form"); id("preview-start").tap()
    see(label("Nothing answers on port"), "a page for a silent port"); sleepUntilDrawn(); shot("preview-silent")
  }

  /// Another client of this device, without the secret, asks each port the app listens on.
  func strangers(_ when: String) {
    let ports = (49152...65535).filter { port in
      var address = sockaddr_in(); address.sin_family = sa_family_t(AF_INET); address.sin_port = in_port_t(port).bigEndian; address.sin_addr.s_addr = inet_addr("127.0.0.1")
      let s = socket(AF_INET, SOCK_STREAM, 0); defer { close(s) }
      return withUnsafePointer(to: &address) { $0.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(s, $0, socklen_t(MemoryLayout<sockaddr_in>.size)) } } == 0
    }
    for port in ports {
      for path in ["/", "/main.js"] {
        var request = URLRequest(url: URL(string: "http://127.0.0.1:\(port)\(path)")!); request.timeoutInterval = 4
        let done = expectation(description: "stranger")
        var line = ""
        URLSession.shared.dataTask(with: request) { data, response, error in
          let text = String(decoding: data ?? Data(), as: UTF8.self)
          line = "stranger \(when) port \(port) \(path): \((response as? HTTPURLResponse)?.statusCode ?? 0) bytes \(data?.count ?? 0) site \(text.contains("Dev site") || text.contains("main.js")) \((error as NSError?)?.code ?? 0)"; done.fulfill()
        }.resume()
        wait(for: [done], timeout: 10); say(line)
      }
    }
  }

  func browser() {
    order(["screen": "Browser", "params": [:]])
    see(label("Page: "), "browser page"); sleepUntilDrawn(); shot("browser")
    // The caret of this page blinks, so the same two pictures come again and again.
    _ = XCTWaiter.wait(for: [XCTestExpectation()], timeout: 14)
    XCTAssertTrue(label("Page: ").exists); say("blinking caret, view still open: \(label("Page: ").exists)")
    let page = label("Page: ")
    page.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap(); _ = label("You have control").waitForExistence(timeout: 8); shot("browser-driving")
    page.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.7)).press(forDuration: 0.05, thenDragTo: page.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.2)))
    page.pinch(withScale: 2, velocity: 2); sleepUntilDrawn(); shot("browser-zoomed")
    if id("type-toggle").exists { id("type-toggle").tap(); id("type-text").typeText("hello"); shot("browser-typing") }
    if id("type-send").exists { id("type-send").tap() }
    // This page does not change: after each return the computer sends the picture that is there already.
    order(["screen": "Browser", "params": ["browserId": "headless-2"]])
    see(label("Page: Example Domain"), "still page")
    for round in 1...2 {
      XCUIDevice.shared.press(.home); _ = XCTWaiter.wait(for: [XCTestExpectation()], timeout: 3); app.activate()
      _ = XCTWaiter.wait(for: [XCTestExpectation()], timeout: 14)
      let open = label("Page: Example Domain").exists; say("still page after return \(round): \(open)"); XCTAssertTrue(open)
    }
    shot("browser-still")
  }

  /// At large text the request for help is one row; its sheet has every action.
  func handoff() {
    order(["screen": "Browser", "params": [:]])
    see(id("handoff-more"), "collapsed request"); sleepUntilDrawn(); shot("handoff-row"); id("handoff-more").tap()
    for name in ["handoff-open", "handoff-done", "handoff-cancel"] {
      let button = id(name)
      for _ in 0..<6 where !(button.exists && button.isHittable) { app.swipeUp() }
      say("\(name) can be pressed: \(button.isHittable)"); XCTAssertTrue(button.isHittable, name)
    }
    shot("handoff-sheet"); id("handoff-done").tap()
    XCTAssertTrue(id("handoff-more").waitForNonExistence(timeout: 15)); sleepUntilDrawn(); shot("handoff-done")
  }
}
