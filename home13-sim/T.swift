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
  /// Replaces what is in a field. Says when the field did not take every character.
  func fill(_ id: String, _ text: String) {
    for attempt in 1...4 {
      let field = el(id); field.tap()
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
    see("sign-in", 40); if false { shot("01-sign-in") }
    el("email").tap(); if false { shot("02-keyboard") }
    fill("email", "me@example.com"); el("send-link").tap()
    see("check-email"); words("Link expires"); if false { shot("04-check-email") }
    put("mail"); let link = take("link")
    if ended { app.terminate() }
    XCUIDevice.shared.system.open(URL(string: link)!)
    let safari = XCUIApplication(bundleIdentifier: "com.apple.mobilesafari")
    let confirm = safari.buttons["Sign in to the app"].firstMatch
    XCTAssertTrue(confirm.waitForExistence(timeout: 40), "the link did not open")
    if false { shot("05-link-in-safari") }
    confirm.tap()
    if ended { app.launch() } else { app.activate() }
    see("home", 30)
  }

  func starting(_ prefix: String) -> XCUIElement { app.descendants(matching: .any).matching(NSPredicate(format: "identifier BEGINSWITH %@", prefix)).firstMatch }
  func seeStarting(_ prefix: String, _ seconds: Double = 30, line: UInt = #line) { if !starting(prefix).waitForExistence(timeout: seconds) { shot("missing-" + prefix.replacingOccurrences(of: ":", with: "-")); dump(); XCTFail("no " + prefix, line: line) } }
  func button(_ label: String, _ seconds: Double = 10, line: UInt = #line) { let b = app.buttons[label].firstMatch; if !b.waitForExistence(timeout: seconds) { shot("missing-button"); dump(); XCTFail("no button " + label, line: line) }; b.tap() }
  func report(_ title: String) { put("report", title); _ = take("reported") }
  /// Taps beside an open menu.
  func beside() { app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.97)).tap() }
  func close() { let close = app.buttons["Close"].firstMatch; if close.exists && close.isHittable { close.tap() } else { app.swipeDown(velocity: .fast) } }
  func search(_ text: String) {
    let field = app.searchFields.firstMatch
    if !field.waitForExistence(timeout: 3) { el("home").swipeDown() }
    XCTAssertTrue(field.waitForExistence(timeout: 5), "no search field"); field.tap(); field.typeText(text)
  }
  func endSearch() { for label in ["Cancel", "Close", "close"] { let b = app.buttons[label].firstMatch; if b.exists && b.isHittable { b.tap(); return } } }
  func join(_ number: Int) {
    header("Add a computer"); see("add-computer"); put("join\(number)")
    fill("join-code", take("code")); el("find-computer").tap(); see("approve"); el("approve").tap(); see("machines"); _ = take("joined\(number)", 90)
  }

  func testA_happy() {
    app.launch(); signIn(false)
    shot("01-no-computer")
    header("Computers"); see("machines"); join(1); join(2); back(); see("home")
    see("worktree:checkout-flow", 90); see("worktree:notes", 30); seeStarting("session:", 60); shot("02-home")
    // A worktree, made by the computer.
    header("New"); _ = app.buttons["New worktree"].firstMatch.waitForExistence(timeout: 3)
    if !el("worktree-name").exists { app.buttons["New worktree"].firstMatch.tap() }
    see("worktree-name"); shot("03-new-worktree"); fill("worktree-name", "Fix Search"); shot("04-new-worktree-name")
    if el("site:shop").exists && !el("site:shop").isSelected { el("site:shop").tap() }
    el("create-worktree").tap(); see("session", 60); words("fix-search"); shot("05-session"); report("after creating fix-search and its terminal")
    el("session-switcher").tap(); see("sessions"); shot("06-sessions")
    el("new-terminal").tap(); see("session", 30); words("2 / 2", 30); report("after a second terminal")
    header("Actions"); shot("07-session-menu"); button("Close session"); XCTAssertTrue(app.alerts.firstMatch.waitForExistence(timeout: 10)); shot("08-close-question")
    app.alerts.buttons["Close session"].firstMatch.tap(); see("home", 30); report("after closing the second terminal")
    see("worktree:fix-search"); shot("09-home-after"); tour("")
    el("worktree:fix-search").press(forDuration: 1.2); button("Pin"); words("Pinned"); shot("20-pinned")
    el("worktree:checkout-flow").press(forDuration: 1.2); button("Archive"); words("Archived"); shot("21-archived"); gone("worktree:checkout-flow")
    // The open terminal is in the way, so it is closed first.
    el("worktree:fix-search").press(forDuration: 1.2); button("Delete worktree"); see("delete-worktree"); words("open"); shot("22-delete-blocked"); close()
  }

  /// Everything home opens, without a change on a computer.
  func tour(_ prefix: String) {
    el("worktree:checkout-flow").press(forDuration: 1.2); _ = app.buttons["Pin"].firstMatch.waitForExistence(timeout: 5); shot("10-worktree-menu"); beside()
    el("worktree:checkout-flow").swipeLeft(velocity: .slow); shot("11-swipe-trailing"); el("home").tap()
    el("worktree:checkout-flow").swipeRight(velocity: .slow); shot("12-swipe-leading")
    if el("session").exists { back() }; see("home")
    el("project-menu:shop").tap(); shot("13-project-menu"); beside()
    header("Filter and sort"); see("show:current"); shot("14-filter"); el("show:waiting").tap(); close(); shot("15-nothing-needs-you")
    if el("clear-filters").exists { el("clear-filters").tap() } else { button("Clear filters") }
    search("login"); see("worktree:login-form"); shot("16-search"); endSearch(); see("home")
    search("zzz"); words("Nothing found"); shot("17-search-none"); endSearch()
  }

  func testB_look() {
    app.launch(); see("worktree:notes", 90); seeStarting("session:", 60); shot("02-home")
    header("New"); if app.buttons["New worktree"].firstMatch.waitForExistence(timeout: 2) && !el("worktree-name").exists { app.buttons["New worktree"].firstMatch.tap() }
    see("worktree-name"); shot("03-new-worktree"); close(); see("home")
    starting("session:").tap(); see("session"); shot("05-session"); el("session-switcher").tap(); see("sessions"); shot("06-sessions"); close(); back(); see("home")
    header("Filter and sort"); see("show:current"); shot("14-filter"); close()
    starting("session:").press(forDuration: 1.2); shot("10-worktree-menu"); beside()
    header("Computers"); see("machines"); starting("machine-account:").tap(); see("machine"); shot("18-machine"); back(); back(); see("home")
  }

  func testC_dropout() {
    app.launch(); see("worktree:notes", 90); see("project:site", 60); shot("30-both")
    report("before the computer drops out"); put("stop"); _ = take("stopped")
    words("Laptop is offline", 120); shot("31-laptop-offline")
    XCTAssertTrue(el("project:site").exists, "the last list is gone")
    el("worktree:fix-search").tap(); see("session", 30); shot("32-studio-still-opens"); back(); see("home")
    report("while it is away"); put("start"); _ = take("started", 90)
    XCTAssertTrue(app.staticTexts.matching(NSPredicate(format: "label CONTAINS 'Laptop is offline'")).firstMatch.waitForNonExistence(timeout: 120), "the computer did not come back"); shot("33-back")
    report("after it came back")
  }

  func testD_many() {
    app.launch(); see("worktree:notes", 90); put("big"); _ = take("big-ready", 240)
    app.terminate(); app.launch(); see("home"); search("task-500"); see("worktree:task-500", 60); shot("40-search-500"); endSearch()
    header("Filter and sort"); see("show:current"); el("computer:Laptop").tap(); close(); see("home"); shot("41-many")
    let begun = Date(); for _ in 0..<12 { el("home").swipeUp(velocity: .fast) }; NSLog("FILL scrolled in %f", Date().timeIntervalSince(begun)); print("FILL 12 fast swipes took \(Date().timeIntervalSince(begun)) s"); shot("42-scrolled")
    report("with 500 worktrees")
  }
}
