//! Pure branch-filter model for the find toolbar.
//!
//! The toolbar keeps a user-facing filter (all, HEAD, or a set of exact local
//! and remote branches plus glob patterns) and maps it to the shared v2
//! `GraphRequest` selection. Exact refs are carried as retained `ref_id`
//! identities; a short display label is never used as a fallback. Globs are
//! passed to core as `--glob` patterns, capped at sixteen.
//!
//! This module has no GPUI dependency so the selection, validation and summary
//! rules are unit-testable without a window.

use std::collections::{BTreeSet, HashMap};

use treering_core::git::NativeRef;
use treering_core::types::RefType;

use crate::app_state::GraphSelectionRequest;

/// A branch selection may not exceed the retained-request wire limit.
pub const MAX_SELECTED_REFS: usize = 64;
/// A glob filter may hold at most 16 patterns.
pub const MAX_BRANCH_GLOBS: usize = 16;

/// The three filter modes the toolbar exposes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilterMode {
    #[default]
    All,
    Head,
    Branches,
}

/// One selectable branch row, derived from the published native catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchRow {
    pub raw_name: Vec<u8>,
    pub label: String,
    pub kind: RefType,
    /// Retained request identity, when the published core result carries it.
    pub ref_id: Option<String>,
}

impl BranchRow {
    /// Stable debug selector for an option, independent of arbitrary bytes.
    pub fn selector(&self) -> String {
        format!(
            "find-branch-option-{}",
            String::from_utf8_lossy(&self.raw_name)
        )
    }
}

/// A validated glob string ready for the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobPattern {
    text: String,
    wire: String,
}

impl GlobPattern {
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The exact `refs/`-qualified pattern sent to core.
    pub fn wire(&self) -> &str {
        &self.wire
    }
}

/// Parse a user-entered glob. Empty and whitespace-only values are rejected so
/// an accidental Return cannot add a match-everything filter.
pub fn parse_glob(input: &str) -> Result<GlobPattern, String> {
    let value = input.trim();
    if value.is_empty() {
        return Err("Enter a pattern such as release/*".to_string());
    }
    if value.len() > 255 {
        return Err("A pattern must be 255 characters or fewer".to_string());
    }
    if value.starts_with('-') {
        return Err("A pattern cannot start with '-'".to_string());
    }
    if input.chars().any(char::is_control) {
        return Err("A pattern cannot contain control characters".to_string());
    }
    let mut chars = value.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\\' if chars.next().is_none() => return Err("A pattern cannot end with '\\'".into()),
            '[' => {
                if matches!(chars.peek(), Some('!' | '^')) {
                    chars.next();
                }
                // An initial ']' is literal; a POSIX class consumes its own ':]'.
                let mut has_item = chars.next_if_eq(&']').is_some();
                loop {
                    match chars.next() {
                        Some(']') if has_item => break,
                        Some('[') if chars.next_if_eq(&':').is_some() => {
                            let mut class = String::new();
                            while let Some(letter) = chars.next_if(char::is_ascii_lowercase) {
                                class.push(letter);
                            }
                            if !matches!(
                                class.as_str(),
                                "alnum"
                                    | "alpha"
                                    | "blank"
                                    | "cntrl"
                                    | "digit"
                                    | "graph"
                                    | "lower"
                                    | "print"
                                    | "punct"
                                    | "space"
                                    | "upper"
                                    | "xdigit"
                            ) || chars.next() != Some(':')
                                || chars.next() != Some(']')
                            {
                                return Err("Invalid POSIX character class in pattern".into());
                            }
                        }
                        Some('\\') if chars.next().is_some() => {}
                        Some('\\') | Some(']') | None => {
                            return Err("Unclosed bracket expression in pattern".into());
                        }
                        _ => {}
                    }
                    has_item = true;
                }
            }
            ']' => return Err("Unmatched ']' in pattern".into()),
            _ => {}
        }
    }
    let without_refs = value.strip_prefix("refs/").unwrap_or(value);
    let branch_relative = ["heads/", "remotes/", "tags/"]
        .iter()
        .find_map(|prefix| without_refs.strip_prefix(*prefix));
    let branch = branch_relative.unwrap_or(value);
    if branch.is_empty()
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.contains("//")
        || matches!(branch, "." | "..")
    {
        return Err("Enter a branch name or a pattern such as release/*".into());
    }
    // Git's --glob adds only `refs/`; an unqualified picker pattern means local branches.
    let wire = if value.starts_with("refs/") {
        value.to_owned()
    } else if branch_relative.is_some() {
        format!("refs/{value}")
    } else {
        format!("refs/heads/{value}")
    };
    if wire.len() > 255 {
        return Err("A pattern including its ref namespace must be 255 bytes or fewer".into());
    }
    Ok(GlobPattern {
        text: value.into(),
        wire,
    })
}

