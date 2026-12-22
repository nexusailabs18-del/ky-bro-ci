//! inline_layout — line box formation for the inline formatting context.
//!
//! The layout pass sizes every box in the recursive `layout_node` walk; this
//! module positions the **inline-level** ones. Each inline-level child of a
//! block container is handed over as an [`InlineItem`], and [`place_lines`]
//! packs the items along the container's inline axis into line boxes: wrapping
//! at the containing inline size, giving every line box the height of its
//! tallest item (floored by the container's own strut), aligning the items on
//! a common baseline and offsetting them by `text-align`.
//!
//! What is modelled (CSS 2.1 §10.8, css-inline-3 §4/§5):
//!
//! * line box formation and wrapping at the containing inline size;
//! * the strut — the block container's own `line-height` — as a floor on the
//!   line box height;
//! * baseline alignment of inline-level boxes against the line's baseline;
//! * `text-align: left | right | center | justify | start | end`;
//! * shrink-to-fit of an inline-level box's inline size (the widest line its
//!   content used).
//!
//! What is not — all pre-existing M2 approximations, unchanged by this module:
//!
//! * items are **atomic**: a text run wraps internally through `measure_text`'s
//!   fixed cell metrics, but no box is ever split across two line boxes;
//! * `vertical-align` is honoured only as `baseline` (the initial value);
//! * `white-space: pre` and spaces preserved across element boundaries are not
//!   modelled — every text run is trimmed and its internal whitespace
//!   collapsed, so `<p>a <b>b</b></p>` loses the space between the two runs;
//! * bidirectional reordering, `text-indent`, hanging punctuation,
//!   first-line/first-letter and ruby are not modelled;
//! * an inline-level box whose writing-mode *axes* disagree with its
//!   container's cannot align on the container's block axis at all, so its
//!   baseline falls back to the replaced-inline rule (see `layout_node`).

use crate::writing_mode::{FlowFrame, WritingMode};
use crate::{translate_subtree, BoxTree, PendingPos};

/// Fraction of a line's height that sits **above** the baseline.
///
/// The M2 engine has no font metrics, so the Ahem ratio (0.8em ascent / 0.2em
/// descent) stands in for every font — the same fixed-cell approximation
/// [`crate::CELL_WIDTH`]/[`crate::CELL_HEIGHT`] use for text extents.
pub const ASCENT_RATIO: f32 = 0.8;

/// The strut of a line box whose container's used `line-height` is
/// `line_height`: the (ascent, descent) pair the container's own font
/// contributes to every line box it establishes (CSS 2.1 §10.8.1).
pub fn strut_for(line_height: f32) -> (f32, f32) {
    (line_height * ASCENT_RATIO, line_height * (1.0 - ASCENT_RATIO))
}

/// One inline-level child, as handed to [`place_lines`] by `layout_node`.
///
/// All extents are in the **parent's** flow coordinates (the parent's writing
/// mode is the one the line boxes flow in), and all of them describe the
/// item's *line box* — the M2 box (content + padding) plus the margins that
/// apply to it. A plain `inline` box's vertical margins do not apply
/// (CSS 2.1 §10.8.1), so they are excluded from `block_extent` and from the
/// box's position inside the line; an `inline-block`'s do.
///
/// `baseline` is measured from the line box's block-start edge — that is, from
/// the item's **margin box**'s block-start edge — and `prov_inline`/
/// `prov_block` are where that margin box was provisionally left, so the delta
/// [`place_lines`] computes moves the box (and its subtree) as a whole.
#[derive(Clone, Copy, Debug)]
pub struct InlineItem {
    /// Box index of the laid-out inline-level box.
    pub box_idx: u32,
    /// Line-box extent on the parent's inline axis (margins included).
    pub inline_extent: f32,
    /// Line-box extent on the parent's block axis.
    pub block_extent: f32,
    /// Distance from the line box's block-start edge to the item's baseline.
    pub baseline: f32,
    /// Number of line boxes the item's own content formed. An item that wraps
    /// (`lines > 1`) never shares a line box with anything else: it is forced
    /// onto a fresh one and forces a break after it.
    pub lines: u32,
    /// Flow origin of the item's **margin box** at its provisional placement —
    /// the position `layout_node` left it at before the line boxes were known.
    /// Every inline-level child of a run shares the same block origin, because
    /// inline-level boxes never advance their parent's block cursor.
    pub prov_inline: f32,
    pub prov_block: f32,
    /// Range of `pending` entries queued while this item was laid out (its
    /// subtree): they carry the static position of its positioned
    /// descendants, which moves with the item.
    pub pending_start: usize,
    pub pending_end: usize,
}

