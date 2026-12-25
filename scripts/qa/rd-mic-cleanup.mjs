// What the microphone harnesses undo, however they end: network namespaces, detached daemons and
// PulseAudio modules all outlive the process that made them.

const SIGNALS = { SIGHUP: 129, SIGINT: 130, SIGTERM: 143 };

/**
 * Steps that run once, last added first, from `run()` or from a signal, which then ends the
 * process with its own exit code. A second signal of the same kind ends it at once.
 */
export function cleanupStack(report) {
  const steps = [];
  let running = null;
  let signalExit = null;

  const drain = async () => {
    // A pass that loses its devices leaves rejections nobody waits for; they must not end this.
    process.on("unhandledRejection", report);
    while (steps.length > 0) {
      const step = steps.pop();
      try {
        await step();
      } catch (error) {
        report(error);
      }
    }
    // Here and not after `run()`: the interrupted caller awaits the same promise and has an exit
    // code of its own.
    if (signalExit !== null) process.exit(signalExit);
  };
  // Deferred, so `running` is set before the first step: a step may call `add` or `run` itself.
  const run = () => (running ??= Promise.resolve().then(drain));

  for (const [signal, code] of Object.entries(SIGNALS)) {
    process.once(signal, () => {
      signalExit ??= code;
      void run();
    });
  }

  return {
    run,
    /** Once the steps run, a new one is still undone, and its caller stops here. */
    add(step) {
      steps.push(step);
      if (running) throw new Error("the run is being cleaned up");
    },
  };
}
