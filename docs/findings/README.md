# Findings: Phase 0 feasibility verdicts

One row per feasibility test. Fill in after running the matching run sheet in `docs/run-sheets/`. Verdict is one of: go, no-go, changed approach. The plan is revised where a test fails. Phase 0 acceptance: every row has a verdict, shown to the user, and both games still launch and play normally afterwards.

| ID | Feature | Run sheet | Status | Verdict (go / no-go / changed approach) | Date | Evidence |
|---|---|---|---|---|---|---|
| T1 | PresentMon with anti-cheat (EAC, Vanguard) | `presentmon-capture.md` | pending live verification | | | |
| T2 | Vibrance via NVAPI on the Dell | (probe, no sheet) | pending live verification | | | |
| T3 | Custom/stretched modes at 200 Hz | `fortnite-stretch.md`, `valorant-stretch.md` | pending live verification | | | |
| T4 | Fortnite stretch | `fortnite-stretch.md` | pending live verification | | | |
| T5a | Valorant supported stretch | `valorant-stretch.md` (Part 1) | pending live verification | | | |
| T5b | Valorant true stretch | `valorant-stretch.md` (Part 2) | pending live verification | | | |
| T6 | Job-object confinement of VS Code | `dev-load-abc.md` | pending live verification | | | |
| T7 | Process watching alongside anti-cheat | `presentmon-capture.md` (observe for warnings) | pending live verification | | | |
| T8 | Baseline A vs B and noise floor | `baseline-ab.md`, `dev-load-abc.md` | pending live verification | | | |
| P6 | Network baseline and SQM | `network-baseline.md` | pending live verification | | | |
| P7 | Final evening test (full end-to-end, report) | `final-evening-test.md` | pending live verification | | | |

## Notes
- Valorant true stretch (T5b) is not implemented until the user approves a measured result.
- Evidence column: link to the result files in `%LOCALAPPDATA%\p0und\results\`, screenshots, or the filled run sheet.
- Decision rule for performance claims: a tweak is kept only if its improvement exceeds the measured run-to-run noise.
