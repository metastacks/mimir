---
name: show-me-web-search
description: Opens the user's local browser to Google Search results when asked to "show me", "look up", "search google for", or "google" a topic, product, error, or concept during a conversation or meeting.
mimir:
  phase: mvp
  execution_mode: fast_action
  permission_tier: tier1_local_open
  voice_triggers:
    - "show me {query}"
    - "search for {query}"
    - "look up {query}"
    - "google {query}"
    - "search google for {query}"
    - "pull up search results for {query}"
  allowed_tools:
    - "builtin:open_url"
---

# Show Me (Web Search)

When the user asks Mimir to show or look up a general topic on the web:
1. Extract the concise search query `{query}` from the spoken or typed request, resolving pronouns from the Hot Sliding Window when needed.
2. Verify `{query}` contains zero `[REDACTED:*]` markers (`SPEC-11`).
3. Construct `https://www.google.com/search?q=<url_encoded_query>` and open it in the user's local browser via `PolicyGate`.
4. Emit a `SkillCompleted` summary card in the Popover HUD.
