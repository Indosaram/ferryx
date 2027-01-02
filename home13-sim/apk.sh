export FERRYX_APP_ID_SUFFIX=home13
set +u; export PATH="$HOME/.bun/bin:$HOME/.cargo/bin:$PATH"; . ~/.profile 2>/dev/null; for s in "$ANDROID_HOME" ~/Android/Sdk ~/android-sdk ~/.android-sdk /opt/android-sdk; do [ -d "$s/platforms" ] && { export ANDROID_HOME="$s" ANDROID_SDK_ROOT="$s"; break; }; done; echo "SDK $ANDROID_HOME JAVA $JAVA_HOME"; ls "$ANDROID_HOME/ndk" 2>/dev/null; for j in "$JAVA_HOME" ~/jdk* ~/.jdks/* ~/.local/jdk* ~/.sdkman/candidates/java/* /usr/lib/jvm/* ~/.cache/*jdk* ~/tools/*; do [ -x "$j/bin/javac" ] && { export JAVA_HOME="$j" PATH="$j/bin:$PATH"; break; }; done; echo "JDK $JAVA_HOME"; [ -x "$JAVA_HOME/bin/javac" ] || find / -name javac -not -path '/proc/*' 2>/dev/null | head; java -version 2>&1 | head -1; bun install --frozen-lockfile 2>&1 | tail -1; EXPO_PUBLIC_FERRYX_ACCOUNT_ORIGIN=http://127.0.0.1:18970 true; perl -0pi -e 's#(    let host = relay\n\s+\.strip_prefix\("https://"\))#    if let Some(port) = relay.strip_prefix("http://127.0.0.1:") {\n        return Ok((format!("ws://127.0.0.1:{port}/tunnel/opaque/{}", params.session_id), params.session_id.clone()));\n    }\n$1#' ../crates/ferryx-mobile-ffi/src/attach_bridge.rs; echo "QA loopback lines: $(grep -c "http://127.0.0.1:" ../crates/ferryx-mobile-ffi/src/attach_bridge.rs)"; EXPO_PUBLIC_FERRYX_ACCOUNT_ORIGIN=http://127.0.0.1:18970 bash scripts/build-release.sh android > /tmp/home13-qaapk.log 2>&1; echo "BUILD rc=$?"
ls -l dist/release/android/ferryx-unsigned.apk || exit 9
python3 - <<'E'
import zipfile
a=zipfile.ZipFile('dist/release/android/ferryx-unsigned.apk');b=zipfile.ZipFile('/tmp/home13-qa.apk','w')
for i in a.infolist():
    if i.filename.startswith('lib/') and not i.filename.startswith('lib/arm64-v8a/'): continue
    b.writestr(i,a.read(i),compress_type=i.compress_type)
b.close()
E
bt=$(ls -d $ANDROID_HOME/build-tools/* | tail -1); $bt/zipalign -f -P 16 4 /tmp/home13-qa.apk /tmp/home13-qa2.apk || $bt/zipalign -f 4 /tmp/home13-qa.apk /tmp/home13-qa2.apk
[ -e ~/.cache/home13-debug.jks ] || keytool -genkeypair -keystore ~/.cache/home13-debug.jks -storepass android -keypass android -alias d -keyalg RSA -validity 30 -dname CN=qa 2>/dev/null; $bt/apksigner sign --ks ~/.cache/home13-debug.jks --ks-pass pass:android /tmp/home13-qa2.apk; ls -l /tmp/home13-qa2.apk
cat > /tmp/home13-s3.mjs <<'E'
import { S3Client } from "bun";
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
const env = { ...process.env };
try { for (const line of readFileSync(homedir() + "/.config/sccache/s3.env", "utf8").split("\n")) { const m = /^(?:export )?([A-Z_]+)=["']?([^"']*)["']?$/.exec(line.trim()); if (m) env[m[1]] ??= m[2]; } } catch {}
const endpoint = env.SCCACHE_ENDPOINT, bucket = env.SCCACHE_BUCKET ?? "ferryx-sccache";
const s3 = new S3Client({ accessKeyId: env.AWS_ACCESS_KEY_ID, secretAccessKey: env.AWS_SECRET_ACCESS_KEY, bucket, region: env.SCCACHE_REGION ?? "auto", endpoint: endpoint?.startsWith("http") ? endpoint : "https://" + endpoint });
const [op, key, file] = process.argv.slice(2);
if (op === "put") await s3.write(key, Bun.file(file)); else if (op === "get") await Bun.write(file, s3.file(key)); else await s3.delete(key);
console.log(op, key, "ok", file ? Bun.file(file).size : "");
E
bun /tmp/home13-s3.mjs put home13/qa.apk /tmp/home13-qa2.apk; rc=$?; rm -f /tmp/home13-qa*.apk /tmp/home13-s3.mjs; git checkout -q -- ../crates/ferryx-mobile-ffi/src/attach_bridge.rs; exit $rc
