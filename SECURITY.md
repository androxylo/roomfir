# Security Policy

## Supported Versions

Only the latest release on `main` receives fixes.

## Reporting a Vulnerability

Please report security issues privately through GitHub Security Advisories at
<https://github.com/androxylo/roomfir/security/advisories/new> instead of opening a public issue.

## Verifying Downloads

Release binaries are **not Authenticode code-signed**. Verify against `SHA256SUMS` from the same GitHub Release:

```powershell
# Windows
$h = (Get-FileHash .\roomfir-vX.Y.Z-win-x64.zip -Algorithm SHA256).Hash.ToLower()
Select-String -Path .\SHA256SUMS -Pattern $h -SimpleMatch
gh attestation verify .\roomfir-vX.Y.Z-win-x64.zip -R androxylo/roomfir
```

See [Windows warnings (unsigned app)](README.md#windows-warnings-unsigned-app) for SmartScreen and Smart App Control details.

## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io/), certificate by [SignPath Foundation](https://signpath.org/) (onboarding in progress; releases before onboarding completes remain unsigned).

| Role | Maintainer |
|---|---|
| Author / Committer | `androxylo` |
| Reviewer | `androxylo` |
| Approver | `androxylo` |

- **Build provenance:** Release binaries are built exclusively by GitHub Actions on GitHub-hosted runners from public git tags; each signing request is manually approved.
- **Privacy:** `roomfir` is strictly local/offline and sends no telemetry or network requests.
