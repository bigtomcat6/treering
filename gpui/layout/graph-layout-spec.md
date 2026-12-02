# treering-graph: streaming commit graph layout

## Goal and scope

The `treering-graph` crate turns caller-ordered commits into graph geometry. It accepts commit IDs, ordered parent IDs, an optional uncommitted row, and a first-parent-only flag. It emits one node per row and identified, colored line segments. Growing the graph does not revise any previously returned row.

Done means deterministic geometry, continuous edges, straight first-parent paths where the rules below allow, leftmost reuse of free columns, exact equivalence between one-shot and paged output, the handcrafted and property tests below, and a runnable release benchmark on 100,000 nontrivially connected commits. The crate does not read Git, sort commits, render graphics, choose a palette, or depend on app settings. The design was authored from a clean-room brief without consulting an existing graph implementation.

## Inputs, ordering, and paging

- Emit commits in exactly the caller's display order. The order must be **children before parents for retained edges** whose endpoints both appear. Disconnected components can interleave; commit times and IDs do not determine order.
- With first-parent-only on, retain only parent index zero of each commit. Do not remove any commit row or select a different parent if index zero is absent from the displayed history. With the flag off, retain all parents in their given order.
- A commit ID may appear as a row at most once. Reject repeated retained parents of a child, a retained self-parent, and a retained parent already displayed (earlier in the same page or in an earlier page). Ignore discarded parent references for these checks.
- Validate a page before accepting any of it. On error, return the first offending row in display order and an error identifying the relevant IDs; the page emits nothing and leaves the layout state unchanged. Appending an empty commit slice changes nothing.
- If requested, emit one synthetic uncommitted row first, even with no commits. Its identity cannot collide with any commit ID. The caller supplies its optional parent (usually the current HEAD); `None` emits an isolated node. Do not infer HEAD from the first displayed commit.
- A retained parent not yet displayed stays pending. Its edge reaches the lower boundary of each accepted prefix until that parent arrives. If the parent never appears (shallow, filtered, or truncated history), the edge stays open at the final lower boundary. No page-end cutoff or finalize/rewrite step; the caller knows when there are no more pages.
- Pages append at the bottom of the same history. Updating the uncommitted row, changing the flag, inserting or reordering rows, or changing parent lists requires a new layout.

**Order verdict:** Arbitrary display order, complete edges, and immutable online output cannot all be guaranteed from this input. Two histories can share the prefix `[P: []]`; one ends there and another later supplies `C: [P]`. The row for `P` must be identical at the end of the shared prefix, yet the latter history needs a segment attached to `P` that is distinguishable as `C → P`. Buffering or providing future edges upfront would change the API or emission semantics; retroactive segments would change old rows; suppressing the edge would make the graph incomplete. Reject the latter page rather than silently omit an edge or internally reorder. If a product view must support arbitrary ordering, it needs a different contract, such as a separate offline layout given all rows before emission.

## Rust API and geometry

Proposed type shape (signatures only):

| Item | Shape |
| --- | --- |
| `Commit<Id>` | `id: Id`, `parents: Vec<Id>` |
| `Uncommitted<Id>` | `parent: Option<Id>` |
| `NodeId<Id>` | `Commit(Id)` or `Uncommitted` |
| `Layout<Id>` | `new(first_parent_only: bool, uncommitted: Option<Uncommitted<Id>>) -> (Self, Option<Row<Id>>)`; `append(&mut self, page: &[Commit<Id>]) -> Result<Vec<Row<Id>>, LayoutError<Id>>` |
| `Row<Id>` | `node: NodeId<Id>`, `node_column: usize`, `segments: Vec<Segment<Id>>` |
| `Segment<Id>` | `part: SegmentPart`, `start_column: usize`, `end_column: usize`, `child: NodeId<Id>`, `parent: Id`, `color_index: usize` |
| `LayoutError<Id>` | Duplicate commit, duplicate retained parent, self-parent, or parent above child; includes offending ID(s) and the zero-based row position including any uncommitted row. Report parent errors in retained parent order. |

`Id: Clone + Eq + Hash`; no ordering or Git-specific type is required. The caller owns returned rows. Construct and append once for one-shot layout; construct and append repeatedly for pages. Both start with the same optional row returned by `new`.

Columns are zero-based. Each row has a top, center, and bottom; a node sits at its center. A row's bottom coincides with the next row's top. `SegmentPart` specifies the vertical endpoints, with columns taken from `start_column` and `end_column` respectively:

