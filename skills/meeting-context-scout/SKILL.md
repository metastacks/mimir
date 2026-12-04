---
name: meeting-context-scout
description: Retrieves and summarizes relevant context across Google Workspace (Calendar, Gmail, Docs Transcript tabs, Sheets), Granola MCP, Obsidian vaults, and slmrs persistent memory for the active conversation topic.
mimir:
  phase: mvp
  execution_mode: specialized_agent
  permission_tier: tier0_read
  voice_triggers:
    - "what context do we have on {query}"
    - "catch me up on {query}"
    - "what did we decide about {query}"
    - "check my notes on {query}"
  allowed_tools:
    - "connector:google-workspace"
    - "connector:granola"
    - "connector:obsidian"
    - "connector:slmrs"
---

# Meeting Context Scout

Scoped read-only retrieval sub-agent (`SPEC-10`, `SPEC-05`):
1. Query Granola first for recent meeting transcripts/notes; fall back to Google Docs `"Notes by Gemini"` (`includeTabsContent: true`, `Transcript` tab) when a Granola note is absent.
2. Query Obsidian local FTS5, Gmail, Google Sheets, and `slmrs` for `{query}` and active meeting attendees.
3. Return the top 1–3 highest-relevance `ContextItem` cards and a concise 2–3 bullet synthesis.
