#!/bin/bash
# Files, preview and browser on the iOS simulator, over the real tunnel of the test peer.
# Run from the repository root on maho-mac. Prints images and logs as @@FILE blocks.
set -uo pipefail
w="$PWD"; n="$w/native-app"; d="$w/.sim17"; rm -rf "$d"; dev=""
trap 'kill $(cat "$d/pids") 2>/dev/null; [ -z "$dev" ] || xcrun simctl delete "$dev" >/dev/null 2>&1; rm -rf "$d"' EXIT
mkdir -p "$d/files" "$d/shots" "$d/UI" "$d/App"
here="$n/src/features/testing"; GW=18990; DIRECT=18991; SITE=18992; SITE6=18993; SILENT=18994
emit(){ echo "@@FILE $1"; gzip -9c "$2" | base64 | tr -d '\n'; echo; echo "@@END"; }

# --- the peer, its key and the app with that computer built in; kept until their sources change
made="$HOME/.cache/vtmp/expo17-ios/$(git ls-files -s native-app crates packages ui/src | grep -v testing/simulator | shasum | cut -c1-16)"
if [ ! -d "$made/ferryx.app" ]; then
  rm -rf "$(dirname "$made")"/????????????????; mkdir -p "$made"
  (cd "$n/modules/ferryx-core/test-peer" && cargo build --release 2>&1 | tail -3) || exit 1
  cp "$(find "$n/modules/ferryx-core" "$w/target" "$CARGO_TARGET_DIR" -type f -name ferryx-core-test-peer -perm +111 2>/dev/null | xargs ls -t | head -1)" "$made/peer"
  key=$("$made/peer" keygen "$made/identity")
  export EXPO_PUBLIC_FERRYX_STAGE='{"hostId":"h","machineId":"test-peer","deviceToken":"device","attachPublicKey":"'$key'","enrollmentEpoch":"1","hints":[{"type":"lan","url":"http://127.0.0.1:'$DIRECT'","priority":30}]}'
  (cd "$n" && bash scripts/build-release.sh ios-simulator >"$d/build.log" 2>&1); rc=$?; echo "BUILD rc=$rc"; [ $rc = 0 ] || { tail -40 "$d/build.log" | cut -c1-300; exit 1; }
  unset EXPO_PUBLIC_FERRYX_STAGE
  cp -R "$n/dist/release/ios-simulator/ferryx-simulator.app" "$made/ferryx.app"
fi
peer="$made/peer"; app="$made/ferryx.app"; id=$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$app/Info.plist")

