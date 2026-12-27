# Standalone mail: provider verification package

Nothing here has been submitted, and no money has been spent.

| Document | Use |
| --- | --- |
| [data-flow.md](data-flow.md) | Every data item: where it goes, why, how long, how it is deleted |
| [scope-justifications.md](scope-justifications.md) | OAuth scopes, checked against source |
| [privacy-policy.md](privacy-policy.md) | Public privacy text |
| [store-disclosures.md](store-disclosures.md) | App Store and Google Play answers and review notes |
| [google-demo-script.md](google-demo-script.md) | Verification video script |
| [google-casa-question.md](google-casa-question.md) | Question to Google about the security assessment |
| [apple-entitlement-requests.md](apple-entitlement-requests.md) | Default mail app and notification filtering |

## Not done

| Item | Needs |
| --- | --- |
| Demo video and revocation recording | release-signed build, test Google account, device (owner) |
| Scope check and its test, mobile patch tests, site build | a test run; written, never run |
| Legal review and publishing the privacy text | owner |
| Google verification submission and CASA question | owner go-ahead; assessment cost if required |
| Apple entitlement requests | owner (Account Holder) |
| Default mail entitlement in the iOS build | Apple's grant, then a change to `mobile/scripts/ios-patches.mjs` |
| Privacy manifest inside the notification extension bundle | change to `mobile/scripts`; then check the App Store upload report |
| Calendar scope mismatch | product decision, see scope-justifications.md |
| Operator backup retention period, hosting log retention | owner |