| Part | Vertical endpoints |
| --- | --- |
| `Incoming` | Top → center, ending at the parent node |
| `Through` | Top → bottom, passing the node without attaching |
| `Outgoing` | Center → bottom, starting at the child node |

Use straight segments between these points. A crossing away from a node is not a connection. Several edges toward the same pending parent may share exactly the same geometry and color; the output still has one segment **per edge** with its own `(child, parent)` identity. A renderer may draw coincident segments once without discarding their identities.

## Layout rule

At a row boundary, each pending parent owns one lane (a column, a color index, and its pending edges in child emission order). Distinct pending parents have distinct lane columns.

1. Place the node in the lane awaiting its ID, if any; otherwise place it in the smallest column not occupied at the top boundary. This keeps unrelated lines out of node centers.
2. For each lane in ascending column order, emit one segment per existing edge in arrival order. The lane awaiting this node emits `Incoming` segments at the node column; all other lanes emit vertical `Through` segments. Retire the arriving lane and free its column for use below the node.
3. Process the node's retained parents in order. A parent that already has a lane keeps it; add this edge to that lane. Otherwise, a new first-parent lane takes the node column; a new lane for any later parent takes the smallest free column at the bottom boundary. Emit one `Outgoing` segment from the node to the assigned lane and record the edge there for future rows.
4. A new first-parent lane in the node column inherits the color of the lane just retired there, if any. Every other new lane takes the next fresh color index, starting at zero. An edge joining an existing lane takes that lane's color from its first segment. Each edge keeps that color for its entire path. The renderer maps indices to its palette.

The first parent is straight whenever it is not already pending elsewhere. When it is, bend the new edge rather than move an existing lane. Sharing a destination lane and reusing the smallest free column limit width without shifting open lanes. The layout does not optimize global width or crossings: a distant open lane can leave holes to its left. Separate lanes per edge would be easier to distinguish visually, but would widen busy convergences. Global lookahead can improve earlier rows only by giving up prefix equivalence.

The rules depend only on the admitted prefix and this row; validation does not inform column or color choices. Equal inputs and configuration therefore produce equal rows (including segment order) regardless of page partitioning or hash iteration order. Each edge has one outgoing segment, one matching through segment per intervening row, and one incoming segment on its parent row if present. Every top endpoint matches the prior bottom endpoint by identity, column, and color. Only the arriving lane has `Incoming` segments, and unrelated straight-through lanes never share the node column.

Keep the live lanes and the seen IDs needed for validation, but no copies of returned rows. Row emission should scale with segments emitted, not with the widest historical row. Many long-lived edges, including permanently missing parents, can yield quadratic segment output in the number of rows; lane sharing saves columns, not segment records.

## Handcrafted acceptance cases

Notation: `X:[A,B]` lists X's ordered parents; `X:[]` is a root; `U` is the optional synthetic row. Listed column vectors follow input order.

| Case | Input and expected result |
| --- | --- |
| Empty | No `U`, no commits → no rows. Empty appends before, between, or after nonempty pages emit nothing. |
| Linear | `A:[B] B:[C] C:[]` → `0,0,0`. A emits `Outgoing(A,B,0→0,color 0)`; B emits `Incoming(A,B,0→0,color 0)` then `Outgoing(B,C,0→0,color 0)`; C emits `Incoming(B,C,0→0,color 0)`. |
| Fork | `L:[R] Q:[R] R:[]` → `0,1,0`. Q has `Through(L,R,0→0,color 0)` then `Outgoing(Q,R,1→0,color 0)`; R has both `Incoming` identities on column zero in that order. |
| Diamond merge | `M:[A,B] A:[R] B:[R] R:[]` → `0,0,1,0`. M starts A in column zero and B in column one; B's first-parent edge bends to R's existing lane. |
| Merge of a merge | `N:[M,Y] M:[A,X] A:[R] Y:[R] X:[R] R:[]` → `0,0,0,1,2,0`; M opens X in column two while Y continues in column one. |
| Octopus | `O:[A,B,C,D] A:[R] B:[R] C:[R] D:[R] R:[]` → `0,0,1,2,3,0`; O's four outgoing segments follow parent order; R has four incoming identities. |
| Multiple roots | `H:[A] X:[] A:[] Y:[]` → `0,1,0,0`; H→A passes X without attaching, and Y reuses the freed column. |
| Missing parent and page join | Page `[M:[Z], A:[]]` → `0,1`, with M→Z through A to the lower boundary. Stop there to test a permanently missing parent; append `[Z:[]]` to test resolution at column zero without changing the prefix. |
| Uncommitted with HEAD | `U:[H] X:[] H:[R] R:[]` → `0,1,0,0`. U is returned at construction; U→H uses a synthetic child ID and crosses the initial page boundary. |
| Unborn / no HEAD | `U:[]`, no commits → one row at column zero, no segments. Appending a commit afterward does not recreate U. |
| First-parent-only | `M:[A,B] A:[R] B:[R] R:[]` → `0,0,1,0`; no M→B segment, but B and its retained B→R edge remain. |
| Color on lane reuse | `H:[A] A:[] X:[Y] Y:[]` → all column zero. H→A has color zero; unrelated X→Y has color one. |
| Parent above child | `P:[] C:[P]` rejects as one page or rejects just `[C:[P]]` if P has already been admitted. `P:[] C:[F,P] F:[]` rejects in full mode but succeeds in first-parent-only mode. |
| Duplicate and self IDs | `A:[] A:[]` rejects even across pages. `A:[B,B] B:[]` rejects in full mode; first-parent-only accepts. `A:[A]` rejects. |
| Atomic rejection | After accepting `[A:[B]]`, reject `[B:[C], X:[A]]`; then append `[B:[C], C:[]]` and verify exactly the rows, colors, and segments of the equivalent one-shot input. |