/// The complete filter state, independent of the rendered menu.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BranchFilter {
    pub mode: FilterMode,
    /// Exact raw ref names selected by the user.
    pub exact_raw: BTreeSet<Vec<u8>>,
    pub names: Vec<String>,
    pub globs: Vec<GlobPattern>,
}

impl BranchFilter {
    pub fn is_all(&self) -> bool {
        self.mode == FilterMode::All
    }

    pub fn is_head(&self) -> bool {
        self.mode == FilterMode::Head
    }

    /// All and HEAD replace the previous branch criteria.
    pub fn set_mode(&mut self, mode: FilterMode) {
        self.mode = mode;
        if matches!(mode, FilterMode::All | FilterMode::Head) {
            self.exact_raw.clear();
            self.names.clear();
            self.globs.clear();
        }
    }

    pub fn toggle_raw(&mut self, raw: &[u8]) -> Result<(), String> {
        if self.mode != FilterMode::Branches {
            self.mode = FilterMode::Branches;
        }
        if self.exact_raw.contains(raw) {
            self.exact_raw.remove(raw);
            if !self.has_criteria() {
                self.mode = FilterMode::All;
            }
            return Ok(());
        }
        if self.exact_raw.len() >= MAX_SELECTED_REFS {
            return Err(format!("Select at most {MAX_SELECTED_REFS} branches"));
        }
        self.exact_raw.insert(raw.to_vec());
        Ok(())
    }

    pub fn push_glob(&mut self, glob: GlobPattern) -> Result<(), String> {
        if self.globs.len() >= MAX_BRANCH_GLOBS {
            return Err(format!("Add at most {MAX_BRANCH_GLOBS} patterns"));
        }
        if self.globs.iter().any(|existing| existing.wire == glob.wire) {
            return Err("That pattern is already in the filter".to_string());
        }
        self.globs.push(glob);
        self.mode = FilterMode::Branches;
        Ok(())
    }

    pub fn remove_glob(&mut self, index: usize) {
        if index < self.globs.len() {
            self.globs.remove(index);
        }
        if !self.has_criteria() && self.mode == FilterMode::Branches {
            self.mode = FilterMode::All;
        }
    }

    /// True when the filter selects at least one exact ref or glob. A Branches
    /// mode with no criteria is invalid and must not be sent to core.
    pub fn has_criteria(&self) -> bool {
        !self.exact_raw.is_empty() || !self.names.is_empty() || !self.globs.is_empty()
    }

    /// The user-facing summary for the toggle chip.
    pub fn summary(&self) -> String {
        match self.mode {
            FilterMode::All => "All branches".to_string(),
            FilterMode::Head => "Current branch (HEAD)".to_string(),
            FilterMode::Branches => {
                let exact = self.exact_raw.len() + self.names.len();
                let globs = self.globs.len();
                match (exact, globs) {
                    (1, 0) => self.names.first().cloned().unwrap_or_else(|| {
                        String::from_utf8_lossy(self.exact_raw.first().unwrap()).into_owned()
                    }),
                    (0, 1) => self.globs[0].as_str().to_string(),
                    (0, _) => format!("{globs} patterns"),
                    (_, 0) => format!("{exact} branches"),
                    (_, _) => format!("{exact} branches + {globs} patterns"),
                }
            }
        }
    }

    /// Map the filter to the shared v2 selection. Exact refs require their
    /// retained `ref_id` from the published core result; a raw ref with no
    /// retained id is an error rather than a short-label fallback.
    pub fn selection(
        &self,
        ref_ids: &HashMap<Vec<u8>, String>,
    ) -> Result<GraphSelectionRequest, String> {
        match self.mode {
            FilterMode::All => Ok(GraphSelectionRequest::All),
            FilterMode::Head => Ok(GraphSelectionRequest::Head),
            FilterMode::Branches => {
                if !self.has_criteria() {
                    return Err("Select at least one branch or pattern".to_string());
                }
                let mut ids = Vec::with_capacity(self.exact_raw.len());
                for raw in &self.exact_raw {
                    let Some(id) = ref_ids.get(raw) else {
                        return Err(format!(
                            "The selected branch {} is no longer in this graph",
                            String::from_utf8_lossy(raw)
                        ));
                    };
                    ids.push(id.clone());
                }
                Ok(GraphSelectionRequest::Branches {
                    ref_ids: ids,
                    names: self.names.clone(),
                    globs: self.globs.iter().map(|glob| glob.wire.clone()).collect(),
                })
            }
        }
    }

