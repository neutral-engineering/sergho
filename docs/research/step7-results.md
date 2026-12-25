# Step 7 results: visual mode

- **Date:** 2026-12-25
- **Environment:** Linux x86_64 container, Servo 0.5.0, a fake terminal on a
  pty that answers like Ghostty. Not tried in a real Ghostty window or on macOS.
- **Pages:** saved copies of the Hacker News front page and Wikipedia's "Web
  browser" article without its stylesheets, plus generated pages.

## What in the plan turned out wrong

**Servo 0.5 cannot paint a selection that shrinks.** The plan was
`setBaseAndExtent` and Servo's own highlight. Growing worked. `k`, `gg` after
`o`, `Esc` and `y` changed nothing on screen, and no new frame came.

- `Selection::unset_flags_for_visible_selection` (servo-script
  `dom/selection.rs:91`) walks the tree to clear
  `OVERLAPS_DOCUMENT_SELECTION`, but its loop ends at the first `Leave` step.
  Text that was once selected keeps the flag and is never marked dirty, so a
  forced layout does not help either.
- Text after collapsed white space is highlighted some characters late ("346
  comments" without the 3): `push_text` (servo-layout
  `flow/inline/construct.rs`) adds an offset that counts the original white
  space to positions that do not.

The highlight is therefore boxes that `src/js/visual.js` puts over the page, as
link hints do. The page's own selection is left alone. With both bugs fixed in
Servo, going back would be a small change in `draw`.

Two more Servo facts:

- `Range.getBoundingClientRect` and `getClientRects` skip the range's first node
  and, for a range within one node, include everything after it
  (`Range::client_rects`). Blocks are measured by their elements instead.
- `Selection.toString()` includes hidden text and scripts, and puts nothing
  between blocks. The yanked text is built from the blocks: a line break between
  two, a tab between cells of a table row.

## Blocks

The list of tags in the plan was replaced by a rule: a block is a run of text
with the same block-level container, by computed `display`. It covers all
visible text once, `<div><span>` pages included. A `<br><br>` also ends a
block, because old pages separate paragraphs that way.

- Hacker News: 96 blocks. Rank, title and the line below are one each.
- Wikipedia: 546 blocks.
- Text clipped to a pixel or moved off the page for screen readers is skipped.
- With the mouse between two paragraphs, `V` takes the nearest one.

## Speed

| Page | `V` | `j` to new frame |
|---|---|---|
| Hacker News | not measured | 30 ms |
| Wikipedia | about 60 ms | 41 ms |
| 5000 paragraphs | 140 to 230 ms | 215 ms |

Plain scrolling with `j` takes about 32 ms, and 64 ms on the last page. Idle CPU
in visual mode is 0%.

## OSC 52

Sent in one sequence, capped at 1 MiB of text; a longer yank is cut there and
the status line says so. The fake terminal accepted that. Ghostty's own limit
was not tested. Control characters other than tab and line break are removed.

## Differences from the task

- The page answers with an array rather than JSON: Servo converts it, and there
  is no JSON crate here.
- Pressing a mouse button on the page leaves the mode; the wheel does not.
- Text in iframes and shadow trees cannot be selected.

## Open questions

- Character-wise `v`, word motions, following a link from the selection.
- Whether table rows should count as one block.