# --- the files
cd "$d/files"
cat > make.swift <<'SW'
import AVFoundation
import AppKit
func draw(_ w: Int, _ h: Int, _ body: (CGContext) -> Void) -> CGImage {
  let c = CGContext(data: nil, width: w, height: h, bitsPerComponent: 8, bytesPerRow: 0, space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGImageAlphaInfo.premultipliedFirst.rawValue)!
  body(c); return c.makeImage()!
}
func text(_ c: CGContext, _ s: String, _ x: CGFloat, _ y: CGFloat, _ size: CGFloat, _ color: NSColor = .black) {
  NSGraphicsContext.current = NSGraphicsContext(cgContext: c, flipped: false)
  (s as NSString).draw(at: NSPoint(x: x, y: y), withAttributes: [.font: NSFont.boldSystemFont(ofSize: size), .foregroundColor: color])
}
func save(_ i: CGImage, _ name: String, _ type: NSBitmapImageRep.FileType) { try! NSBitmapImageRep(cgImage: i).representation(using: type, properties: [.compressionFactor: 0.8])!.write(to: URL(fileURLWithPath: name)) }
save(draw(1280, 800) { c in
  c.setFillColor(NSColor.white.cgColor); c.fill(CGRect(x: 0, y: 0, width: 1280, height: 800))
  c.setFillColor(NSColor(red: 0.1, green: 0.3, blue: 0.6, alpha: 1).cgColor); c.fill(CGRect(x: 0, y: 690, width: 1280, height: 110))
  text(c, "A page on the computer", 50, 720, 48, .white)
  for i in 0..<5 { text(c, "Line \(i + 1) of the page", 60, CGFloat(580 - i * 90), 40) }
}, "page.jpg", .jpeg)
save(draw(1280, 800) { c in
  let page = NSImage(contentsOfFile: "page.jpg")!.cgImage(forProposedRect: nil, context: nil, hints: nil)!
  c.draw(page, in: CGRect(x: 0, y: 0, width: 1280, height: 800)); c.setFillColor(NSColor.black.cgColor); c.fill(CGRect(x: 420, y: 580, width: 6, height: 44))
}, "caret.jpg", .jpeg)
save(draw(1200, 900) { c in
  c.setFillColor(NSColor(red: 0.9, green: 0.5, blue: 0.2, alpha: 1).cgColor); c.fillEllipse(in: CGRect(x: 200, y: 100, width: 800, height: 700)); text(c, "photo", 480, 420, 90, .white)
}, "photo.png", .png)
var box = CGRect(x: 0, y: 0, width: 595, height: 842)
let pdf = CGContext(URL(fileURLWithPath: "paper.pdf") as CFURL, mediaBox: &box, nil)!
for p in 1...5 { pdf.beginPDFPage(nil); text(pdf, "Chapter \(p)", 60, 740, 36); text(pdf, "The quick brown fox, page \(p)", 60, 680, 18); pdf.endPDFPage() }
pdf.closePDF()
// A film whose pictures cannot be pressed small: 200 MB and more.
let url = URL(fileURLWithPath: "film.mp4"); let writer = try! AVAssetWriter(outputURL: url, fileType: .mp4); writer.shouldOptimizeForNetworkUse = true
let w = 1280, h = 720, fps: Int32 = 30, count = 30 * 90
let input = AVAssetWriterInput(mediaType: .video, outputSettings: [AVVideoCodecKey: AVVideoCodecType.h264, AVVideoWidthKey: w, AVVideoHeightKey: h, AVVideoCompressionPropertiesKey: [AVVideoAverageBitRateKey: 24_000_000]])
let adaptor = AVAssetWriterInputPixelBufferAdaptor(assetWriterInput: input, sourcePixelBufferAttributes: [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA, kCVPixelBufferWidthKey as String: w, kCVPixelBufferHeightKey as String: h])
writer.add(input); writer.startWriting(); writer.startSession(atSourceTime: .zero)
var noise = [UInt8](repeating: 0, count: 1 << 22); arc4random_buf(&noise, noise.count)
var frame = 0
let done = DispatchSemaphore(value: 0)
input.requestMediaDataWhenReady(on: DispatchQueue(label: "film")) {
  while input.isReadyForMoreMediaData {
    if frame == count { input.markAsFinished(); writer.finishWriting { done.signal() }; return }
    var b: CVPixelBuffer?; CVPixelBufferPoolCreatePixelBuffer(nil, adaptor.pixelBufferPool!, &b); let p = b!
    CVPixelBufferLockBaseAddress(p, []); let base = CVPixelBufferGetBaseAddress(p)!, row = CVPixelBufferGetBytesPerRow(p)
    let shift = Int(arc4random_uniform(UInt32(1 << 20)))
    for y in 0..<h { noise.withUnsafeBytes { _ = memcpy(base + y * row, $0.baseAddress! + (shift + y * 3001) % ((1 << 22) - w * 4), w * 4) } }
    let c = CGContext(data: base, width: w, height: h, bitsPerComponent: 8, bytesPerRow: row, space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGImageAlphaInfo.premultipliedFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue)!
    c.setFillColor(NSColor.black.cgColor); c.fill(CGRect(x: 340, y: 260, width: 600, height: 200)); text(c, "second \(frame / 30)", 400, 320, 80, .white)
    CVPixelBufferUnlockBaseAddress(p, []); adaptor.append(p, withPresentationTime: CMTime(value: CMTimeValue(frame), timescale: fps)); frame += 1
  }
}
done.wait(); if writer.status != .completed { print(writer.error as Any); exit(1) }
SW
xcrun swiftc -O make.swift -o make 2>&1 | grep error; ./make || echo "FIXTURES failed"; rm -f make make.swift film.mp4.sb-*
ls -l | awk '{print $5,$9}'
cat > notes.md <<'MD'
# Release notes 릴리스 노트

