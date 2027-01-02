---
title: License FAQ
description: Ferryx is OSI open source under the MIT License for any company size, with separate trademark terms in TRADEMARK.md and historical notes for earlier releases.
---

Ferryx is open source under the OSI-approved [MIT License](https://github.com/Indosaram/ferryx/blob/main/LICENSE). The desktop application, headless CLI (`ferryx-cli`), mobile companion app, and self-hosted relay (`ferryx-relay`) are free to use, modify, redistribute, and self-host for individuals and organizations of any size.

:::caution[Not legal advice]
This page is not legal advice. The [`LICENSE`](https://github.com/Indosaram/ferryx/blob/main/LICENSE) and [`TRADEMARK.md`](https://github.com/Indosaram/ferryx/blob/main/TRADEMARK.md) files in the repository are the binding texts. If your case is unclear, read them directly or ask a lawyer.
:::

## MIT License (current releases)

Under the MIT License, permission is granted free of charge to any person obtaining a copy of the software to deal in it without restriction — including the rights to use, copy, modify, merge, publish, distribute, sublicense, and sell copies — provided the copyright notice and permission notice remain included in all copies or substantial portions of the software. The software is provided "as is", without warranty.

| Case | Allowed? | Governing text |
| :--- | :--- | :--- |
| Personal use, side projects, education, and non-profits | Yes, free | [MIT License](https://github.com/Indosaram/ferryx/blob/main/LICENSE) |
| Commercial and enterprise use at any company size | Yes, free | [MIT License](https://github.com/Indosaram/ferryx/blob/main/LICENSE) — no headcount or revenue cap |
| Consulting or contracting for a client of any size | Yes, free | [MIT License](https://github.com/Indosaram/ferryx/blob/main/LICENSE) |
| Running your own `ferryx-relay` server (`FERRYX_DEPLOYMENT_MODE=selfhost`) | Yes, free | [MIT License](https://github.com/Indosaram/ferryx/blob/main/LICENSE) |
| Modifying, redistributing, or bundling into a commercial product | Yes, with the copyright and MIT permission notice preserved | [MIT License](https://github.com/Indosaram/ferryx/blob/main/LICENSE) (use distinct branding per [TRADEMARK.md](https://github.com/Indosaram/ferryx/blob/main/TRADEMARK.md)) |
| Hosting a modified version or third-party relay service | Yes for the code, under distinct branding | [MIT License](https://github.com/Indosaram/ferryx/blob/main/LICENSE) + [TRADEMARK.md](https://github.com/Indosaram/ferryx/blob/main/TRADEMARK.md) |
| Using the "Ferryx" name, logo, or `ferryx.dev` / `relay.ferryx.dev` branding on forks or third-party services | Requires written permission | [TRADEMARK.md](https://github.com/Indosaram/ferryx/blob/main/TRADEMARK.md) |
| Contributions (pull requests) | Accepted under MIT inbound = outbound | [CONTRIBUTING.md](https://github.com/Indosaram/ferryx/blob/main/CONTRIBUTING.md) |

## Trademark Policy

The MIT License covers source code and does **not** grant trademark rights. The "Ferryx" name, logo, application icons, and official hosted service branding (`ferryx.dev` and `relay.ferryx.dev`) are governed separately by [`TRADEMARK.md`](https://github.com/Indosaram/ferryx/blob/main/TRADEMARK.md). Truthful nominative references (such as "based on Ferryx" or "compatible with Ferryx") are permitted, while forks, modified builds, and third-party hosted services must use a distinct name and logo.

## Hosted Service vs. Open-Source Software

All local features and the self-hosted relay are MIT open source with no account or subscription required. Optional paid plans on the [Pricing & Plans](/docs/pricing/) page cover the **official hosted managed relay network** operated at `relay.ferryx.dev`, pooled cloud machine capacity, and enterprise support/SSO — never a license fee for running the desktop app, CLI, mobile app, or your own relay.

## Third-Party Components

Certain absorbed crates and bundled libraries retain their own upstream licenses, including `crates/ferryx-browser-import` (MPL-2.0), `crates/keyferryx` / `crates/keyferryx-core` (Apache-2.0 OR MIT), and dynamically linked LGPL-2.1+ FFmpeg shared libraries in remote-desktop builds. See [`THIRD_PARTY_NOTICES.md`](https://github.com/Indosaram/ferryx/blob/main/THIRD_PARTY_NOTICES.md) and the CycloneDX SBOMs attached to each release.

## Historical Releases

Ferryx transitioned to the MIT License so individuals and teams of every size can adopt, audit, and self-host the project under standard OSI terms. Earlier releases remain available under the license file shipped in that release, and upgrading to a current release grants MIT terms:

- **Ferryx License 1.0 releases (late 2026):** Shipped under the source-available Ferryx License 1.0, which permitted free use for individuals, education, open-source work, non-profits, and Small Companies (fewer than 50 employees/contractors and under USD 5M annual revenue), while requiring a Team plan for work use at larger companies and forbidding commercial redistribution or third-party hosting.
- **SUL-1.0 releases (earlier 2026):** Shipped under the Sustainable Use License 1.0 (SUL-1.0), which allowed internal business and non-commercial use while limiting redistribution to free non-commercial distribution.

Check the `LICENSE` file included with any specific release tag to confirm the terms for that release.
