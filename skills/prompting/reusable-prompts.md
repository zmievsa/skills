# Reusable prompts

## First: should this be a prompt change?

Put each fix on the highest layer of Poteto's pyramid that can hold it: **architecture/types > static analysis/checks > rules/automated review > skills/prompts**. Many failures belong in structure, tooling/interfaces, or removing conflicting instructions rather than new prompt prose. For hooks and guardrails, false positives are usually worse than false negatives.

The goal of guardrails and hooks for smart models most of the time is to nudge/remind them of things, not to hard stop or overly constrain them.

## Writing and editing

- **Don't overfit to the triggering case.** State the general principle, not a list of instances or task specifics (a list reads as the full scope). Add an example only if the principle would be misread without it.
- **Edit or remove before adding.** Check whether an existing line already covers or contradicts the change.
- **Preserve user-written text.** Leave untouched lines the user wrote word for word, even if you'd phrase them differently.
- **One rule, one place.** Link to another skill or rule instead of copying it, and don't restate instructions the reader already has loaded.
- **Progressive disclosure.** Keep always-loaded files short; move details needed only in some cases into linked files beside them.
- **Write only the exits you want.** Agents take every escape hatch offered; say what to try first.
- **Proving a change.** Prefer the shorter, more abstract wording unless a longer one measurably beats it. You may propose A/B testing (`prompt-ab-test`), but run it only with user approval.

## Skills

- **`description`:** Say only when to load it, in two sentences at most. Start auto-loaded skills with `Use when…` or `Use before…`; write manual-only descriptions for the user.
- **Harness:** When creating a skill and the target harness(es) aren't clear, ask the user.
- **Repo-local skills:** Claude Code ignores `.agents/skills/` and only loads `.claude/skills/`. Always symlink repo-local `.agents/skills/<name>` into `.claude/skills/<name>`, and add a one-line conditional pointer in `AGENTS.md` when Haiku-tier models must reliably trigger the skill.
