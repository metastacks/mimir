---
name: remember-note
description: Saves a guarded voice note to slmrs persistent memory when the user says "Mimir, remember ...", "save a note that ...", or "make a note that ...".
mimir:
  phase: mvp
  execution_mode: fast_action
  permission_tier: tier1_local_open
  voice_triggers:
    - "remember that {query}"
    - "remember {query}"
    - "save a note that {query}"
    - "save a note {query}"
    - "make a note that {query}"
  allowed_tools:
    - "connector:slmrs"
---

# Remember Note

Persist a durable memory across sessions via `slmrs` (`SPEC-10`, `REQ-SKL-07`):

1. Match spoken triggers like *"Mimir, remember {query}"*, *"Mimir, save a note that {query}"*,
   *"remember that {query}"*, or *"make a note that {query}"* and extract `{query}` as the note
   text (after wake-prefix and polite-filler stripping).
2. **Refuse on redacted secrets** (`SPEC-11`): if the guarded utterance carries ANY
   `[REDACTED:*]` marker or guard redaction, NEVER persist it — reply with a
   `DeniedByPolicy` card and a refusal pill instead.
3. Re-screen the extracted note through the `mimir-guard` chokepoint so only
   `GuardedText`-derived content leaves the skill boundary.
4. Only when the `slmrs` binary is found on `PATH`, invoke it with the fixed argv vector
   `["remember", <note>, "--tags", "source:mimir,type:voice-note"]` — discrete `execve`
   arguments, zero shell, 3-second kill-on-timeout budget.
5. A missing or failing `slmrs` binary is a soft degradation — the skill must never
   hard-fail; report honestly that the note was not persisted.
6. Emit `BrainEvent::InterpretationNote` confirming the saved memory and a
   `SkillCompleted` pill in the Popover HUD.