/// Computed `text-align`, mapped onto the flow axes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAlign {
    /// `start` — the inline-start edge (the initial value).
    Start,
    /// `end` — the inline-end edge.
    End,
    /// `left` — the physical left edge.
    Left,
    /// `right` — the physical right edge.
    Right,
    Center,
    /// `justify` / `justify-all`.
    Justify,
}

/// Map a computed `text-align` value; anything unrecognised (including
/// `inherit`, which the cascade resolves before it gets here) is `start`.
pub fn text_align_from(value: Option<&str>) -> TextAlign {
    match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("end") => TextAlign::End,
        Some("left") => TextAlign::Left,
        Some("right") => TextAlign::Right,
        Some("center") => TextAlign::Center,
        Some("justify") | Some("justify-all") => TextAlign::Justify,
        _ => TextAlign::Start,
    }
}

/// What [`place_lines`] produced for one block container.
#[derive(Clone, Copy, Debug, Default)]
pub struct InlineLayout {
    /// Total block extent of the line boxes — the container's content block
    /// size when it has no declared `block-size`.
    pub block_extent: f32,
    /// Widest line box, before alignment: the shrink-to-fit inline size of an
    /// inline-level container.
    pub inline_extent: f32,
    /// Distance from the container's block-start edge to the **first** line
    /// box's baseline — an inline-block's own baseline (css-inline-3 §5.1:
    /// the baseline of its first line box, or its bottom margin edge when it
    /// has no in-flow line boxes). `None` when no line box was formed.
    pub first_baseline: Option<f32>,
    /// Number of line boxes formed.
    pub lines: u32,
}

/// What [`crate::layout_node`] reports back about a child it laid out as
/// inline-level content.
///
/// The extents are the child's **line box** — its margin box, minus the block
/// margins that do not apply to a plain `inline` box — re-expressed on the
/// *parent's* flow axes, which is the space the line boxes are formed in.
/// `prov_inline`/`prov_block` are where `layout_node` provisionally left the
/// box, so [`place_lines`] knows how far it has to move it.
#[derive(Clone, Copy, Debug)]
pub struct InlineReport {
    /// Box index of the laid-out inline-level box.
    pub box_idx: u32,
    /// Line-box extent on the parent's inline axis.
    pub inline_extent: f32,
    /// Line-box extent on the parent's block axis.
    pub block_extent: f32,
    /// Distance from the line box's block-start edge down to the item's
    /// baseline.
    pub baseline: f32,
    /// Number of line boxes the item's own content formed.
    pub lines: u32,
    /// Provisional flow origin of the item's line box, in the parent's flow.
    pub prov_inline: f32,
    pub prov_block: f32,
}

impl InlineReport {
    /// Turn the report into a line-box item, tagging it with the range of
    /// `pending` entries queued while it was laid out.
    pub fn item(self, pending_start: usize, pending_end: usize) -> InlineItem {
        InlineItem {
            box_idx: self.box_idx,
            inline_extent: self.inline_extent,
            block_extent: self.block_extent,
            baseline: self.baseline,
            lines: self.lines,
            prov_inline: self.prov_inline,
            prov_block: self.prov_block,
            pending_start,
            pending_end,
        }
    }
}

/// Form the line boxes for `items` and place every item's box in them.
///
/// `frame` is the container's **content** frame (its writing mode is `wm`),
/// so flow coordinate 0 is the container's content-box block-start edge and
/// the line boxes stack from there. `strut` is the container's own
/// (ascent, descent) pair, and `align` its computed `text-align`.
///
/// Items whose box moved are translated in the tree together with their
/// subtree, and the `pending` entries queued for that subtree carry the new
/// static position with them.
///
/// `pub(crate)`: `pending` is the layout pass's own deferred-positioning queue
/// (`crate::PendingPos`), so the entry point is not part of the crate's public
/// surface.
pub(crate) fn place_lines(
    tree: &mut BoxTree,
    pending: &mut Vec<PendingPos<'_>>,
    frame: &FlowFrame,
    wm: WritingMode,
    items: &[InlineItem],
    strut: (f32, f32),
    align: TextAlign,
) -> InlineLayout {
    let mut former =
        LineFormer { tree, pending, frame, wm, strut, align, cursor: 0.0, inline_extent: 0.0, lines: 0, first_baseline: None };

    // Group the items into lines first: `justify` must not stretch the last
    // line of the block (CSS 2.1 §16.2), which is only known once every line
    // is grouped.
    let mut lines: Vec<&[InlineItem]> = Vec::new();
    let mut rest = items;
    while !rest.is_empty() {
        let mut used = 0.0;
        let mut take = 0;
        while take < rest.len() {
            let item = &rest[take];
            let multi = item.lines > 1;
            let fits = used + item.inline_extent <= frame.inline_size.max(0.0);
            if take > 0 && (!fits || multi) {
                break;
            }
            take += 1;
            used += item.inline_extent;
            if multi {
                break; // the item owns the rest of its own lines
            }
        }
        lines.push(&rest[..take]);
        rest = &rest[take..];
    }

    let last = lines.len().saturating_sub(1);
    for (idx, line) in lines.iter().enumerate() {
        former.emit(line, idx == last);
    }

    InlineLayout {
        block_extent: former.cursor,
        inline_extent: former.inline_extent,
        first_baseline: former.first_baseline,
        lines: former.lines,
    }
}

