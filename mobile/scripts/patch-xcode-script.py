import pathlib, re
pb = pathlib.Path("src-tauri/gen/apple/ferryx-mobile.xcodeproj/project.pbxproj")
t = pb.read_text()
pat = re.compile(r'shellScript = "[^"]*tauri ios xcode-script[^"]*";')
prefix = 'shellScript = "export PATH=\\"$HOME/.bun/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\\"; exec tauri ios xcode-script'
def repl(m):
    s = m.group(0)
    i = s.index("tauri ios xcode-script")
    tail = s[i + len("tauri ios xcode-script"):]
    return prefix + tail
t2, n = pat.subn(repl, t)
pb.write_text(t2)
print("patched shellScript count =", n)
