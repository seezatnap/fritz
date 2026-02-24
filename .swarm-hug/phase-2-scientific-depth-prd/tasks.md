# Tasks

## Core Math Engine

- [ ] (#1) Refactor expression evaluation to a function registry architecture (token mapping, arity, validation hooks, and execution handlers) so new scientific operations can be added without parser rewrites [5 pts]
- [ ] (#2) Implement the precision policy with high-precision intermediate math and configurable significant-digit display settings, exposing a unified precision configuration used by evaluator and UI [5 pts] (blocked by #1)
- [ ] (#3) Add angle mode support (`DEG`, `RAD`, `GRAD`) with conversion utilities in the evaluator and immediate recomputation behavior for trig-dependent results [5 pts] (blocked by #1)
- [ ] (#4) Implement inverse trig functions (`asin`, `acos`, `atan`) in the registry with correct domain handling and angle-mode-aware output behavior [5 pts] (blocked by #1, #3)
- [ ] (#5) Implement hyperbolic and exponential/power functions (`sinh`, `cosh`, `tanh`, `exp`, `10^x`, `x^y`) with precision-safe evaluation paths [5 pts] (blocked by #1, #2)
- [ ] (#6) Implement combinatorics and constants support (`nPr`, `nCr`, factorial with integer guardrails; `pi`, `e`, `phi`, `c`, `G`) including invalid-input handling [5 pts] (blocked by #1, #2)
- [ ] (#7) Build smart result formatting with decimal/scientific auto-switching and engineering notation option, integrated with significant-digit settings and rounding/truncation state [5 pts] (blocked by #2)
- [ ] (#8) Implement explain-mode computation output for the latest result, including parsed expression tree and step-by-step evaluation trace generation [5 pts] (blocked by #1, #2)

## Persistence & Data Model

- [ ] (#9) Introduce a versioned persistence schema with migration logic for calculator settings, history, and memory data across app upgrades [5 pts]
- [ ] (#10) Extend history storage to 100 entries and add searchable/filterable query support plus expression reuse payloads [5 pts] (blocked by #9)
- [ ] (#11) Implement memory persistence model for `M+`, `M-`, `MR`, `MC` and four named memory slots, including reset behavior across sessions [5 pts] (blocked by #9)

## Frontend UX

- [ ] (#12) Build a compact scientific panel containing new functions/constants with responsive collapse behavior for small screens, and make scientific mode default-capable in the main calculator UI [5 pts] (blocked by #4, #5, #6)
- [ ] (#13) Add top-bar mode pills for angle and precision controls with instant edit behavior and immediate trig result updates on mode switch [5 pts] (blocked by #2, #3)
- [ ] (#14) Add visual UI indication when displayed output is rounded or truncated, wired to formatter/evaluator rounding state [5 pts] (blocked by #7, #13)
- [ ] (#15) Implement history drawer UI with instant search/filter and one-tap reuse-expression insertion into the active input [5 pts] (blocked by #10)
- [ ] (#16) Implement memory controls UI for `M+`, `M-`, `MR`, `MC` and named-slot management/reset flows [5 pts] (blocked by #11)
- [ ] (#17) Add explain-mode toggle and result panel rendering for expression tree + evaluation steps, and expose formatter mode controls including engineering notation in the same settings workflow [5 pts] (blocked by #7, #8)

## Quality, Validation & Handoff

- [ ] (#18) Build a trusted-calculator reference matrix and add at least 30 new automated tests focused on scientific functions, precision policy, and notation formatting behavior [5 pts] (blocked by #4, #5, #6, #7)
- [ ] (#19) Add integration/regression coverage for immediate `DEG/RAD/GRAD` updates, history reuse flow, and memory slot persistence/reset; document precision/formatting behavior for users and define Phase 3 plotting integration interfaces [5 pts] (blocked by #12, #13, #14, #15, #16, #17, #18)
