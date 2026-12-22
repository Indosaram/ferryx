# Temporary, runner only: removes voice-processing stages named on the command line.
import re
import sys

p = "crates/ferryx-rd/ferryx-rd-render/src/voice.rs"
s = open(p).read()
for stage in sys.argv[1:]:
    s, n = re.subn(r"\n        " + stage + r": Some\(.*?\n        (?=\w+: Some|\.\.)", "\n        " + stage + ": None,\n        ", s, count=1, flags=re.S)
    assert n == 1, stage
open(p, "w").write(s)
