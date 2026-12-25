# Remote Desktop microphone: known issues (2026-12-25)

State of `main` at `b32cd21c8`. The viewer's microphone reaches applications on Linux and macOS
hosts as "Ferryx Microphone". This page lists what is still wrong, missing or untested, and the
open points of the PIN pairing removal that landed with it.

"Older" marks problems that were on `main` before the microphone work. The app checks below ran on
builds of `e11c865d2` unless stated otherwise, on CI runners and a macOS VM with virtual audio
devices, never with real audio hardware.

## Missed targets

### 1. Delay stays higher after a network spike

After a jitter spike the delay should return to its earlier level. In five runs on `0554799f4`,
one passed, two kept 20 to 30 ms of extra delay and two gave no measurement. The voice code has not
changed since. This is the one reason the final fidelity review was not approved.

### 2. Direct delay is about 58 ms, the target is 40 ms

| Path | p50 | p95 | Target |
|---|---|---|---|
| Linux, direct, two runs | 57.8 / 58.4 ms | 67.8 / 58.4 ms | 40 / 70 ms |
| macOS, viewer and host on one VM (`0554799f4`) | 71.9 ms | not listed | 40 / 70 ms |

Where the time goes: echo cancellation, noise suppression and Opus look-ahead cost a fixed 17.5 ms.
The jitter buffer holds about 18 to 24 ms and the virtual microphone's ring 3 to 17 ms.

Already tried, not merged:

- `fix/rd-latency-step` removes two standing surpluses, one after a pause in speech and one in the
  ring. An early version brought direct p50 from 55.8 to 47.8 ms. Review rejected it because quiet
  words lost their first frame and concealment rose under jitter. Later versions fixed that, but
  they save time only on a clean link and were never measured end to end.
- `fix/rd-latency-step-ring` contains only the ring part. In a simulation, draining the ring to
  1 ms raised underruns from 2.8 to 6.8 per minute. Keeping 10 ms avoided that, but gives up most of
  the gain.

Next step: measure the recovery after a spike per stage before changing the buffer again.

## Not available

### 3. No microphone on Windows hosts

The driver is written, but Windows loads it only with an EV code signing certificate and Microsoft's
signature. Windows works as a viewer. The host switch and the Store notice still promise a
microphone on Windows (`RemoteDesktopHostSection.tsx`, `remote_desktop_host_mic.rs`).

## Speech and echo

4. **Noise-gated microphones lose early speech.** A microphone that sends exact digital silence
   between sounds can lose speech for 10 to 20 s after it is turned on while the host plays sound.
   With a normal noise floor 97% of the words arrive in the first 20 s. `fix/rd-mic-gated` helps
   soft gates but makes hard cuts at -40 dBFS or louder worse. Before it can go in it needs stored
   results for the exact commit, gates between -45 and -30 dBFS, and no worse first sentence.
5. **The first half second can be cut** when someone already talks while turning the microphone on,
   and single words in the first 5 s may be clipped. A noisy microphone gains nothing from the
   start-up fix.
6. **About 1 s of echo** can leak when speakers become audible after a quiet start.
7. **Speech at 1280x720 on Windows was damaged** on an overloaded two-core test machine. The test
   host is the likely cause; a viewer fault is not excluded.
8. On macOS the microphone turns off without a notice after the audio service restarts. One click
   turns it on again.
9. The Linux input list shows ALSA names, not the PipeWire microphones.
10. Host sound that arrives while the viewer's first output opens is dropped.

## Interface

11. After a refused microphone permission the reason is only in a tooltip and the Details panel.
12. The host's tray line and notification need the desktop app. With only the background service the
    owner sees nothing.
13. Outside Remote Desktop mode nothing shows that the microphone is on.
14. It is undecided whether the microphone should turn off when the computer wakes from sleep.
15. Windows does not say when a restart is needed after a driver change.
16. The Details panel names the canvas path instead of the native one while it is open.
17. Toolbar buttons can still move once at connect, because the status text, host name and
    connection badge change. In a narrow pane they may wrap.
18. The reason why a host ended the session is neither shown nor logged.
19. macOS may ask for the microphone on connect when the output device also has inputs (older).

## Rare, or only under a fault

20. The Linux host starts `hyprctl` and `xrandr` on the session thread without a time limit. A
    hanging command stops input and microphone for that session. Fix: a limit of about 2 s (older).
21. Repeated coreaudiod restarts can silence host sound for up to about 50 s. A call that never
    returns blocks all sessions without a log line and may keep the recording sign on.
