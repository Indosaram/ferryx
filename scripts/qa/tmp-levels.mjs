import { readFileSync, writeFileSync } from "node:fs";
import { chirpTrain, db, readFloats, rms, wav } from "./rd-mic-signal.mjs";
const [mode, file, n] = process.argv.slice(2);
if (mode === "make") writeFileSync(file, wav(chirpTrain(3)));
else console.log(`levels ${file}: ` + readFloats(readFileSync(file), Number(n)).map((c) => `${c.length} frames ${db(rms(c)).toFixed(1)} dB`).join(" | "));
