# CarPlay entitlement request: paste-ready text

> **Submitted 2026-11-28.** App Type `Voice-Based Conversational` only; that type shows no free-text
> fields, so the long answer below was not used. Confirmation heading: "Thank you for your
> submission." Requested as Indo Yoon (`freedom_zero@naver.com`, team `5DUM8WPB4C`). Re-submit at
> the same URL only if Apple asks for more detail or the request is declined.

> **Granted 2026-11-28** — Apple Developer Relations emailed "The entitlement for CarPlay Voice
> Based Conversation has been assigned to your account". Enabled on App ID `com.ferryx.mobile`
> (resource `7V22QM352Q`) at Certificates, Identifiers & Profiles → Identifiers → Ferryx →
> Capability Requests → `CARPLAY_VOICE_BASED_CONVERSATION` → Save → **Confirm** (the confirm
> dialog is required; Save alone does not persist). **Every existing provisioning profile for
> this App ID is now invalid** and must be regenerated before the next TestFlight upload.

Apple grants CarPlay support per app, not per developer account, and the grant comes in two
stages: **development** (device installs and the CarPlay Simulator) and **distribution**
(TestFlight and the App Store). A request that only receives the development grant can be
built and tested but cannot ship, so ask for distribution in the first message.

Submit at <https://developer.apple.com/contact/carplay>. Select the app type
**Voice-based conversational app** and agree to the CarPlay Entitlement Addendum.

## Fields

| Field | Value |
| --- | --- |
| App name | Ferryx |
| Bundle identifier | `com.ferryx.mobile` |
| Apple ID / team | the team that owns the App ID above |
| Requested entitlement | `com.apple.developer.carplay-voice-based-conversation` |
| Existing app? | Yes, shipping on the App Store; this adds a CarPlay surface to it |
| Distribution | **Request development *and* distribution (TestFlight + App Store)** |

## What the app does (short answer)

Ferryx is a remote control for coding agents running on the user's own computers. When an agent
stops to ask for permission, the request sits unanswered until the user looks at a screen. The
CarPlay surface reads that pending question aloud and lets the user approve, reject, or answer
by voice, so a driving user is not forced to pick up the phone.

## Why this fits the voice-based conversational category

- **Voice is the primary modality from launch.** Opening the app starts the conversation; no
  menu, no text entry.
- **No text or imagery in responses.** Prompts and answers are spoken. The only visual elements
  are Apple's own template chrome: a listening/speaking indicator and a short list of pending
  items by session name.
- **It answers requests and performs actions.** "Approve", "reject", and "skip" resolve a real
  pending permission on the user's machine.
- **It does not control the vehicle, the iPhone, or other apps.** No navigation, no media, no
  calls, no wake word.
- **It holds an audio session only while the conversation is active.**

## Long answer (paste into the free-text box)

> Ferryx is a developer tool: it connects a phone to coding agents (Claude Code, Codex, and
> similar CLIs) running on the user's own desktop machines. Those agents routinely stop and ask
> for a decision — run this command, push this branch, delete this file — and the work is
> blocked until someone answers.
>
> Today that answer requires looking at a screen. We want to move it to the car, where the user
> is unreachable for minutes at a time, using the voice-based conversational category.
>
> The CarPlay surface is deliberately minimal. On launch it speaks the highest-risk pending
> decision and listens. The user answers by voice ("approve", "reject", "tell it to use the
> staging database"), and the answer is delivered to the agent on their machine. Nothing is
> rendered as text or imagery in response to a query; the only visible elements are the voice
> control indicator and a list of pending items labelled by session. There is no navigation, no
> media playback, no vehicle or iPhone control, and no wake word — Siri remains the system
> assistant.
>
> We request `com.apple.developer.carplay-voice-based-conversation` for both development and
> distribution (TestFlight and the App Store). Our app is already on the App Store
> (bundle identifier com.ferryx.mobile); this is an additional surface for existing users, not a
> new product.
>
> Safety notes: an unanswered prompt expires and returns to the desktop after ten minutes, so a
> driver who ignores the car never leaves an agent blocked indefinitely. Destructive commands
> are spoken with their full target path before any approval is accepted. We hold an audio
> session only while a conversation is active and release it when the app leaves the screen.

## After approval

1. Certificates, Identifiers & Profiles → Identifiers → `com.ferryx.mobile` → Capabilities →
   enable **CarPlay Voice-Based Conversation** → Save.
2. Create a **new** App Store distribution profile. Existing profiles do not pick up a newly
   granted capability; this is the step that silently fails TestFlight builds.
3. Build with `FERRYX_CARPLAY=1 bun run --cwd mobile ios:init` (adds the entitlement, the scene
   manifest, and the scene delegate), then archive and upload.
4. In App Store Connect, open the processed build → **Entitlements** and confirm
   `com.apple.developer.carplay-voice-based-conversation` is present. If it is missing, the
   profile was not regenerated.

Until the grant arrives, keep the flag off. A build that claims the entitlement without it fails
to sign, which is why the patch is opt-in rather than always on.
