// What the harness runs beside the recorders, on a Linux host and on the viewer.

/**
 * Copies raw f32 audio from stdin to a file and ties it to this machine's monotonic clock. A read
 * cannot arrive before its newest sample was captured, so the smallest "arrival minus samples so
 * far" of a two second window is where that window's first sample would be, late by at most one
 * delivery period. Prints `RD_CLOCK <frames> <start ns> <period ns>` as it goes.
 */
export const STAMPER = `
import os, sys, time
channels, path = int(sys.argv[1]), sys.argv[2]
out = open(path, "wb", buffering=0)
size, best, last, gaps, said = 0, None, None, [], 0
while True:
    data = os.read(0, 65536)
    if not data:
        break
    now = time.monotonic_ns()
    out.write(data)
    size += len(data)
    frames = size // (4 * channels)
    start = now - frames * 1000000000 // 48000
    best = start if best is None else min(best, start)
    if last is not None:
        gaps.append(now - last)
    last = now
    if gaps and frames - said >= 24000:
        print("RD_CLOCK", frames, best, sorted(gaps)[len(gaps) // 2], flush=True)
        said = frames
        if frames % 96000 < 24000:
            best, gaps = None, []
`;

/** Answers each line on stdin with this machine's monotonic clock. */
export const CLOCK_ECHO = `
import sys, time
for _ in sys.stdin:
    print(time.monotonic_ns(), flush=True)
`;

const BOUNDED = 'bounded() { why=$1; shift; end=$(($(date +%s) + 20)); until "$@" 2>/dev/null; do [ "$(date +%s)" -lt "$end" ] || { echo "RD_HOST_ERROR $why"; pw-link -l >&2; exit 3; }; done; }';

/** Returns once the Ferryx microphone exists: the loopback gives up if started before it. */
export const LINUX_WAIT_MIC = [
  BOUNDED,
  'mic() { pw-link -o | grep -q "^ferryx_mic:"; }',
  'bounded "Ferryx Microphone never appeared" mic',
].join("\n");

/**
 * The host's two channels in one pw-record, linked by port: `--target` can name only one source.
 * `$1` is the file, `$2` the stamper. It reports once samples are on disk and ends with the
 * connection that runs it.
 */
export const LINUX_HOST_RECORD = [
  'mkfifo "$1.fifo" || exit 3',
  ': > "$1"',
  'python3 -u -c "$2" 2 "$1" < "$1.fifo" &',
  'pw-record --raw --target 0 --rate 48000 --channels 2 --format f32 -P "{ node.name=rdmic_hostrec }" - > "$1.fifo" &',
  "recorder=$!",
  'trap \'kill $recorder 2>/dev/null; rm -f "$1.fifo"\' EXIT INT TERM HUP',
  'link() { out=$(pw-link -o | grep -m1 "$1") && in=$(pw-link -i | grep "^rdmic_hostrec:" | sed -n "$2p") && [ -n "$in" ] && pw-link "$out" "$in"; }',
  BOUNDED,
  // Both ends of the loopback have to be linked before anything said can be timed through it.
  `looping() { pw-link -l | awk -v sink="$(pactl get-default-sink):playback_" '/^[^ ]/ { port = $1 } $1 == "|->" && port ~ /^ferryx_mic:/ && $2 ~ /^input[.]pw-loopback/ { heard = 1 } $1 == "|->" && port ~ /^output[.]pw-loopback/ && index($2, sink) == 1 { played = 1 } END { exit !(heard && played) }'; }`,
  'bounded "the host loopback never linked Ferryx Microphone to the default output" looping',
  'bounded "Ferryx Microphone could not be recorded" link "^ferryx_mic:" 1',
  'bounded "the default output could not be recorded" link "^$(pactl get-default-sink):monitor_" 2',
  'grown() { [ "$(stat -c %s "$1")" -gt 16384 ]; }',
  'bounded "the host recorder wrote nothing" grown "$1"',
  "echo RD_HOST_RECORDING",
  "wait $recorder",
  "wait",
].join("\n");

/** The windows the stamper reported, from its output. */
export const clockWindows = (text) =>
  [...text.matchAll(/RD_CLOCK (\d+) (\d+) (\d+)\n/g)].map(([, frames, start, period]) => ({ frames: Number(frames), start: Number(start), period: Number(period) }));
