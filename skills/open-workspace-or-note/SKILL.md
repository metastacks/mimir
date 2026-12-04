---
name: open-workspace-or-note
description: Finds and opens a specific Google Sheet, Google Doc, Gmail thread, or Obsidian note referenced in conversation when the user says "open", "pull up", or "bring up".
mimir:
  phase: mvp
  execution_mode: fast_action
  permission_tier: tier1_local_open
  voice_triggers:
    - "open {query}"
    - "pull up {query}"
    - "bring up {query}"
    - "find and open {query}"
  allowed_tools:
    - "connector:google-workspace"
    - "connector:obsidian"
    - "connector:granola"
    - "builtin:open_url"
    - "builtin:open_file"
    - "builtin:ask_user"
---

# Open Workspace Document or Obsidian Note

1. Search configured read-only connectors (`google-workspace` crate, Obsidian local FTS5, Granola) for `{query}`.
2. If a single high-confidence item matches, invoke `OpenUrl` or `OpenFile` (`obsidian://` deep link when inside an Obsidian vault).
3. If multiple candidates match, present a non-focus-stealing `AskUser` picker box with up to 4 buttons.
