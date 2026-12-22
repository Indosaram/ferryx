# Temporary instrumentation, applied on the runner only: one line per mixer tick with each
# arrival's wait for the tick and the decoder's statistics.
p = "crates/ferryx-rd/ferryx-rd-host/src/mic_hub.rs"
s = open(p).read()
for old, new in [
    ("for arrival in drain(slot) {\n", "let mut waits = Vec::new();\n                for arrival in drain(slot) {\n                    waits.push(shared.arrival_us(Instant::now()).saturating_sub(arrival.arrival_us));\n"),
    ("played.push((slot, decoder.stats()));\n", "played.push((slot, decoder.stats()));\n                eprintln!(\"MICPROBE {} {:?} {:?}\", shared.arrival_us(Instant::now()), waits, decoder.stats());\n"),
]:
    assert s.count(old) == 1, old
    s = s.replace(old, new)
open(p, "w").write(s)
