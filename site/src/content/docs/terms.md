---
title: Ferryx Terms of Service
description: "The terms that govern use of the Ferryx desktop application, the ferryx.dev website, and the hosted relay and account service, with links to the binding license and privacy declaration."
lastUpdated: 2026-12-19
prev: false
next: false
---

These terms govern your use of the Ferryx desktop application, the `ferryx.dev` website, and the hosted relay and account service. They are a summary, not a replacement for the binding documents: the [`LICENSE`](https://github.com/Indosaram/ferryx/blob/main/LICENSE) file controls the software, and the [Privacy declaration](/privacy/) describes how data is handled.

## The software license

Ferryx is open source under the [MIT License](https://github.com/Indosaram/ferryx/blob/main/LICENSE). What you may do with the software is decided by that license, not by this page. The [License FAQ](/docs/license/) summarizes common situations and historical releases.

- Personal, commercial, and enterprise use of the desktop app, CLI, mobile app, and self-hosted relay is free under the MIT License for organizations of any size.
- The MIT License covers source code only; the Ferryx name, logo, and official hosted service branding (`ferryx.dev` and `relay.ferryx.dev`) are covered separately by [`TRADEMARK.md`](https://github.com/Indosaram/ferryx/blob/main/TRADEMARK.md).
- The `LICENSE` file is the binding text for current releases. Earlier releases remain under the license they shipped with.

## The hosted relay and account service

The relay and account service connects your devices when you enable remote access in Relay mode.

- **Accounts.** You sign in with an email address and a one-time code. You are responsible for the devices you pair and for revoking access you no longer want, through the desktop settings or the pairing API described in the [Privacy declaration](/privacy/).
- **Acceptable use.** Do not use the relay to break into systems you do not own or are not authorized to operate, to disrupt the service, or to route traffic for unlawful activity. The relay relays your terminal sessions between your own devices; it is not a general-purpose proxy or VPN.
- **Availability.** The hosted relay is provided on a best-effort basis. Self-hosting the relay is supported and described in the [self-hosted relay guide](/docs/self-hosted-relay/) if you need to control availability yourself.
- **Termination.** You can stop using the service at any time by turning the gateway off and revoking paired devices. We may suspend relay access that violates these terms.

## Data and privacy

What the desktop app, the website, and the relay and account service store and transmit is itemized in the [Privacy declaration](/privacy/), with retention for each item. The desktop app sends no telemetry. Website analytics on `ferryx.dev` run only after you opt in and can be withdrawn at any time.

## Third-party sign-in

Ferryx can sign in to third-party mail and calendar providers (Google, Microsoft) using OAuth. When you connect such an account, the provider's own terms and privacy policy apply to that account, and access tokens are stored on your own machine as described in the [Privacy declaration](/privacy/). Ferryx's use and transfer of information received from Google APIs adheres to the [Google API Services User Data Policy](https://developers.google.com/terms/api-services-user-data-policy), including the Limited Use requirements.

## Changes

These terms may be updated as the product changes. The current version is always published on this page with its revision date. The `LICENSE` file in the repository remains the binding text for the software itself.

## Contact

Questions about these terms, the license, or the relay and account service can be sent through the channel listed in `SECURITY.md` in the source repository.