22. While the viewer's audio service hangs, choosing an output device by hand hangs too.
23. The macOS driver install can wait without a message when coreaudiod is stuck. Two installs at
    once can lose the default input device.
24. A panic in the mixer thread or the driver probe stops the host microphone until a restart.
25. A granted guest can toggle the microphone quickly and flood the owner with notifications.
26. A revoke writes the settings before it reaches the worker, so a failed write delays it.
27. On Windows a revoke can fail when a dead worker's port was reused.
28. A connect sent just before a reload can leave a hidden session, with the microphone off.
29. A failed host sink tells the viewer to ask for permission first.
30. Mouse traffic can push out microphone frames during a stall.
31. On X11 hosts capture and input share one lock, and an X error can end the daemon (partly older).
32. The canvas can show an old last picture behind a menu, and the Fifo display mode can make a
    resize wait for about one refresh.
33. A dead host audio callback looks normal in the delay readout; it needs a log line.
34. A stuck device close adds one waiting thread per retry, and a TLS retry has no deadline.

## Older problems found on the way

35. After its page process dies, the app stays blank on Linux and on an error page on Windows
    (`webview_recovery/linux.rs`, `webview_recovery/windows.rs`).
36. Uninstalling on Windows leaves the daemon and its scheduled task.
37. A Windows session ended once with socket error 997. Several calls end in the same message; name
    the failing call first.
38. "Update available" and other corner messages are hidden behind the video off macOS
    (`RemoteDesktopPane.tsx`).
39. The NVIDIA host stall is fixed, but the crash behind it was never reproduced. AMD and Intel are
    untested.
40. The viewer listed an online host as offline in 1 of 20 runs. Cause and age are unknown.
41. The Windows close button was ignored once after a reload. Cause and age are unknown.
42. A macOS host without Accessibility permission drops input silently.
43. Direct pairing to a desktop host's own address could not open remote desktop in tests without a
    shim.
44. A slow receiver on a shared relay connection can pause it for up to 5 s (`relay_mux.rs`).
45. Removing the deb leaves the `ferryx` group.

## Remote access and PIN removal

46. If a mode switch and its rollback both fail, remote access stays off until the next click or
    daemon start, and Settings keeps the old status.
47. A daemon that has already handed over can briefly take the gateway port during a switch.
48. A slow switch can come close to the desktop's 15 s request limit, which would show an error
    although it worked.
49. Turning remote access off while the config cannot be saved works only until the next daemon
    start (older).
50. Deleting a worktree together with its branch through the gateway returns an error and keeps the
    branch, and the desktop client cannot read the gateway's worktree status (older).
51. The QA scripts converted from PIN to account pairing were checked for syntax only, and
    `perf-gate.mjs` baselines from before the change are not comparable.

## Not tested

- Real microphones, headsets, speakers, room echo, and two separate machines.
- The packaged app with the commits after `e11c865d2`: PIN removal, toolbar width and end text.
- Real calls in Zoom, Meet or Discord; the Store edition; desktop Windows 11.
- Unplugging a real device, sleep, long display sleep on a macOS host.
- macOS on a poor network, a macOS viewer with a Linux host, and old and new macOS versions together.
- Driver update from an older version, clicks under packet loss, a real Tailscale network.
- Viewer sound after an audio service restart on Windows.
- Echo loss in a running app since the echo canceller changed; hiding the video on Wayland.

## Tests, build and release

- Red on `main`: 15 UI tests in `ui/src/remote`, UI test type errors, five `keeper_adopt` and three
  `identity_admission_tests`, `machine_worktree_http_contract`, and on Windows
  `direct_transport_loss_falls_back_to_relay_once`.
- `a_dead_audio_output_is_reopened_while_video_goes_on` failed once on Windows and passed 8 of 8
  repeats.
- The page hooks, the macOS sound recovery wiring and the end text have no tests. The X11 window
  test and the macOS bleed tests are ignored in the normal gate.
- A release can miss the macOS driver with only a log line, and the bundle check does not pin the
  signing team.
- The Windows build breaks if `CXXFLAGS_x86_64_pc_windows_msvc` is already set.
- Abseil is downloaded during the build, the WebRTC wrapper comes from a fork, and the runbook
  misses the driver catalog check.

Branches kept for later work: `fix/rd-latency-step`, `fix/rd-latency-step-ring`, `fix/rd-mic-gated`.
