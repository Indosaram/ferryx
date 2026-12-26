# Threat model: another machine's vault and phone approvals

Behavior is described in [AGENT_VAULT.md](AGENT_VAULT.md). This page lists what is trusted.

## Asking machine and holder

- The route needs a paired device token with machine scope and `Control`. The device id and attach key
  come from the holder's own device record, never from the request body.
- The part of the principal after `machine:<id>/` is the asking machine's claim. A grant for one agent
  there is really a grant for that machine.
- The relay carries ciphertext only. A run's value is also sealed to the asking machine's attach key
  and bound to the lease id.
- The asking machine checks that the approved program and digest are the ones it asked for, and hashes
  the program again before it starts it.
- Requests are never retried, because the first attempt may already have been carried out.
- An `exec` child on the asking machine holds the value in its environment while it runs. Root and
  same-user memory readers there can read it.

## Phone approvals

- A phone approves nothing until the owner accepted its key on the machine with OS presence. A paired
  device alone can only list and refuse requests.
- The signing key stays in the phone's biometric store. The native side takes the prompt's wording from
  the same text it signs, so web content cannot show one request and have another signed.
- An accepted, unlocked phone with working biometrics can approve anything this vault asks. Remove a
  lost phone from the list.

## Text from agents

Reasons, titles and suggested hosts come from the agent. They are shown as its words, with control
characters removed from OS prompts, and never decide where a value goes.