    /// Replace the filter from an externally changed request. Returns false
    /// when the exact IDs cannot be resolved against the retained catalog.
    pub fn adopt_selection(
        &mut self,
        selection: &GraphSelectionRequest,
        ref_ids: &HashMap<String, Vec<u8>>,
    ) -> bool {
        match selection {
            GraphSelectionRequest::All => {
                self.set_mode(FilterMode::All);
                true
            }
            GraphSelectionRequest::Head => {
                self.set_mode(FilterMode::Head);
                true
            }
            GraphSelectionRequest::Branches {
                ref_ids: ids,
                names,
                globs,
            } => {
                let mut exact = BTreeSet::new();
                for id in ids {
                    let Some(raw) = ref_ids.get(id) else {
                        return false;
                    };
                    exact.insert(raw.clone());
                }
                if exact.is_empty() && names.is_empty() && globs.is_empty() {
                    return false;
                }
                self.mode = FilterMode::Branches;
                self.exact_raw = exact;
                self.names = names.clone();
                // External patterns already have wire semantics; don't reinterpret them.
                self.globs = globs
                    .iter()
                    .map(|wire| GlobPattern {
                        text: wire.clone(),
                        wire: wire.clone(),
                    })
                    .collect();
                true
            }
        }
    }

    pub fn same_criteria(&self, other: &Self) -> bool {
        self.mode == other.mode
            && self.exact_raw == other.exact_raw
            && self.names == other.names
            && self
                .globs
                .iter()
                .map(|glob| &glob.wire)
                .eq(other.globs.iter().map(|glob| &glob.wire))
    }

    pub fn is_checked(&self, raw: &[u8], catalog: &HashMap<Vec<u8>, String>) -> bool {
        self.exact_raw.contains(raw)
            || self
                .names
                .iter()
                .any(|name| named_ref(name, catalog) == Some(raw))
    }

    pub fn toggle_choice(
        &mut self,
        raw: &[u8],
        catalog: &HashMap<Vec<u8>, String>,
    ) -> Result<(), String> {
        let before = self.names.len();
        self.names
            .retain(|name| named_ref(name, catalog) != Some(raw));
        if before == self.names.len() || self.exact_raw.contains(raw) {
            self.toggle_raw(raw)?;
        } else if !self.has_criteria() {
            self.mode = FilterMode::All;
        }
        Ok(())
    }
}

fn named_ref<'a>(name: &str, catalog: &'a HashMap<Vec<u8>, String>) -> Option<&'a [u8]> {
    // Match core's name lookup: prefer a local branch to a same-named remote.
    ["refs/heads/", "refs/remotes/"]
        .into_iter()
        .find_map(|prefix| {
            catalog
                .get_key_value(format!("{prefix}{name}").as_bytes())
                .map(|(raw, _)| raw.as_slice())
        })
}

/// The exact local branch and remote branch rows the toolbar lists. Hidden
/// remote or tag history is not offered, matching the graph's roots.
pub fn branch_rows(
    refs: &[NativeRef],
    show_remote_branches: bool,
    ref_ids: &std::collections::HashMap<Vec<u8>, String>,
) -> Vec<BranchRow> {
    let mut rows: Vec<BranchRow> = refs
        .iter()
        .filter(|reference| {
            reference.symbolic_target.is_none()
                && match reference.kind {
                    RefType::Head => true,
                    RefType::Remote => show_remote_branches,
                    RefType::Tag => false,
                }
        })
        .map(|reference| BranchRow {
            raw_name: reference.raw_name.clone(),
            label: reference.name.clone(),
            kind: reference.kind,
            ref_id: ref_ids.get(&reference.raw_name).cloned(),
        })
        .collect();
    rows.sort_by(|left, right| {
        let rank = |kind: RefType| match kind {
            RefType::Head => 0,
            RefType::Remote => 1,
            RefType::Tag => 2,
        };
        rank(left.kind)
            .cmp(&rank(right.kind))
            .then_with(|| left.raw_name.cmp(&right.raw_name))
    });
    rows
}

/// Filter rows by a case-insensitive substring of the display label or full
/// raw ref name. An empty search keeps every row.
pub fn matching_rows(rows: &[BranchRow], search: &str) -> Vec<BranchRow> {
    let needle = search.trim().to_lowercase();
    rows.iter()
        .filter(|row| {
            needle.is_empty()
                || row.label.to_lowercase().contains(&needle)
                || String::from_utf8_lossy(&row.raw_name)
                    .to_lowercase()
                    .contains(&needle)
        })
        .cloned()
        .collect()
}

/// Total pages for a paged list. One page is always reported so the toolbar
/// can render a bounded menu for an empty catalog.
pub fn page_count(items: usize) -> usize {
    items.div_ceil(BRANCH_PAGE_SIZE).max(1)
}

/// Clamp a requested page index to the available pages.
pub fn clamp_page(page: usize, items: usize) -> usize {
    page.min(page_count(items).saturating_sub(1))
}

/// The visible page slice for a paged branch list.
pub fn page_slice<'a>(rows: &'a [BranchRow], page: usize) -> &'a [BranchRow] {
    let page = clamp_page(page, rows.len());
    let start = (page * BRANCH_PAGE_SIZE).min(rows.len());
    let end = (start + BRANCH_PAGE_SIZE).min(rows.len());
    &rows[start..end]
}

pub const BRANCH_PAGE_SIZE: usize = 12;
