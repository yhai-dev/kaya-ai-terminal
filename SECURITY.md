# Security Policy

## Reporting a Vulnerability

**Please do not open a public GitHub issue or pull request for security vulnerabilities.**

If you discover a security issue in Kaya (including privacy scrubbing/policy bypasses, secret handling, PTY/shell boundary issues, or updater verification issues), please report it privately via email to:

- **Security Contact:** `security@yhai.dev`

Please include as much of the following as possible:

- Affected component, version, and operating system
- Reproduction steps or a minimal proof of concept
- Expected vs. actual security impact

## Response Expectations

- We aim to acknowledge vulnerability reports within **3 business days**.
- We will coordinate disclosure timing with you once a fix is verified and published.
- Please allow reasonable time to investigate and patch before any public disclosure.

## Supported Versions

Security fixes are prioritized for the latest official release published on [GitHub Releases](https://github.com/yhai-dev/kaya-ai-terminal/releases) and the `main` branch.

## Privacy Architecture Reference

For details on Kaya's local secret scrubbing, output protection, and data boundaries, see [docs/PRIVACY.md](./docs/PRIVACY.md) ([English](./docs/PRIVACY.en.md)).
