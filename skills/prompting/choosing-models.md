# Choosing models

Pick the first model from the category that fits and move onto a next one if we are running out of quota.

| Job | Model |
|---|---|
| Orchestrating agents | Opus high, Neon High |
| Deciding: taste, ideas, what deserves the user's attention | Opus high, Neon high |
| Implementing clear deterministic, pinned down work | Sol high, Opus Medium |
| Implementing complex or tasteful or unclear work |  Opus high, Neon high |
| Debugging and investigation | Sol high, Opus medium. When nothing works or the issue is complex: Neon high; Opus high is also fine as a second attempt |
| Writing for people | Opus, Neon |
| Research | Sol high, Opus medium |
| Ops and admin | Opus high, Sol high, Neon high |
| Measuring and benchmarking | Sol high, Sonnet high, Opus medium, Neon medium |
| Reviews | Per the reviewiter skill |
| Frontend design; video with fframes; SVGs; polished HTML pages and visualizations | Opus high. When Claude is out, these wait for it |
| The user's own Chrome | Sol medium |
| Computer use, the user's apps, including releases and store submissions | Sol high for complex ones, Sol medium or Haiku high for simpler ones |
| Mechanical work: collecting facts, cheap checks, plain automation | Haiku high, or Sol medium |

- **GPT** is lazy. Tell it to search everything, and verify its claims with checks rather than taking them on trust.
- **No reviewer by default:** the worker proves its work with the project's checks. Add a review only when a change is risky enough to need one.

## Quotas

Claude (Fable, Opus, Sonnet, Haiku), GPT (Sol, Astra) and Antigravity (Gemini: Neon/Hydrogen + separate 3P limits for Claude and GPT) each have their own limits.

- Spread concurrent work across the pools, so that one limit doesn't stop everything. T3 Code has info on all of them: run [scripts/pool-usage](scripts/pool-usage) from the prompting skill folder, which prints each provider's usage windows and reset times as JSON. When it fails, the agent running it fixes it right away.
- When a pool runs out, give queued work the matching model from another pool
- Claude applies the 5-hour session and overall weekly limits to all Claude models, plus a separate weekly Fable limit. When either overall window is at or near 100% used, no Claude model can be used until it resets; when the Fable one is, Fable can't be used.
- Antigravity applies the weekly limit first, then the 5-hour limit, each per model group. When either window of a group is at or near 100% used, that group's models can't be used until it resets.