A **table**, a task list, [a link](main.rs#L30) and math: $$E = mc^2$$

| Feature | State |
| --- | --- |
| Files | done |
| 미리보기 | 완료 |

- [x] Read files
- [ ] Ship

![photo](photo.png)

## Code

~~~ts
export const answer: number = 42; // the answer
~~~

## End

The end of the notes.
MD
{ echo '// Main of the tool.'; for i in $(seq 1 400); do echo "fn step_$i(value: u32) -> u32 { value + $i } // step"; done; } > main.rs
{ echo 'name,size,city'; for i in $(seq 1 300); do echo "item $i,$((i * 7919 % 1000)),Seoul $i"; done; } > table.csv
cat > page.html <<'H'
<!doctype html><title>t</title><link rel=stylesheet href=page.css><h1>A report</h1><p id=p>script did not run</p><img src=photo.png width=200><script>p.textContent='script ran; app bridge: '+typeof window.ReactNativeWebView+', origin: '+origin</script>
H
echo 'h1{color:#a33}body{font:18px system-ui}' > page.css
echo '{"nbformat":4,"metadata":{"language_info":{"name":"python"}},"cells":[{"cell_type":"markdown","metadata":{},"source":["# Analysis"]},{"cell_type":"code","metadata":{},"execution_count":1,"source":["for i in range(3):\n","    print(i)"],"outputs":[{"output_type":"stream","name":"stdout","text":["0\n1\n2\n"]}]}]}' > work.ipynb
: > empty.txt
bun -e 'const r=8000,n=r*20,b=Buffer.alloc(44+n*2);b.write("RIFF");b.writeUInt32LE(36+n*2,4);b.write("WAVEfmt ",8);b.writeUInt32LE(16,16);b.writeUInt16LE(1,20);b.writeUInt16LE(1,22);b.writeUInt32LE(r,24);b.writeUInt32LE(r*2,28);b.writeUInt16LE(2,32);b.writeUInt16LE(16,34);b.write("data",36);b.writeUInt32LE(n*2,40);for(let i=0;i<n;i++)b.writeInt16LE(Math.sin(i/6)*8000,44+i*2);await Bun.write("sound.wav",b)'

# --- a dev server with hot reload, the gateway and the peer
mkdir -p "$d/site"; cd "$d/site"
echo '<!doctype html><meta name=viewport content="width=device-width"><body><h1 id=t></h1><p>bridge: <b id=b></b></p><script type=module src=./main.js></script>' > index.html
echo 'document.getElementById("t").textContent="Dev site, version 1";document.getElementById("b").textContent=typeof window.ReactNativeWebView;import.meta.hot.accept()' > main.js
echo 'import page from "./index.html"; Bun.serve({ hostname: "127.0.0.1", port: '$SITE', routes: { "/": page }, development: true });' > serve.js
bun serve.js >"$d/site.log" 2>&1 & echo $! >"$d/pids"
# Another that listens on ::1 only, as some dev servers do for "localhost".
bun -e 'Bun.serve({ hostname: "::1", port: '$SITE6', fetch: () => new Response("<!doctype html><meta name=viewport content=\"width=device-width\"><h1>Site on the v6 loopback</h1>", { headers: { "content-type": "text/html" } }) })' >"$d/site6.log" 2>&1 & echo $! >>"$d/pids"
cd "$w"; bun "$here/gateway.mjs" "$d/files" $GW >"$d/gateway.log" 2>&1 & echo $! >>"$d/pids"
FERRYX_PEER_UPSTREAM=127.0.0.1:$GW "$peer" serve "$made/identity" 127.0.0.1:$DIRECT 127.0.0.1:0 127.0.0.1 true >"$d/peer.log" 2>&1 & echo $! >>"$d/pids"

# --- the driver
cp "$here/simulator/SimTest.swift" "$d/UI/T.swift"
cat > "$d/App/A.swift" <<'SW'
import SwiftUI
@main struct A: App { var body: some Scene { WindowGroup { Text("driver") } } }
SW
cd "$d"; cat > gen.rb <<'RB'
require 'xcodeproj'
p = Xcodeproj::Project.new('P.xcodeproj')
app = p.new_target(:application, 'P', :ios, '16.4'); ui = p.new_target(:ui_test_bundle, 'U', :ios, '16.4')
app.add_file_references([p.new_file('App/A.swift')]); ui.add_file_references([p.new_file('UI/T.swift')]); ui.add_dependency(app)
[[app, 'dev.fx.drive'], [ui, 'dev.fx.drive.ui']].each { |t, id| t.build_configurations.each { |c| c.build_settings.merge!('PRODUCT_BUNDLE_IDENTIFIER' => id, 'SWIFT_VERSION' => '5.0', 'GENERATE_INFOPLIST_FILE' => 'YES', 'CODE_SIGNING_ALLOWED' => 'NO', 'INFOPLIST_KEY_NSAppTransportSecurity_NSAllowsLocalNetworking' => 'YES') } }
ui.build_configurations.each { |c| c.build_settings['TEST_TARGET_NAME'] = 'P' }
p.save
s = Xcodeproj::XCScheme.new; s.add_build_target(app); s.add_test_target(ui); s.set_launch_target(app); s.save_as('P.xcodeproj', 'P', true)
RB
/usr/bin/ruby gen.rb 2>&1 | tail -3
[ -d P.xcodeproj ] || { echo "no driver project"; exit 1; }

rt=$(xcrun simctl list runtimes | grep -o 'com.apple.CoreSimulator.SimRuntime.iOS-[0-9-]*' | tail -1)
dev=$(xcrun simctl create fx-files17 "iPhone 16" "$rt") || exit 1
xcrun simctl boot "$dev"; xcrun simctl bootstatus "$dev" >/dev/null; xcrun simctl install "$dev" "$app"
export TEST_RUNNER_APP="$id" TEST_RUNNER_STAGE="http://127.0.0.1:$GW" TEST_RUNNER_SHOTS="$d/shots" TEST_RUNNER_SITE="$d/site/main.js" TEST_RUNNER_SITEPORT=$SITE TEST_RUNNER_SITEPORT6=$SITE6 TEST_RUNNER_SILENTPORT=$SILENT
one(){ xcodebuild test -project P.xcodeproj -scheme P -destination "id=$dev" -derivedDataPath DD -only-testing:"U/T/$1" >"$d/test-$1.log" 2>&1; r=$?; [ $r = 0 ] || failed=1; echo "TEST $1 rc=$r"; grep -E 'error:|FX |Executed' "$d/test-$1.log" | cut -c1-300 | head -40; }
failed=0; for t in testLight testFilm testPreview testBrowser; do one $t; done
xcrun simctl ui "$dev" appearance dark; one testDark
xcrun simctl ui "$dev" appearance light; xcrun simctl ui "$dev" content_size accessibility-extra-large; one testLarge
echo "=== pictures drawn by tab"; grep DRAWN "$d/gateway.log" | awk '{for(i=1;i<NF;i++) if($i=="DRAWN") n[$(i+1)]++} END{for(t in n) print "DRAWN",t,n[t]}'
echo "=== gateway"; grep -v DRAWN "$d/gateway.log" | tail -90 | cut -c1-200
echo "=== peer"; tail -5 "$d/peer.log" | cut -c1-200
cd "$d/shots"; for f in *.png; do sips -Z 1100 -s format jpeg -s formatOptions 60 "$f" --out "$f.jpg" >/dev/null 2>&1; done; tar cf ../shots.tar *.jpg *.txt 2>/dev/null; emit shots ../shots.tar; emit gateway "$d/gateway.log"
exit $failed
