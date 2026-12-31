# Frozen G2 groups before measurement

All rows are normal supported targets, not empirical claims. No row may be removed after sampling; unsupported capability with evidence is separately reported as degraded while the original normal target retains its missing/unknown denominator. Minimum 20 valid attempts per row, positive and negative controls; safety evidence and zero thresholds as in measurement-contract.md. The initial eight live instances are two per version within one isolated project.

| Platform | CLI | Exact version | Capability | Scenario | Metric | Independent truth |
|---|---|---|---|---|---|---|
| macos-arm64 | codex | 0.172.0 | discovery | cold-start | cold | menu launch settlement + matching live CLI process |
| macos-arm64 | codex | 0.172.0 | screen | input-edit | active | independent input settlement and visible unsubmitted input |
| macos-arm64 | codex | 0.172.0 | screen | quiet-work | active | controlled held provider request plus same-pane submission |
| macos-arm64 | codex | 0.172.0 | native-or-screen | permission-wait | waiting | checked native permission prompt |
| macos-arm64 | codex | 0.172.0 | native-or-screen | input-wait | waiting | checked native input prompt |
| macos-arm64 | codex | 0.172.0 | native-or-screen | interrupt | active | settled manual interrupt and checked CLI response |
| macos-arm64 | codex | 0.172.0 | native-or-screen | failure-retry | active | controlled failure and checked CLI retry |
| macos-arm64 | kimi-code | 2.8.1 | discovery | cold-start | cold | menu launch settlement + matching live CLI process |
| macos-arm64 | kimi-code | 2.8.1 | screen | input-edit | active | independent input settlement and visible unsubmitted input |
| macos-arm64 | kimi-code | 2.8.1 | screen | quiet-work | active | controlled held provider request plus same-pane submission |
| macos-arm64 | kimi-code | 2.8.1 | native-or-screen | permission-wait | waiting | checked native permission prompt |
| macos-arm64 | kimi-code | 2.8.1 | native-or-screen | input-wait | waiting | checked native input prompt |
| macos-arm64 | kimi-code | 2.8.1 | native-or-screen | interrupt | active | settled manual interrupt and checked CLI response |
| macos-arm64 | kimi-code | 2.8.1 | native-or-screen | failure-retry | active | controlled failure and checked CLI retry |
| macos-arm64 | claude-code | 2.1.319 | discovery | cold-start | cold | menu launch settlement + matching live CLI process |
| macos-arm64 | claude-code | 2.1.319 | screen | input-edit | active | independent input settlement and visible unsubmitted input |
| macos-arm64 | claude-code | 2.1.319 | screen | quiet-work | active | controlled held provider request plus same-pane submission |
| macos-arm64 | claude-code | 2.1.319 | native-or-screen | permission-wait | waiting | checked native permission prompt |
| macos-arm64 | claude-code | 2.1.319 | native-or-screen | input-wait | waiting | checked native input prompt |
| macos-arm64 | claude-code | 2.1.319 | native-or-screen | interrupt | active | settled manual interrupt and checked CLI response |
| macos-arm64 | claude-code | 2.1.319 | native-or-screen | failure-retry | active | controlled failure and checked CLI retry |
| macos-arm64 | opencode | 1.19.5 | discovery | cold-start | cold | menu launch settlement + matching live CLI process |
| macos-arm64 | opencode | 1.19.5 | screen | input-edit | active | independent input settlement and visible unsubmitted input |
| macos-arm64 | opencode | 1.19.5 | screen | quiet-work | active | controlled held provider request plus same-pane submission |
| macos-arm64 | opencode | 1.19.5 | native-or-screen | permission-wait | waiting | checked native permission prompt |
| macos-arm64 | opencode | 1.19.5 | native-or-screen | input-wait | waiting | checked native input prompt |
| macos-arm64 | opencode | 1.19.5 | native-or-screen | interrupt | active | settled manual interrupt and checked CLI response |
| macos-arm64 | opencode | 1.19.5 | native-or-screen | failure-retry | active | controlled failure and checked CLI retry |

Projection conflict and subscription loss are separate injected diagnostic cases for each CLI and are not pooled with normal rows. Windows is a separate degraded platform until real evidence exists. Fixed clocks, percentiles, timeout and safety accounting remain in measurement-contract.md.

Frozen before first G2 sample; version inventory and failed desktop builds are not samples.