/// The mutable state of one [`place_lines`] run.
struct LineFormer<'a, 'p> {
    tree: &'a mut BoxTree,
    pending: &'a mut Vec<PendingPos<'p>>,
    frame: &'a FlowFrame,
    wm: WritingMode,
    strut: (f32, f32),
    align: TextAlign,
    /// Block-axis origin of the next line box.
    cursor: f32,
    /// Widest line laid out so far.
    inline_extent: f32,
    /// Line boxes laid out so far.
    lines: u32,
    first_baseline: Option<f32>,
}

impl LineFormer<'_, '_> {
    /// Lay out one line box and place the items on it.
    fn emit(&mut self, line: &[InlineItem], is_last: bool) {
        let (strut_ascent, strut_descent) = self.strut;
        let mut above = strut_ascent;
        let mut below = strut_descent;
        let mut used = 0.0;
        for item in line {
            above = above.max(item.baseline);
            below = below.max(item.block_extent - item.baseline);
            used += item.inline_extent;
        }
        let height = above + below;
        let slack = (self.frame.inline_size - used).max(0.0);

        // `text-align` in flow coordinates: `start`/`end` follow the flow,
        // `left`/`right` are physical, so they swap on a reversed inline flow.
        let reversed = !self.wm.inline_flows_forward();
        let justify = self.align == TextAlign::Justify && !is_last && line.len() > 1;
        let mut io = match self.align {
            TextAlign::Start => 0.0,
            TextAlign::End => slack,
            TextAlign::Left => {
                if reversed {
                    slack
                } else {
                    0.0
                }
            }
            TextAlign::Right => {
                if reversed {
                    0.0
                } else {
                    slack
                }
            }
            TextAlign::Center => slack / 2.0,
            TextAlign::Justify => 0.0,
        };
        let extra = if justify { slack / (line.len() - 1) as f32 } else { 0.0 };

        for (n, item) in line.iter().enumerate() {
            self.place(item, io, self.cursor + above - item.baseline);
            io += item.inline_extent;
            if justify && n + 1 < line.len() {
                io += extra;
            }
        }

        self.cursor += height;
        self.inline_extent = self.inline_extent.max(used);
        self.lines += 1;
        if self.first_baseline.is_none() {
            self.first_baseline = Some(above);
        }
    }

    /// Move one item's box (and its subtree) so its line box sits at the flow
    /// origin (`inline_origin`, `block_origin`).
    fn place(&mut self, item: &InlineItem, inline_origin: f32, block_origin: f32) {
        let d_inline = inline_origin - item.prov_inline;
        let d_block = block_origin - item.prov_block;
        if d_inline == 0.0 && d_block == 0.0 {
            return;
        }
        // Flow deltas are measured *along* the flow, so they flip sign on a
        // reversed axis before they become physical ones.
        let inline_sign = if self.wm.inline_flows_forward() { 1.0 } else { -1.0 };
        let block_sign = if self.wm.block_flows_forward() { 1.0 } else { -1.0 };
        let di = d_inline * inline_sign;
        let db = d_block * block_sign;
        let (dx, dy) = if self.wm.inline_axis().is_horizontal() { (di, db) } else { (db, di) };

        translate_subtree(self.tree, item.box_idx, dx, dy);
        for p in &mut self.pending[item.pending_start..item.pending_end] {
            p.static_x += dx;
            p.static_y += dy;
        }
    }
}