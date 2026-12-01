# Plan artifact template

Skills that produce implementation plans use this body structure. Populate every `[placeholder]`. Phase blocks repeat as needed.

**Project override.** On `git`/`obsidian`, if the project has `thoughts/shared/plan_template.md`, use it in place of the template below. Its body replaces this one, and when it opens with a YAML frontmatter block, every key in that block goes into the plan's frontmatter next to the required schema fields, with its placeholder filled in. Where a key is also a schema field, the project's placeholder says how to fill it. Without that file, or on `notion`/`anytype`, use the template below.

For `git`/`obsidian` backends, prepend YAML frontmatter with every required schema field (see `_thoughts/required-metadata.md`). For `notion`/`anytype`, schema fields ride as typed properties — do NOT duplicate them in the body.

````markdown
# [Feature/Task Name] Implementation Plan

## Overview

[Brief description of what we're implementing and why]

## Current State Analysis

[What exists now, what's missing, key constraints discovered]

## Desired End State

[A specification of the desired end state after this plan is complete, and how to verify it]

### Key Discoveries:
- [Important finding with file:line reference]
- [Pattern to follow]
- [Constraint to work within]

## What We're NOT Doing

[Explicitly list out-of-scope items to prevent scope creep]

## Implementation Approach

[High-level strategy and reasoning]

## Phase 1: [Descriptive Name]

### Overview
[What this phase accomplishes]

### Changes Required:

#### 1. [Component/File Group]
**File**: `path/to/file.ext`
**Changes**: [Summary of changes]

```[language]
// Specific code to add/modify
```

### Success Criteria:

#### Automated Verification:
- [ ] Migration applies cleanly: `make migrate`
- [ ] Unit tests pass: `make test-component`
- [ ] Type checking passes: `npm run typecheck`
- [ ] Linting passes: `make lint`
- [ ] Integration tests pass: `make test-integration`

#### Manual Verification:
- [ ] Feature works as expected in the UI — via [verify skill / app automation bridge]
- [ ] Performance is acceptable under load — via [script or container that applies the load]
- [ ] Edge case handling verified — via [how it is exercised]
- [ ] [Check an agent cannot exercise] (human): [hardware, subjective judgment, third-party credential, or irreversible action]

**Implementation Note**: After all automated verification passes, run each manual item not marked `(human)` and record its evidence, then pause for the human to confirm the `(human)` items and any that could not be run before proceeding to the next phase.

---

## Phase 2: [Descriptive Name]

[Similar structure with both automated and manual success criteria...]

---

## Testing Strategy

### Unit Tests:
- [What to test]
- [Key edge cases]

### Integration Tests:
- [End-to-end scenarios]

### Manual Testing Steps:
1. [Specific step to verify feature]
2. [Another verification step]
3. [Edge case to test manually]

## Performance Considerations

[Any performance implications or optimizations needed]

## Migration Notes

[If applicable, how to handle existing data/systems]

## References

- Original ticket: `[path or link to ticket]`
- Related research: `[path or link to research doc]`
- Similar implementation: `[file:line]`
````

## Success criteria rules

Always split criteria into two categories:

1. **Automated Verification** (runnable by execution agents): commands like `make test`, `cargo test`, `npm run lint`; file existence; compilation/type checking. Prefer `cargo` commands for Rust projects (`cargo check`, `cargo test`, `cargo clippy`, `cargo fmt --check`).
2. **Manual Verification** (verified on the real running surface, not by a command): UI/UX, performance under real load, edge cases that are hard to automate, user acceptance. Each item names how it is exercised. Mark one an agent truly cannot exercise `(human): <reason>`.

Do NOT leave open questions in the final plan. Every decision must be made before finalizing.
