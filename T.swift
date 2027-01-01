import XCTest
final class T: XCTestCase {
  let env = ProcessInfo.processInfo.environment
  lazy var app = XCUIApplication(bundleIdentifier: env["APP"]!)
  var bus: String { env["BUS"]! }
  override func setUp() { continueAfterFailure = false }
  func el(_ id: String) -> XCUIElement { app.descendants(matching: .any).matching(identifier: id).firstMatch }
  func see(_ id: String, _ seconds: Double = 20, file: StaticString = #filePath, line: UInt = #line) { if !el(id).waitForExistence(timeout: seconds) { shot("missing-" + id); dump(); XCTFail("no " + id, file: file, line: line) } }
  func words(_ text: String, _ seconds: Double = 20, file: StaticString = #filePath, line: UInt = #line) {
    let found = app.descendants(matching: .any).matching(NSPredicate(format: "label CONTAINS %@", text)).firstMatch
    if !found.waitForExistence(timeout: seconds) { shot("missing-words"); dump(); XCTFail("no words " + text, file: file, line: line) }
  }
  func gone(_ id: String) { XCTAssertTrue(el(id).waitForNonExistence(timeout: 15), id + " stays") }
  func dump() { try? app.debugDescription.write(toFile: env["SHOTS"]! + "/tree.txt", atomically: true, encoding: .utf8) }
  func shot(_ name: String) { try! XCUIScreen.main.screenshot().pngRepresentation.write(to: URL(fileURLWithPath: env["SHOTS"]! + "/" + (env["LOOK"] ?? "") + name + ".png")) }
  func put(_ name: String, _ text: String = "1") { try! text.write(toFile: bus + "/" + name, atomically: true, encoding: .utf8) }
  func take(_ name: String, _ seconds: Double = 60) -> String {
    let path = bus + "/" + name
    let there = XCTNSPredicateExpectation(predicate: NSPredicate { _, _ in FileManager.default.fileExists(atPath: path) }, object: nil)
    XCTAssertEqual(XCTWaiter.wait(for: [there], timeout: seconds), .completed, "no " + name)
    let text = try! String(contentsOfFile: path, encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines)
    try? FileManager.default.removeItem(atPath: path)
    return text
  }
  func header(_ label: String) { let b = app.navigationBars.buttons[label].firstMatch; if !b.waitForExistence(timeout: 15) { shot("missing-header"); dump(); XCTFail("no header " + label) }; b.tap() }
  func back() { app.navigationBars.buttons.element(boundBy: 0).tap() }
  func machine() -> XCUIElement { app.descendants(matching: .any).matching(NSPredicate(format: "identifier BEGINSWITH 'machine-account:'")).firstMatch }
  /// Replaces what is in a field. Says when the field did not take every character.
  func fill(_ id: String, _ text: String) {
    for attempt in 1...4 {
      let field = el(id); if field.value as? String == text { return }; field.tap()
      _ = app.keyboards.firstMatch.waitForExistence(timeout: 5); if attempt == 1 { shot("keyboard-" + id) }
      let old = (field.value as? String).flatMap { $0 == field.placeholderValue ? nil : $0 } ?? ""
      field.typeText(String(repeating: XCUIKeyboardKey.delete.rawValue, count: old.count) + text)
      if field.value as? String == text { return }
      NSLog("FILL %@ attempt %d got %@", id, attempt, String(describing: field.value))
      print("FILL \(id) attempt \(attempt) got \(String(describing: field.value))")
    }
    shot("missing-typing"); XCTFail("the field does not take " + id)
  }

  func signIn(_ shots: Bool, ended: Bool = false) {
    see("sign-in", 40); if shots { shot("01-sign-in") }
    el("email").tap(); if shots { shot("02-keyboard") }
    if shots {
      fill("email", "nobody"); el("send-link").tap(); words("look like an email"); shot("03-wrong-email")
    }
    fill("email", "me@example.com"); el("send-link").tap()
    see("check-email"); words("Link expires"); if shots { shot("04-check-email") }
    put("mail"); let link = take("link")
    if ended { app.terminate() }
    XCUIDevice.shared.system.open(URL(string: link)!)
    let safari = XCUIApplication(bundleIdentifier: "com.apple.mobilesafari")
    let confirm = safari.buttons["Sign in to the app"].firstMatch
    XCTAssertTrue(confirm.waitForExistence(timeout: 40), "the link did not open")
    if shots { shot("05-link-in-safari") }
    confirm.tap()
    if ended { app.launch() } else { app.activate() }
    see("machines", 30)
  }

  func testA_happy() {
    app.launch()
    signIn(true)
    words("No computers yet"); shot("06-no-computers")
    header("Add a computer"); see("add-computer"); shot("07-add-computer")
    fill("join-code", "ABCDEFGH"); el("find-computer").tap(); words("No computer waits"); shot("08-wrong-code")
    put("up"); let code = take("code")
    fill("join-code", code)
    el("find-computer").tap(); see("approve"); shot("09-approve")
    el("approve").tap(); see("machines"); shot("10-joining")
    XCTAssertTrue(machine().waitForExistence(timeout: 90), "the computer did not come")
    words("Online", 90); shot("11-machines")
    machine().tap(); see("machine"); words("Online"); shot("12-machine")
    tour("")
  }

  /// From an open computer through everything a signed-in phone has, and back to the list.
  func tour(_ prefix: String) {
    el("open-tools").tap(); see("machine-tools"); words("Processor", 30); shot("13-tools"); back()
    see("machine"); el("open-details").tap(); see("connection-details"); shot("14-details"); back()
    see("machine"); back(); see("machines")
    machine().press(forDuration: 1.2); shot("15-row-menu"); app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.9)).tap()
    header("Account"); see("account"); shot("16-account")
    el("open-theme").tap(); see("theme-dark"); shot("17-theme"); dismiss()
    see("account"); el("open-delete").tap(); see("confirm-email"); shot("18-delete")
    el("confirm-email").tap(); _ = app.keyboards.firstMatch.waitForExistence(timeout: 5); shot("18-delete-keyboard"); XCTAssertTrue(el("confirm-email").isHittable, "the keyboard covers the field")
    el("confirm-email").typeText("\n"); reach("cancel-delete"); shot("18-delete-end"); el("cancel-delete").tap()
    gone("confirm-email"); dismissAll()
  }
  /// Scrolls the sheet until the button is there to press.
  func reach(_ id: String) {
    for _ in 0..<4 where !(el(id).isHittable && el(id).frame.maxY < app.frame.maxY - 10) { el("sheet-body").swipeUp() }
    XCTAssertTrue(el(id).isHittable && el(id).frame.maxY < app.frame.maxY - 10, id + " is out of reach")
  }
  func dismiss() { let close = app.buttons["Close"].firstMatch; if close.exists && close.isHittable { close.tap() } else { app.swipeDown(velocity: .fast) } }
  func dismissAll() { for _ in 0..<3 where !app.navigationBars.buttons["Add a computer"].firstMatch.isHittable { dismiss() } }

  func testB_look() {
    app.launch(); see("machines", 40); words("Online", 60); shot("11-machines")
    machine().tap(); see("machine"); shot("12-machine"); tour("")
    header("Add a computer"); see("add-computer"); shot("07-add-computer")
    put("ask"); fill("join-code", take("code")); el("find-computer").tap(); see("approve", 30); shot("09-sheet")
    reach("deny"); shot("09-sheet-end"); el("deny").tap(); see("machines")
    header("Add a computer"); see("add-computer"); el("open-scanner").tap()
    let board = XCUIApplication(bundleIdentifier: "com.apple.springboard")
    let refuse = board.alerts.buttons.matching(NSPredicate(format: "label BEGINSWITH 'Don'")).firstMatch
    if refuse.waitForExistence(timeout: 8) { shot("19-camera-question"); refuse.tap() }
    see("type-instead"); shot("20-no-camera")
  }

  func testC_states() {
    for (mode, text, name) in [("fail", "could not be loaded", "21-failed"), ("empty", "No computers yet", "22-empty"), ("slow", "longer than expected", "23-slow"), ("plan", "suspended", "24-plan")] {
      put("mode", mode); app.terminate(); app.launch()
      if mode == "slow" { _ = app.wait(for: .runningForeground, timeout: 10); shot("23-loading") }
      words(text, 40); shot(name)
    }
    XCTAssertFalse(el("pricing").exists, "the iPhone app sells a plan")
    el("plan-sign-out").tap(); XCTAssertTrue(app.alerts.firstMatch.waitForExistence(timeout: 10), "signing out was not asked"); shot("24-plan-sign-out"); app.alerts.buttons["Cancel"].firstMatch.tap(); see("plan-limit")
    put("mode", "none"); el("plan-retry").tap(); see("machines", 30); words("Online", 60)
    put("stop-computer"); _ = take("stopped")
    words("Offline", 120); shot("25-offline")
    machine().tap(); words("is offline. Ferryx connects again", 30); XCTAssertEqual(app.activityIndicators.count, 0); shot("26-machine-offline")
    el("open-tools").tap(); see("machine-tools"); words("is offline. Ferryx connects again", 30); XCTAssertEqual(app.activityIndicators.count, 0); shot("27-tools-offline")
    put("start-computer"); words("Processor", 120); XCTAssertFalse(app.staticTexts.matching(NSPredicate(format: "label CONTAINS 'is offline'")).firstMatch.exists); shot("28-tools-back")
  }

  func testD_revoked() {
    app.launch(); see("machines", 40)
    put("revoke"); _ = take("revoked")
    see("sign-in", 60); words("Your session expired"); shot("30-revoked")
    XCTAssertEqual(app.descendants(matching: .any).matching(identifier: "sign-in").count > 0, true)
    XCTAssertEqual(app.alerts.count, 0)
    // Each text is in the tree twice at the same place, so places are counted.
    XCTAssertEqual(Set(app.staticTexts.matching(NSPredicate(format: "label BEGINSWITH 'Your session expired'")).allElementsBoundByIndex.map { "\($0.frame)" }).count, 1)
    app.terminate(); app.launch(); see("sign-in", 40); shot("31-revoked-next-start")
    XCTAssertEqual(app.alerts.count, 0)
    // Signing in again is the whole way back: the computer is there without being added again.
    // The app is ended while the person is in the mail.
    signIn(false, ended: true); see("machines", 40); XCTAssertTrue(machine().waitForExistence(timeout: 40), "the computer is gone"); shot("32-signed-in-again")
  }

  func testE_signedOutLook() {
    app.launch()
    let add = app.navigationBars.buttons["Add a computer"].firstMatch
    if add.waitForExistence(timeout: 20) {
      header("Account"); see("sign-out"); el("sign-out").tap()
      XCTAssertTrue(app.alerts.firstMatch.waitForExistence(timeout: 10)); shot("33-sign-out"); app.alerts.buttons["Sign out"].firstMatch.tap()
    }
    // The link asked for in the look before this one is still being waited for.
    if el("check-email").waitForExistence(timeout: 10) { app.buttons["Use a different email"].firstMatch.tap() }
    see("sign-in", 40); shot("01-sign-in"); fill("email", "me@example.com"); el("send-link").tap(); see("check-email"); shot("04-check-email") }
}