## Property tests (`proptest`)

- Generate unique IDs, ordered distinct parent lists targeting only later rows or a separate pool of absent IDs, optional U (with no parent, an included parent, or an absent parent), both flag values, and arbitrary page boundaries including empty pages. Vary fan-out, convergence, and the distance between related rows.
- Assert exactly one node per input row in order, unique node IDs even with U, and no unrelated `Through` segment occupying a node's column. Reconstruct active targets from boundary segments and assert distinct targets use distinct columns.
- For each expected retained edge, reconstruct its segment sequence independently from the emitted rows. Assert exact edge set, one `Outgoing`, zero or more `Through`, and one `Incoming` if its parent is present, with no gaps or extra segments, correct endpoint columns, and constant color. Absent parents have no `Incoming` and reach the final boundary.
- Check that an unclaimed first parent starts at the node column and that later unclaimed parents use the smallest free column in parent order. Check incoming ownership and leftmost placement of a node without an arriving lane.
- Compare full rows from independent runs, from one-shot versus arbitrary partitions, and from isolated prefix versus the same prefix of a longer run. Inject an invalid page (duplicate row or upward retained edge) and verify the next valid append matches a run without the rejected page.

## Release benchmark and implementation handoff

**`mixed_history_100k`** — `cargo bench -p treering-graph --bench mixed_history_100k` (Cargo bench profile). Use 10,000 blocks of 10 commits with integer IDs `10*b + offset`, emitted in ascending ID order. Relative to each block, parent lists are `0:[1,2,3]`, `1:[4,5]`, `2:[6]`, `3:[7]`, `4:[8]`, `5:[8]`, `6:[8]`, `7:[8]`, `8:[9]`; row 9 points to the next block's row 0, except in the final block, where it has no parent. For each `b` divisible by eight with `b+31 < 10,000`, append the absolute ID `10*(b+31)+7` to row 3's list. This gives octopuses, diamonds, convergence, and several long-lived lanes crossing page boundaries.

Measure full-parent mode without U in two cases: one append and 1,000-row pages. Build inputs before timing; time a fresh layout, validation, and materialization of all rows, holding the output until timing stops. Report median of ten timed iterations after two warmups per case, row/segment counts, peak width (rightmost used column plus one), and machine/toolchain. **Performance target:** on the reference machine (macOS aarch64 at 100,000 commits), each release benchmark case must have a median of at most 250 ms over the ten timed samples after warmups. This is a validation target, not a CI timing gate; report pass/fail against it.

1. Define the public types and implement construction and atomic page validation in `src/lib.rs`.
2. Implement the boundary-lane rule and row emission in `src/layout.rs`, wired through the public API. Keep the crate independent of app code and Git.
3. Add handcrafted tests in `tests/examples.rs` and property tests in `tests/properties.rs`. These can be authored in parallel with each other and with lane work once the API shape is fixed; they share no files. Verify with `cargo test -p treering-graph` once integrated.
4. Add the fixture and runner in `benches/mixed_history_100k.rs`. Benchmark authorship can run alongside implementation and tests after the API is fixed; register the target with the crate manifest owner. Run release measurement on a separate track once layout is runnable. The caller can land with measurement in parallel or measure first; measurement is not a prerequisite for landing.

## Clean-room record

The design source was a clean-room brief and this specification. No project
contents, public articles, online code, or existing graph implementations were
consulted. The implementation provenance and validation record are in
`PROVENANCE.md`.
