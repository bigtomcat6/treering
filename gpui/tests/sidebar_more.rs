# T13 — Sidebar organization

Scope: `gpui/src/features/project_tree/**` and the new headless test target
`gpui/tests/sidebar_more.rs`. AppState, view, graph, actions and core contracts
are unchanged.

## Behavior

- Search: a sidebar query filters projects and repositories by case-insensitive
  name and path substring; Escape clears the query and restores the full tree.
- Project order: drag a project row, or Alt+Up/Alt+Down on the focused project,
  and the order is persisted through `reorder_projects`.
- Repository order: each project stores its own Manual / Name / Full path sort;
  Manual persists a repository order through `reorder_projects` with the
  project id.
- Hide and restore: a repository context action hides it, hidden rows collapse
  into a per-project "Hidden (N)" group, and Restore brings a repository back.
  Hidden repositories still cannot be opened.
- Alias: "Rename…" edits the display name only. Emptying the field restores the
  original folder name; on-disk repositories are untouched.
- Keyboard: Up/Down move between visible rows, Right/Left expand or collapse a
  project, Enter opens the selected repository.

## Tests

`gpui/tests/sidebar_more.rs` covers search, both order levels (drag and
keyboard, surviving a restart), Name/Full path sorting, hide/restore with the
open guard, alias set/clear, keyboard navigation, and a fresh-HOME environment.
