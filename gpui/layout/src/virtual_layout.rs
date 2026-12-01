//! Fixed-row virtual layout with one real inline insertion, ported from
//! the reference TypeScript virtual-layout implementation.
//!
//! The insertion occupies exactly one gap after `after_index`: rows at or before
//! that index keep their original top, every later row moves down by `height`
//! once, and the inserted content is placed between them. All coordinates derive
//! from the same functions so a row, the insertion and the graph projection
//! cannot disagree.

use serde::{Deserialize, Serialize};

use crate::Span;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineInsertion {
    pub after_index: i64,
    pub height: f64,
}

/// The usable insertion, or `None` when the gap is absent/invalid for the row count.
pub fn active_insertion(
    count: usize,
    insertion: Option<&InlineInsertion>,
) -> Option<InlineInsertion> {
    let insertion = insertion?;
    if !insertion.height.is_finite() {
        return None;
    }
    if insertion.after_index < 0
        || (insertion.after_index as u64) >= count as u64
        || insertion.height <= 0.0
    {
        return None;
    }
    Some(*insertion)
}

fn valid_offset(insertion: Option<&InlineInsertion>) -> Option<InlineInsertion> {
    let insertion = insertion?;
    if !insertion.height.is_finite() || insertion.height <= 0.0 || insertion.after_index < 0 {
        return None;
    }
    Some(*insertion)
}

/// Top of row `index` in pixels: `index * row_height`, plus the single insertion
/// height once the row lies after `after_index`.
pub fn row_top(index: usize, row_height: f64, insertion: Option<&InlineInsertion>) -> f64 {
    let Some(insertion) = valid_offset(insertion) else {
        return index as f64 * row_height;
    };
    index as f64 * row_height
        + if index as i64 > insertion.after_index {
            insertion.height
        } else {
            0.0
        }
}

/// Scroll content height: every row plus the insertion once, including a gap
/// after the last row.
pub fn content_height(count: usize, row_height: f64, insertion: Option<&InlineInsertion>) -> f64 {
    if count == 0 {
        return 0.0;
    }
    let gap = active_insertion(count, insertion);
    count as f64 * row_height + gap.map_or(0.0, |gap| gap.height)
}

/// Rendered window `[first, last)` for a viewport, with `overscan` rows on each
/// side. `last` is exclusive. A viewport wholly inside the gap maps to the first
/// row after it, so no row is scanned or materialised to skip the gap.
pub fn visible_rows(
    top: f64,
    height: f64,
    count: usize,
    row_height: f64,
    insertion: Option<&InlineInsertion>,
    overscan: f64,
) -> Span {
    if count == 0 || row_height.is_nan() || row_height <= 0.0 {
        return Span::new(0, 0);
    }
    let view_top = top;
    let view_height = height.max(0.0);
    let view_bottom = view_top + view_height;
    let gap = active_insertion(count, insertion);
    let padding = if overscan.is_finite() {
        overscan.max(0.0)
    } else {
        0.0
    };

    let (mut first, mut last) = match gap {
        None => (
            (view_top / row_height).floor(),
            (view_bottom / row_height).ceil(),
        ),
        Some(gap) => {
            let gap_top = (gap.after_index + 1) as f64 * row_height;
            let gap_bottom = gap_top + gap.height;
            let first = if view_top < gap_top {
                (view_top / row_height).floor()
            } else if view_top < gap_bottom {
                (gap.after_index + 1) as f64
            } else {
                ((view_top - gap.height) / row_height).floor()
            };
            let last = if view_bottom <= gap_top {
                (view_bottom / row_height).ceil()
            } else if view_bottom <= gap_bottom {
                (gap.after_index + 1) as f64
            } else {
                ((view_bottom - gap.height) / row_height).ceil()
            };
            (first, last)
        }
    };

    let rows = count as f64;
    first = (first - padding).max(0.0).min(rows);
    last = (last + padding).max(first).min(rows);
    let first = first as usize;
    let last = (last as usize).max(first);
    Span::new(first, last)
}

/// Extra offset a row needs inside the single rendered window when the window
/// starts before the gap. A window that starts after the gap already has that
/// height in its origin, so every offset is zero.
pub fn insertion_row_offset(
    index: usize,
    first: usize,
    insertion: Option<&InlineInsertion>,
) -> f64 {
    let Some(insertion) = valid_offset(insertion) else {
        return 0.0;
    };
    if first as i64 <= insertion.after_index && index as i64 > insertion.after_index {
        insertion.height
    } else {
        0.0
    }
}

/// Inclusive row pair whose connection crosses a viewport lying wholly inside
/// the insertion gap. `None` whenever at least one row body intersects the
/// viewport, or when there is no usable gap.
pub fn insertion_bridge(
    top: f64,
    height: f64,
    count: usize,
    row_height: f64,
    insertion: Option<&InlineInsertion>,
) -> Option<Span> {
    if count == 0 || row_height.is_nan() || row_height <= 0.0 || height.is_nan() || height <= 0.0 {
        return None;
    }
    let gap = active_insertion(count, insertion)?;
    let gap_top = (gap.after_index + 1) as f64 * row_height;
    let gap_bottom = gap_top + gap.height;
    if top < gap_top || top + height > gap_bottom {
        return None;
    }
    let first = gap.after_index as usize;
    let last = (count - 1).min(gap.after_index as usize + 1);
    Some(Span::new(first, last))
}
