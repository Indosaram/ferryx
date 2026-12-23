# Temporary, applied on the runner only. COLLAPSE: one line per pause the decoder
# could collapse. ARRIVALS: the transit spread every 100 arrivals.
import sys

def patch(path, old, new):
    s = open(path).read()
    assert s.count(old) == 1, (path, old)
    open(path, "w").write(s.replace(old, new))

R = "crates/ferryx-rd/ferryx-rd-voice/src/"
off = len(sys.argv) > 1 and sys.argv[1] == "off"
patch(R + "decoder.rs",
      "        if self.loss.permille() > 0 || !self.jitter.is_clean() {\n            return;\n        }\n",
      "        let (spread_us, history) = self.jitter.spread();\n"
      "        let clean = self.loss.permille() == 0 && self.jitter.is_clean();\n"
      '        eprintln!("COLLAPSE clean={clean} spread_us={spread_us} history={history} loss={} buffered={}", self.loss.permille(), self.slots.len());\n'
      + ("        return;\n" if off else "        if !clean {\n            return;\n        }\n"))
patch(R + "jitter.rs",
      "    /// Every recent arrival was on time",
      "    pub(crate) fn spread(&self) -> (i64, usize) {\n"
      "        let fast = self.history.iter().min().copied().unwrap_or(0);\n"
      "        let slow = self.history.iter().max().copied().unwrap_or(0);\n"
      "        (slow - fast, self.history.len())\n"
      "    }\n\n"
      "    /// Every recent arrival was on time")
patch(R + "jitter.rs",
      "            self.history.pop_front();\n        }\n",
      "            self.history.pop_front();\n        }\n"
      "        static SEEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);\n"
      "        if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 100 == 99 {\n"
      "            let mut last: Vec<i64> = self.history.iter().rev().take(100).copied().collect();\n"
      "            last.sort_unstable();\n"
      '            eprintln!("ARRIVALS history={} spread_us={} last100_spread_us={} last100_p95_us={}", self.history.len(), self.spread().0, last[last.len() - 1] - last[0], last[last.len() * 95 / 100] - last[0]);\n'
      "        }\n")
